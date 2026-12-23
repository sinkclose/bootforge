use crate::device::list_block_devices;
use crate::doctor::run_doctor;
use crate::extract;
use crate::flasher::{build_flash_plan, flash_windows_usb};
use crate::iso::inspect_iso;
use crate::raw;
use crate::types::{
    FAT32_MAX_FILE_SIZE, FlashConfig, FlashEvent, FlashPhase, ResolvedFsMode, format_bytes,
};
use anyhow::{Result, bail};
use indicatif::{ProgressBar, ProgressStyle};
use std::io::{self, Write};
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

pub fn cmd_list(include_all: bool) -> Result<()> {
    let devices = list_block_devices(include_all)?;
    if devices.is_empty() {
        if include_all {
            println!("No block devices detected.");
        } else {
            println!(
                "No USB/removable drives detected. Plug in a USB drive or pass `--all` to inspect all disks."
            );
        }
        return Ok(());
    }

    println!(
        "{:<16} {:<11} {:<8} {:<26} STATUS / MOUNTS",
        "DEVICE", "SIZE", "TRAN", "MODEL"
    );
    println!("{}", "-".repeat(84));

    for dev in devices {
        let tran = dev
            .transport
            .as_deref()
            .unwrap_or(if dev.dev_type == "loop" { "loop" } else { "-" });
        let model = format!("{} {}", dev.vendor, dev.model).trim().to_string();
        let model = if model.is_empty() {
            "(unknown)".to_string()
        } else if model.len() > 25 {
            format!("{}...", &model[..22])
        } else {
            model
        };

        let status = if dev.is_system_disk {
            format!("PROTECTED SYSTEM DISK ({})", dev.system_reasons.join("; "))
        } else if dev.read_only {
            "READ-ONLY".to_string()
        } else {
            let mps = dev.all_mountpoints();
            if mps.is_empty() {
                "ready (unmounted)".to_string()
            } else {
                format!("mounted: {}", mps.join(", "))
            }
        };

        println!(
            "{:<16} {:<11} {:<8} {:<26} {}",
            dev.path.display(),
            format_bytes(dev.size_bytes),
            tran,
            model,
            status
        );
    }

    Ok(())
}

pub fn cmd_inspect(iso_path: &Path) -> Result<()> {
    if let Ok(raw) = raw::detect_raw_image(iso_path) {
        println!("Raw Image Analysis");
        println!("{}", "=".repeat(64));
        println!("File:              {}", raw.path.display());
        println!("Size:              {}", format_bytes(raw.size_bytes));
        println!("Type:              {}", raw.kind);
        println!(
            "ISO9660:           {}",
            if raw.has_iso9660 { "yes" } else { "no" }
        );
        println!(
            "El Torito:         {}",
            if raw.has_eltorito { "yes" } else { "no" }
        );
        println!(
            "MBR signature:     {}",
            if raw.has_mbr_sig { "yes" } else { "no" }
        );
        println!(
            "MBR partition table: {}",
            if raw.has_mbr_table { "yes" } else { "no" }
        );
        println!(
            "Bootable MBR entry: {}",
            if raw.bootable_mbr { "yes" } else { "no" }
        );
        println!(
            "GPT header:        {}",
            if raw.has_gpt { "yes" } else { "no" }
        );
        println!("{}", "-".repeat(64));
        println!("Write mode:        raw/DD byte-for-byte to the whole drive");
        println!("Note: no partitioning, formatting or file copying is performed.");
        if raw.kind == raw::RawKind::HybridIso {
            println!(
                "Alternative:       `flash --extract` unpacks the ISO to FAT32/ext4 with a bootloader."
            );
        }
        return Ok(());
    }

    let info = inspect_iso(iso_path)?;

    if !info.is_likely_windows_iso() {
        println!("Linux/BSD ISO Analysis");
        println!("{}", "=".repeat(64));
        println!("File:              {}", info.path.display());
        println!("ISO Size:          {}", format_bytes(info.iso_size_bytes));
        if let Some(label) = &info.volume_label {
            println!("Volume Label:      {label}");
        }
        println!(
            "Extracted Size:    {} ({} files)",
            format_bytes(info.total_content_bytes),
            info.file_count
        );
        let mut boot = Vec::new();
        if info.has_bootx64 {
            boot.push("UEFI x64");
        }
        if info.has_bootaa64 {
            boot.push("UEFI ARM64");
        }
        if info.has_bootia32 {
            boot.push("UEFI IA32");
        }
        println!(
            "UEFI bootloaders:  {}",
            if boot.is_empty() {
                "none detected".to_string()
            } else {
                boot.join(", ")
            }
        );
        println!(
            "syslinux config:   {}",
            if info.has_isolinux_cfg || info.has_syslinux_cfg {
                "yes"
            } else {
                "no"
            }
        );
        println!(
            "GRUB config:       {}",
            if info.has_boot_grub_cfg { "yes" } else { "no" }
        );
        if !info.oversized_files.is_empty() {
            println!("Files > 4 GiB:");
            for (p, sz) in &info.oversized_files {
                println!("  - {} ({})", p, format_bytes(*sz));
            }
        }
        println!("{}", "-".repeat(64));
        println!("Mode:              Linux extract (copy files + install bootloader)");
        println!(
            "Flash:             dildows-deployer flash {} /dev/sdX [--extract] [--fs fat32|ext4]",
            iso_path.display()
        );
        return Ok(());
    }

    println!("Windows ISO Analysis");
    println!("{}", "=".repeat(64));
    println!("File:              {}", info.path.display());
    println!("ISO Size:          {}", format_bytes(info.iso_size_bytes));
    println!(
        "Extracted Size:    {} ({} files)",
        format_bytes(info.total_content_bytes),
        info.file_count
    );
    println!("Detected Arch:     {}", info.arch);
    println!(
        "Windows ISO:       {}",
        if info.is_likely_windows_iso() {
            "Yes"
        } else {
            "No (missing Windows Setup markers)"
        }
    );

    let mut bootloaders = Vec::new();
    if info.has_bootx64 {
        bootloaders.push("UEFI x64 (efi/boot/bootx64.efi)");
    }
    if info.has_bootaa64 {
        bootloaders.push("UEFI ARM64 (efi/boot/bootaa64.efi)");
    }
    if info.has_bootia32 {
        bootloaders.push("UEFI IA32 (efi/boot/bootia32.efi)");
    }
    if info.has_bootmgr {
        bootloaders.push("bootmgr");
    }
    println!(
        "Bootloaders:       {}",
        if bootloaders.is_empty() {
            "None detected".to_string()
        } else {
            bootloaders.join(", ")
        }
    );

    if let (Some(p), Some(sz)) = (&info.install_wim_path, info.install_wim_size) {
        let over = if sz > FAT32_MAX_FILE_SIZE {
            " [>4 GiB FAT32 limit -> needs WIM split or NTFS]"
        } else {
            " [fits on FAT32]"
        };
        println!("install.wim:       {} ({}){}", p, format_bytes(sz), over);
    }
    if let (Some(p), Some(sz)) = (&info.install_esd_path, info.install_esd_size) {
        let over = if sz > FAT32_MAX_FILE_SIZE {
            " [>4 GiB FAT32 limit -> needs NTFS + UEFI:NTFS]"
        } else {
            " [fits on FAT32]"
        };
        println!("install.esd:       {} ({}){}", p, format_bytes(sz), over);
    }
    if let Some(p) = &info.boot_wim_path {
        println!("boot.wim:          {p}");
    }

    if !info.oversized_files.is_empty() {
        println!("Files > 4 GiB:");
        for (p, sz) in &info.oversized_files {
            println!("  - {} ({})", p, format_bytes(*sz));
        }
    }

    println!("{}", "-".repeat(64));
    println!("Recommended Scheme: {}", info.recommended_scheme);
    println!("Recommended FS:     {}", info.recommended_fs);
    println!(
        "Secure Boot:        {}",
        match info.recommended_fs {
            ResolvedFsMode::WindowsToGo => "Depends on the installed Windows bootloader",
            ResolvedFsMode::Fat32 | ResolvedFsMode::Fat32WimSplit =>
                "Compatible (native Microsoft signed EFI bootloader)",
            ResolvedFsMode::NtfsUefiNtfs =>
                "Disable Secure Boot (uses embedded Rufus UEFI:NTFS driver)",
        }
    );

    if !info.warnings.is_empty() {
        println!("\nNotes:");
        for w in &info.warnings {
            println!("  * {w}");
        }
    }

    Ok(())
}

pub fn cmd_doctor() -> Result<()> {
    let report = run_doctor();

    println!("Dildows Deployer — System Doctor");
    println!("{}", "=".repeat(68));
    println!("Host Architecture:  {}", report.host_arch);
    println!(
        "Running as root:    {}",
        if report.is_root {
            "yes (ready to flash)"
        } else {
            "no (run with `sudo` for flashing)"
        }
    );
    println!(
        "Embedded UEFI:NTFS: {} (1 MiB, supports x64 + ARM64 + IA32 + ARM + RISC-V 64)",
        if report.has_uefi_ntfs_embedded {
            "bundled"
        } else {
            "missing"
        }
    );
    println!(
        "Kernel filesystems: {}",
        if report.kernel_filesystems.is_empty() {
            "(unknown)".to_string()
        } else {
            report.kernel_filesystems.join(", ")
        }
    );
    println!("\n{:<14} {:<10} {:<10} PURPOSE", "TOOL", "STATUS", "LEVEL");
    println!("{}", "-".repeat(68));

    let mut missing_pkgs = Vec::new();
    for tool in &report.tools {
        let status = if tool.found { "OK" } else { "MISSING" };
        let level = if tool.required {
            "required"
        } else {
            "optional"
        };
        println!(
            "{:<14} {:<10} {:<10} {}",
            tool.name, status, level, tool.purpose
        );
        if !tool.found && !missing_pkgs.contains(&tool.package_hint) {
            missing_pkgs.push(tool.package_hint);
        }
    }

    println!();
    if report.all_required_ok() {
        println!("Status: Ready to create Windows x64 & ARM64 bootable USB drives!");
    } else {
        println!(
            "Status: Missing required tools. Install packages: {}",
            missing_pkgs.join(", ")
        );
    }

    Ok(())
}

pub fn cmd_flash(cfg: FlashConfig, yes: bool) -> Result<()> {
    if cfg.raw && cfg.extract {
        bail!("Choose either --raw or --extract, not both.");
    }
    if cfg.extract {
        return cmd_flash_extract(cfg, yes);
    }
    if cfg.raw {
        return cmd_flash_raw(cfg, yes);
    }
    if raw::select_raw_mode(&cfg.iso_path, false)?.is_some() {
        return cmd_flash_raw(cfg, yes);
    }
    let info = inspect_iso(&cfg.iso_path)?;
    if info.is_likely_windows_iso() {
        cmd_flash_windows(cfg, yes)
    } else {
        cmd_flash_extract(cfg, yes)
    }
}

fn confirm_erase(target: &Path, cfg: &FlashConfig, yes: bool) -> Result<()> {
    if !yes && !cfg.dry_run {
        println!(
            "\nWARNING: ALL DATA ON {} WILL BE PERMANENTLY ERASED!",
            target.display()
        );
        print!("Type `yes` to proceed: ");
        io::stdout().flush()?;
        let mut input = String::new();
        io::stdin().read_line(&mut input)?;
        if !input.trim().eq_ignore_ascii_case("yes") {
            bail!("Aborted by user.");
        }
    }
    Ok(())
}

fn run_flash_job<T: Send + 'static>(
    cfg: &FlashConfig,
    target: &Path,
    total_bytes: u64,
    yes: bool,
    worker: impl FnOnce(Option<mpsc::Sender<FlashEvent>>) -> Result<T> + Send + 'static,
) -> Result<T> {
    confirm_erase(target, cfg, yes)?;

    let (tx, rx) = mpsc::channel::<FlashEvent>();
    let handle = thread::spawn(move || worker(Some(tx)));

    let mut copy_bar: Option<ProgressBar> = None;
    let mut spinner: Option<ProgressBar> = None;

    for event in rx {
        match event {
            FlashEvent::Phase(phase) => {
                if let Some(pb) = copy_bar.take() {
                    pb.finish_and_clear();
                }
                if let Some(sp) = spinner.take() {
                    sp.finish_and_clear();
                }

                match phase {
                    FlashPhase::CopyFiles | FlashPhase::Scan | FlashPhase::WriteRaw => {
                        let pb = ProgressBar::new(total_bytes);
                        pb.set_style(
                            ProgressStyle::with_template(
                                "{spinner:.cyan} [{elapsed_precise}] [{bar:38.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, ETA {eta}) {msg}",
                            )
                            .unwrap()
                            .progress_chars("=> "),
                        );
                        pb.enable_steady_tick(Duration::from_millis(120));
                        copy_bar = Some(pb);
                    }
                    FlashPhase::SyncBuffers
                    | FlashPhase::SplitWim
                    | FlashPhase::Apply
                    | FlashPhase::Verify => {
                        let sp = ProgressBar::new_spinner();
                        sp.set_style(
                            ProgressStyle::with_template(
                                "{spinner:.yellow} [{elapsed_precise}] {msg}",
                            )
                            .unwrap(),
                        );
                        sp.set_message(phase.to_string());
                        sp.enable_steady_tick(Duration::from_millis(120));
                        spinner = Some(sp);
                    }
                    FlashPhase::Done => {}
                    _ => {
                        println!("==> {phase}");
                    }
                }
            }
            FlashEvent::Log(msg) => {
                if let Some(ref pb) = copy_bar {
                    pb.println(format!("    {msg}"));
                } else if let Some(ref sp) = spinner {
                    sp.set_message(msg);
                } else {
                    println!("    {msg}");
                }
            }
            FlashEvent::CopyProgress {
                bytes_copied,
                total_bytes,
                current_file,
            } => {
                if let Some(ref pb) = copy_bar {
                    if pb.length() != Some(total_bytes) {
                        pb.set_length(total_bytes);
                    }
                    pb.set_position(bytes_copied);
                    let short = if current_file.len() > 36 {
                        format!("...{}", &current_file[current_file.len() - 33..])
                    } else {
                        current_file
                    };
                    pb.set_message(short);
                }
            }
            FlashEvent::SyncProgress { dirty_bytes } => {
                if let Some(ref sp) = spinner {
                    sp.set_message(format!(
                        "Flushing kernel write cache to USB (dirty/writeback: {})...",
                        format_bytes(dirty_bytes)
                    ));
                }
            }
            FlashEvent::Finished { summary } => {
                if let Some(pb) = copy_bar.take() {
                    pb.finish_and_clear();
                }
                if let Some(sp) = spinner.take() {
                    sp.finish_and_clear();
                }
                println!("\n[OK] {summary}");
                println!("Safe to unplug the USB drive now.");
            }
            FlashEvent::Error(e) => {
                if let Some(pb) = copy_bar.take() {
                    pb.finish_and_clear();
                }
                if let Some(sp) = spinner.take() {
                    sp.finish_and_clear();
                }
                eprintln!("\n[ERROR] {e}");
            }
        }
    }

    match handle.join() {
        Ok(res) => res,
        Err(_) => bail!("Flasher worker thread panicked"),
    }
}

fn cmd_flash_raw(cfg: FlashConfig, yes: bool) -> Result<()> {
    let plan = raw::build_raw_plan(&cfg)?;

    println!("Raw Image Flash Plan (DD mode)");
    println!("{}", "=".repeat(68));
    println!("Source Image:     {}", plan.image.path.display());
    println!("Image Type:       {}", plan.image.kind);
    println!("Image Size:       {}", format_bytes(plan.image.size_bytes));
    println!(
        "Target Device:    {} ({})",
        plan.target_path.display(),
        format_bytes(plan.target_size_bytes)
    );
    println!("Write Mode:       raw byte-for-byte to whole device (no partition/format)");
    println!(
        "Read scan:        {} | Verify: {}",
        cfg.check_blocks, cfg.verify
    );
    println!("{}", "=".repeat(68));

    let worker_cfg = cfg.clone();
    let bytes = plan.image.size_bytes;
    let target = plan.target_path.clone();
    run_flash_job(&cfg, &target, bytes, yes, move |tx| {
        raw::flash_raw_image(&worker_cfg, tx)
    })?;
    Ok(())
}

fn cmd_flash_extract(cfg: FlashConfig, yes: bool) -> Result<()> {
    let plan = extract::build_extract_plan(&cfg)?;

    println!("Linux Extract Flash Plan");
    println!("{}", "=".repeat(68));
    println!("Source ISO:       {}", plan.iso_info.path.display());
    println!(
        "ISO Content:      {}",
        format_bytes(plan.iso_info.total_content_bytes)
    );
    println!(
        "Target Device:    {} ({})",
        plan.target_path.display(),
        format_bytes(plan.target_size_bytes)
    );
    println!("Partition Scheme: {}", plan.scheme);
    println!("Filesystem Mode:  {}", plan.fs);
    println!("Volume Label:     {}", plan.label);
    println!(
        "UEFI boot files:  {} | syslinux config: {} | GRUB config: {}",
        if plan.has_efi_boot { "yes" } else { "no" },
        if plan.has_syslinux_config {
            "yes"
        } else {
            "no"
        },
        if plan.has_grub_config { "yes" } else { "no" }
    );
    println!(
        "Read scan:        {} | Verify: {}",
        cfg.check_blocks, cfg.verify
    );
    println!("{}", "=".repeat(68));

    let worker_cfg = cfg.clone();
    let bytes = plan.iso_info.total_content_bytes;
    let target = plan.target_path.clone();
    run_flash_job(&cfg, &target, bytes, yes, move |tx| {
        extract::flash_linux_usb(&worker_cfg, tx)
    })?;
    Ok(())
}

fn cmd_flash_windows(cfg: FlashConfig, yes: bool) -> Result<()> {
    let plan = build_flash_plan(&cfg)?;

    println!("Windows USB Flash Plan");
    println!("{}", "=".repeat(68));
    println!("Source ISO:       {}", plan.iso_info.path.display());
    println!("ISO Architecture: {}", plan.iso_info.arch);
    println!(
        "Target Device:    {} ({})",
        plan.target_path.display(),
        format_bytes(plan.target_size_bytes)
    );
    println!("Partition Scheme: {}", plan.scheme);
    println!("Filesystem Mode:  {}", plan.resolved_fs);
    println!("Volume Label:     {}", plan.volume_label);
    println!(
        "Read scan:        {} | Verify: {}",
        cfg.check_blocks, cfg.verify
    );
    if let Some(index) = cfg.windows_to_go {
        println!("Windows To Go:    image #{index} (experimental)");
    }
    println!(
        "Secure Boot:      {}",
        match plan.resolved_fs {
            ResolvedFsMode::Fat32 | ResolvedFsMode::Fat32WimSplit => "Supported natively",
            ResolvedFsMode::NtfsUefiNtfs => "Requires Secure Boot OFF (UEFI:NTFS)",
            ResolvedFsMode::WindowsToGo => "Depends on the installed Windows bootloader",
        }
    );
    if plan.will_write_autounattend {
        let mut active = Vec::new();
        if cfg.tweaks.bypass_hw_checks {
            active.push("Bypass TPM/SB/RAM/CPU");
        }
        if cfg.tweaks.bypass_nro {
            active.push("Bypass MS Account (NRO)");
        }
        if cfg.tweaks.disable_bitlocker {
            active.push("Disable BitLocker");
        }
        if cfg.tweaks.disable_telemetry {
            active.push("Skip Privacy/Telemetry");
        }
        if let Some(ref u) = cfg.tweaks.local_user
            && !u.trim().is_empty()
        {
            active.push("Local Admin User");
        }
        println!("Win11 Tweaks:     {}", active.join(", "));
    }
    if let Some(ref drv) = cfg.drivers_dir {
        println!("Drivers ($WinPEDriver$): {}", drv.display());
    }
    if plan.legacy_bios {
        println!("Legacy BIOS:      Enabled (MBR x86/x64)");
    }
    println!("{}", "=".repeat(68));

    let worker_cfg = cfg.clone();
    let bytes = plan.iso_info.total_content_bytes;
    let target = plan.target_path.clone();
    run_flash_job(&cfg, &target, bytes, yes, move |tx| {
        flash_windows_usb(&worker_cfg, tx)
    })?;
    Ok(())
}
