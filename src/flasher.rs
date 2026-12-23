use crate::device::{unmount_all_partitions, validate_target_device};
use crate::doctor::{command_exists, has_grub_i386_pc, is_root, resolve_command};
use crate::iso::{IsoSource, inspect_iso, resolve_fs_mode};
use crate::partition::{
    MountGuard, flush_blockdev, format_data_partition, read_dirty_writeback_bytes,
    wipe_and_partition, write_uefi_ntfs_partition,
};
use crate::types::{
    FlashConfig, FlashEvent, FlashPhase, IsoInfo, MIN_DISK_OVERHEAD_BYTES, PartitionScheme,
    ResolvedFsMode, WIM_SPLIT_CHUNK_MIB, format_bytes,
};
use crate::unattend::generate_autounattend_xml;
use crate::{
    portable,
    verify::{self, Manifest},
};
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};
use walkdir::WalkDir;

const COPY_BUF_SIZE: usize = 4 * 1024 * 1024; // 4 MiB streaming buffer
const FSYNC_INTERVAL_BYTES: u64 = 32 * 1024 * 1024; // Flush every 32 MiB to prevent stalls

fn emit(tx: &Option<Sender<FlashEvent>>, event: FlashEvent) {
    if let Some(sender) = tx {
        let _ = sender.send(event);
    }
}

#[derive(Debug, Clone)]
pub struct FlashPlan {
    pub iso_info: IsoInfo,
    pub target_path: PathBuf,
    pub target_size_bytes: u64,
    pub scheme: PartitionScheme,
    pub resolved_fs: ResolvedFsMode,
    pub volume_label: String,
    pub will_write_autounattend: bool,
    pub will_copy_drivers: bool,
    pub legacy_bios: bool,
}

/// Validate config, inspect ISO and device, and return the concrete execution plan.
pub fn build_flash_plan(cfg: &FlashConfig) -> Result<FlashPlan> {
    let iso_info = inspect_iso(&cfg.iso_path)?;
    if !iso_info.is_likely_windows_iso() {
        bail!(
            "The file {} does not look like a Windows installation ISO (missing setup.exe / sources/boot.wim / install.wim / install.esd).",
            cfg.iso_path.display()
        );
    }

    let device = validate_target_device(&cfg.target_device, cfg.allow_non_removable)?;

    let required_bytes = iso_info
        .total_content_bytes
        .saturating_add(MIN_DISK_OVERHEAD_BYTES);
    if device.size_bytes < required_bytes {
        bail!(
            "Target drive {} ({}) is too small for ISO contents ({} + overhead).",
            device.path.display(),
            format_bytes(device.size_bytes),
            format_bytes(iso_info.total_content_bytes)
        );
    }

    let scheme = cfg.scheme.unwrap_or(iso_info.recommended_scheme);
    let resolved_fs = if let Some(index) = cfg.windows_to_go {
        portable::validate(cfg, &iso_info, index, device.size_bytes)?;
        ResolvedFsMode::WindowsToGo
    } else {
        resolve_fs_mode(&iso_info, cfg.fs_mode)?
    };

    if cfg.legacy_bios && scheme != PartitionScheme::Mbr {
        bail!("--legacy-bios requires --scheme mbr (GPT is UEFI-only).");
    }
    if cfg.legacy_bios && iso_info.arch.includes_arm64() && !iso_info.arch.includes_x64() {
        bail!("ARM64 Windows ISOs are UEFI-only and cannot boot via x86 Legacy BIOS.");
    }

    if let Some(ref drv) = cfg.drivers_dir
        && !drv.is_dir()
    {
        bail!("Drivers directory does not exist: {}", drv.display());
    }

    let is_ntfs = matches!(
        resolved_fs,
        ResolvedFsMode::NtfsUefiNtfs | ResolvedFsMode::WindowsToGo
    );
    let volume_label = cfg.sanitized_label(is_ntfs);

    Ok(FlashPlan {
        iso_info,
        target_path: device.path,
        target_size_bytes: device.size_bytes,
        scheme,
        resolved_fs,
        volume_label,
        will_write_autounattend: cfg.tweaks.any_enabled(),
        will_copy_drivers: cfg.drivers_dir.is_some(),
        legacy_bios: cfg.legacy_bios,
    })
}

/// Execute the full Windows USB creation workflow.
pub fn flash_windows_usb(
    cfg: &FlashConfig,
    events: Option<Sender<FlashEvent>>,
) -> Result<FlashPlan> {
    emit(&events, FlashEvent::Phase(FlashPhase::Preflight));

    if !cfg.dry_run && !is_root() {
        bail!(
            "Root privileges are required to partition, format, and mount USB drives. Re-run with `sudo`."
        );
    }

    let plan = build_flash_plan(cfg)?;
    emit(
        &events,
        FlashEvent::Log(format!(
            "ISO: {} | Arch: {} | Content: {} ({} files)",
            plan.iso_info.path.display(),
            plan.iso_info.arch,
            format_bytes(plan.iso_info.total_content_bytes),
            plan.iso_info.file_count
        )),
    );
    emit(
        &events,
        FlashEvent::Log(format!(
            "Plan: {} | {} | Label: {}",
            plan.scheme, plan.resolved_fs, plan.volume_label
        )),
    );
    for w in &plan.iso_info.warnings {
        emit(&events, FlashEvent::Log(format!("Note: {w}")));
    }

    let iso_source = if cfg.windows_to_go.is_some() || !cfg.dry_run {
        emit(&events, FlashEvent::Phase(FlashPhase::MountIso));
        Some(IsoSource::open(&cfg.iso_path)?)
    } else {
        None
    };
    let portable_image = if let Some(index) = cfg.windows_to_go {
        let rel = plan
            .iso_info
            .install_wim_path
            .as_ref()
            .or(plan.iso_info.install_esd_path.as_ref())
            .context("No Windows image")?;
        let path =
            find_case_insensitive_path(iso_source.as_ref().context("ISO not open")?.root(), rel)
                .context("Cannot locate Windows image in ISO")?;
        let name = portable::inspect(&path, index, plan.target_size_bytes)?;
        emit(&events, FlashEvent::Log(format!("Windows To Go: {name}")));
        Some((path, index))
    } else {
        None
    };

    if cfg.dry_run {
        emit(
            &events,
            FlashEvent::Finished {
                summary: format!(
                    "Dry run complete — would flash {} ({}) onto {} using {} / {}",
                    plan.iso_info.path.display(),
                    plan.iso_info.arch,
                    plan.target_path.display(),
                    plan.scheme,
                    plan.resolved_fs
                ),
            },
        );
        return Ok(plan);
    }

    let iso_source = iso_source.context("ISO not open")?;
    let device = validate_target_device(&cfg.target_device, cfg.allow_non_removable)?;
    if device.path != plan.target_path || device.size_bytes != plan.target_size_bytes {
        bail!("Target changed during preparation");
    }

    // 1. Unmount any active partitions on the USB stick
    emit(&events, FlashEvent::Phase(FlashPhase::Unmount));
    let unmounted = unmount_all_partitions(&device)?;
    if unmounted.is_empty() {
        emit(
            &events,
            FlashEvent::Log("No mounted partitions found on target device.".to_string()),
        );
    } else {
        for mp in unmounted {
            emit(&events, FlashEvent::Log(format!("Unmounted {mp}")));
        }
    }

    if cfg.check_blocks {
        emit(&events, FlashEvent::Phase(FlashPhase::Scan));
        verify::scan(&device.path, device.size_bytes, &events)?;
        let current = validate_target_device(&cfg.target_device, cfg.allow_non_removable)?;
        if current.path != device.path
            || current.serial != device.serial
            || current.size_bytes != device.size_bytes
            || !current.all_mountpoints().is_empty()
        {
            bail!("Target changed or remounted during media scan");
        }
    }

    // 2. Wipe & partition disk
    emit(&events, FlashEvent::Phase(FlashPhase::Partition));
    let layout = wipe_and_partition(&device, plan.scheme, plan.resolved_fs)?;
    emit(
        &events,
        FlashEvent::Log(format!(
            "Created data partition: {}",
            layout.data_partition.display()
        )),
    );
    if let Some(ref p2) = layout.uefi_ntfs_partition {
        emit(
            &events,
            FlashEvent::Log(format!("Created UEFI:NTFS partition: {}", p2.display())),
        );
    }

    // 3. Format data partition
    emit(&events, FlashEvent::Phase(FlashPhase::Format));
    format_data_partition(&layout.data_partition, plan.resolved_fs, &plan.volume_label)?;
    emit(
        &events,
        FlashEvent::Log(format!(
            "Formatted {} ({})",
            layout.data_partition.display(),
            plan.resolved_fs
        )),
    );

    // 4. Write embedded Rufus UEFI:NTFS image to partition 2 (when NTFS mode)
    if let Some(ref p2) = layout.uefi_ntfs_partition {
        emit(&events, FlashEvent::Phase(FlashPhase::WriteUefiNtfs));
        write_uefi_ntfs_partition(p2)?;
        emit(
            &events,
            FlashEvent::Log(format!(
                "Wrote embedded UEFI:NTFS bootloader (x64 + ARM64 + IA32 + ARM) to {}",
                p2.display()
            )),
        );
    }

    let mut data = Manifest::default();
    let mut boot = Manifest::default();
    let (target_mount, esp) = if let Some((wim, index)) = portable_image {
        emit(&events, FlashEvent::Phase(FlashPhase::Apply));
        let (windows, esp) = portable::apply(&wim, index, &layout)?;
        (windows, Some(esp))
    } else {
        let target_mount = MountGuard::mount(&layout.data_partition, plan.resolved_fs)?;
        write_installer(cfg, &plan, &iso_source, &target_mount, &events, &mut data)?;
        (target_mount, None)
    };
    if cfg.verify {
        emit(
            &events,
            FlashEvent::Log("Hashing generated files before unmount...".into()),
        );
        data.capture_generated(target_mount.path())?;
        if let Some(efi) = &esp {
            boot.capture_generated(efi.path())?;
        }
    }
    if let Some(efi) = esp {
        efi.unmount()?;
    }

    // 9. Clean unmount + real kernel write-cache flush with live dirty-byte monitoring
    emit(&events, FlashEvent::Phase(FlashPhase::SyncBuffers));
    emit(
        &events,
        FlashEvent::Log(
            "Unmounting target filesystem and flushing kernel write buffers...".to_string(),
        ),
    );

    // Unmount first so filesystem metadata is finalized before sync/flushbufs
    drop(iso_source);
    target_mount.unmount()?;

    sync_with_live_monitoring(&device.path, &events)?;
    if cfg.verify {
        emit(&events, FlashEvent::Phase(FlashPhase::Verify));
        let mounted = MountGuard::read_only(&layout.data_partition, plan.resolved_fs)?;
        data.verify(mounted.path(), &events)?;
        mounted.unmount()?;
        if let Some(path) = &layout.esp {
            let mounted = MountGuard::read_only(path, ResolvedFsMode::Fat32)?;
            boot.verify(mounted.path(), &events)?;
            mounted.unmount()?;
        }
        if let Some(path) = &layout.uefi_ntfs_partition {
            let expected = crate::partition::UEFI_NTFS_IMG;
            let mut actual = vec![0; expected.len()];
            File::open(path)?.read_exact(&mut actual)?;
            if actual != expected {
                bail!("UEFI:NTFS verification failed");
            }
        }
        emit(&events, FlashEvent::Log("Verification passed.".into()));
    }

    let summary = format!(
        "Successfully created bootable Windows {} USB on {} ({} / {})!",
        plan.iso_info.arch,
        plan.target_path.display(),
        plan.scheme,
        plan.resolved_fs
    );
    emit(&events, FlashEvent::Phase(FlashPhase::Done));
    emit(
        &events,
        FlashEvent::Finished {
            summary: summary.clone(),
        },
    );

    Ok(plan)
}

fn write_installer(
    cfg: &FlashConfig,
    plan: &FlashPlan,
    iso_source: &IsoSource,
    target_mount: &MountGuard,
    events: &Option<Sender<FlashEvent>>,
    data: &mut Manifest,
) -> Result<()> {
    emit(
        events,
        FlashEvent::Log(format!(
            "Mounted target partition at {}",
            target_mount.path().display()
        )),
    );

    // 6. Copy ISO files with streaming progress (skipping install.wim if Fat32WimSplit)
    emit(events, FlashEvent::Phase(FlashPhase::CopyFiles));
    let skip_wim_rel = if matches!(plan.resolved_fs, ResolvedFsMode::Fat32WimSplit) {
        plan.iso_info.install_wim_path.clone()
    } else {
        None
    };

    let (files_to_copy, total_copy_bytes) =
        collect_files_to_copy(iso_source.root(), skip_wim_rel.as_deref())?;
    copy_files_with_progress(
        iso_source.root(),
        target_mount.path(),
        &files_to_copy,
        total_copy_bytes,
        events,
        cfg.verify.then_some(data),
    )?;

    // 7. Split install.wim -> install.swm if FAT32 + WIM split mode
    if let Some(ref wim_rel) = skip_wim_rel {
        emit(events, FlashEvent::Phase(FlashPhase::SplitWim));
        let src_wim = find_case_insensitive_path(iso_source.root(), wim_rel)
            .with_context(|| format!("Could not locate {wim_rel} inside mounted ISO"))?;
        let dst_parent = target_mount
            .path()
            .join(Path::new(wim_rel).parent().unwrap_or(Path::new("sources")));
        fs::create_dir_all(&dst_parent)?;
        let dst_swm = dst_parent.join("install.swm");

        emit(
            events,
            FlashEvent::Log(format!(
                "Splitting {} -> {} ({} MiB chunks for Secure Boot FAT32)...",
                src_wim.display(),
                dst_swm.display(),
                WIM_SPLIT_CHUNK_MIB
            )),
        );
        run_wimsplit(&src_wim, &dst_swm, WIM_SPLIT_CHUNK_MIB, events)?;
    }

    // 8. Post-processing: missing EFI bootloader fallback, autounattend.xml, drivers, legacy BIOS
    emit(events, FlashEvent::Phase(FlashPhase::PostProcess));

    // Legacy Windows 7/8 x64 ISO fix: extract bootmgfw.efi if efi/boot/bootx64.efi is absent
    if !plan.iso_info.has_uefi_bootloader()
        && command_exists("wimextract")
        && let Some(ref wim_rel) = plan.iso_info.install_wim_path
        && let Some(src_wim) = find_case_insensitive_path(iso_source.root(), wim_rel)
    {
        emit(
            events,
            FlashEvent::Log(
                "Attempting to extract missing efi/boot/bootx64.efi from install.wim..."
                    .to_string(),
            ),
        );
        if let Err(err) = extract_legacy_bootx64(&src_wim, target_mount.path()) {
            emit(
                events,
                FlashEvent::Log(format!(
                    "Warning: could not extract bootmgfw.efi automatically: {err}"
                )),
            );
        } else {
            emit(
                events,
                FlashEvent::Log("Extracted efi/boot/bootx64.efi successfully.".to_string()),
            );
        }
    }

    // Generate Rufus-style autounattend.xml
    if let Some(xml) = generate_autounattend_xml(&plan.iso_info.arch, &cfg.tweaks) {
        let dest_xml = target_mount.path().join("autounattend.xml");
        fs::write(&dest_xml, xml.as_bytes())
            .with_context(|| format!("Failed to write {}", dest_xml.display()))?;
        if cfg.verify {
            data.record(
                Path::new("autounattend.xml"),
                Sha256::new_with_prefix(xml.as_bytes()),
            );
        }
        emit(
            events,
            FlashEvent::Log(format!(
                "Wrote autounattend.xml for architecture: {}",
                plan.iso_info.arch
            )),
        );
    }

    // Copy optional Windows PE / ARM64 drivers into $WinPEDriver$
    if let Some(ref drv_dir) = cfg.drivers_dir {
        let dest_drv = target_mount.path().join("$WinPEDriver$");
        fs::create_dir_all(&dest_drv)?;
        let count = copy_dir_recursive(drv_dir, &dest_drv)?;
        emit(
            events,
            FlashEvent::Log(format!(
                "Copied {count} driver files into $WinPEDriver$ for Windows Setup."
            )),
        );
    }

    // Optional Legacy BIOS bootloader installation (MBR + x64)
    if cfg.legacy_bios {
        install_legacy_bios_bootloader(&plan.target_path, target_mount.path(), events)?;
    }
    Ok(())
}

struct CopyFileEntry {
    src: PathBuf,
    rel: PathBuf,
}

fn collect_files_to_copy(
    iso_root: &Path,
    skip_wim_rel: Option<&str>,
) -> Result<(Vec<CopyFileEntry>, u64)> {
    let skip_norm = skip_wim_rel.map(|s| s.replace('\\', "/").to_ascii_lowercase());
    let mut files = Vec::new();
    let mut total_bytes = 0u64;

    for entry in WalkDir::new(iso_root).follow_links(false) {
        let entry = entry.context("Error traversing ISO directory")?;
        if entry.file_type().is_dir() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(iso_root)
            .context("Failed stripping ISO prefix")?;
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if let Some(ref skip) = skip_norm
            && rel_str.to_ascii_lowercase() == *skip
        {
            continue;
        }
        let size = entry.metadata()?.len();
        total_bytes = total_bytes.saturating_add(size);
        files.push(CopyFileEntry {
            src: entry.path().to_path_buf(),
            rel: rel.to_path_buf(),
        });
    }

    Ok((files, total_bytes))
}

fn copy_files_with_progress(
    iso_root: &Path,
    target_root: &Path,
    files: &[CopyFileEntry],
    total_bytes: u64,
    events: &Option<Sender<FlashEvent>>,
    mut manifest: Option<&mut Manifest>,
) -> Result<()> {
    // Recreate directory skeleton first (preserves empty dirs too)
    for entry in WalkDir::new(iso_root).follow_links(false) {
        let entry = entry?;
        if entry.file_type().is_dir() {
            let rel = entry.path().strip_prefix(iso_root)?;
            if !rel.as_os_str().is_empty() {
                fs::create_dir_all(target_root.join(rel))?;
            }
        }
    }

    let mut buf = vec![0u8; COPY_BUF_SIZE];
    let mut bytes_copied: u64 = 0;
    let mut since_sync: u64 = 0;
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    for item in files {
        let src_path = &item.src;
        let rel_path = &item.rel;
        let dst_path = target_root.join(rel_path);
        if let Some(parent) = dst_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut src = File::open(src_path)
            .with_context(|| format!("Failed to open ISO file {}", src_path.display()))?;
        let mut dst = File::create(&dst_path)
            .with_context(|| format!("Failed to create target file {}", dst_path.display()))?;

        let rel_display = rel_path.to_string_lossy().to_string();
        let mut hash = manifest.as_ref().map(|_| Sha256::new());

        loop {
            let n = src
                .read(&mut buf)
                .with_context(|| format!("Failed reading {}", src_path.display()))?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n])
                .with_context(|| format!("Failed writing {}", dst_path.display()))?;
            if let Some(hash) = &mut hash {
                hash.update(&buf[..n]);
            }
            bytes_copied = bytes_copied.saturating_add(n as u64);
            since_sync = since_sync.saturating_add(n as u64);

            if since_sync >= FSYNC_INTERVAL_BYTES {
                dst.sync_data()
                    .with_context(|| format!("Failed syncing {}", dst_path.display()))?;
                since_sync = 0;
            }

            if last_emit.elapsed() >= Duration::from_millis(80) {
                emit(
                    events,
                    FlashEvent::CopyProgress {
                        bytes_copied,
                        total_bytes,
                        current_file: rel_display.clone(),
                    },
                );
                last_emit = Instant::now();
            }
        }
        dst.sync_all()
            .with_context(|| format!("Failed syncing {}", dst_path.display()))?;
        if let (Some(data), Some(hash)) = (manifest.as_deref_mut(), hash) {
            data.record(rel_path, hash);
        }
    }

    if bytes_copied != total_bytes {
        bail!("Incomplete copy: expected {total_bytes} bytes, copied {bytes_copied}");
    }
    emit(
        events,
        FlashEvent::CopyProgress {
            bytes_copied: total_bytes,
            total_bytes,
            current_file: "All files copied".to_string(),
        },
    );

    Ok(())
}

fn find_case_insensitive_path(root: &Path, rel: &str) -> Option<PathBuf> {
    let direct = root.join(rel);
    if direct.is_file() {
        return Some(direct);
    }
    let mut cur = root.to_path_buf();
    for component in rel.replace('\\', "/").split('/') {
        if component.is_empty() {
            continue;
        }
        let next = fs::read_dir(&cur).ok()?.find_map(|entry| {
            let entry = entry.ok()?;
            if entry
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case(component)
            {
                Some(entry.path())
            } else {
                None
            }
        })?;
        cur = next;
    }
    if cur.is_file() { Some(cur) } else { None }
}

fn run_wimsplit(
    src_wim: &Path,
    dst_swm: &Path,
    chunk_mib: u64,
    events: &Option<Sender<FlashEvent>>,
) -> Result<()> {
    let mut child = Command::new(resolve_command("wimsplit"))
        .arg(src_wim)
        .arg(dst_swm)
        .arg(chunk_mib.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to spawn wimsplit")?;

    if let Some(stdout) = child.stdout.take() {
        let mut reader = BufReader::new(stdout);
        let mut chunk = [0u8; 512];
        let mut acc = String::new();
        while let Ok(n) = reader.read(&mut chunk) {
            if n == 0 {
                break;
            }
            let text = String::from_utf8_lossy(&chunk[..n]);
            for ch in text.chars() {
                if ch == '\r' || ch == '\n' {
                    let trimmed = acc.trim();
                    if !trimmed.is_empty() {
                        emit(events, FlashEvent::Log(format!("[wimsplit] {trimmed}")));
                    }
                    acc.clear();
                } else {
                    acc.push(ch);
                }
            }
        }
    }

    let output = child
        .wait_with_output()
        .context("Failed waiting for wimsplit")?;
    if !output.status.success() {
        bail!(
            "wimsplit failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

fn extract_legacy_bootx64(src_wim: &Path, target_root: &Path) -> Result<()> {
    let efi_boot_dir = target_root.join("efi").join("boot");
    fs::create_dir_all(&efi_boot_dir)?;
    let out = Command::new(resolve_command("wimextract"))
        .arg(src_wim)
        .arg("1")
        .arg("/Windows/Boot/EFI/bootmgfw.efi")
        .arg(format!("--dest-dir={}", efi_boot_dir.display()))
        .arg("--no-acls")
        .output()
        .context("Failed to run wimextract")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let extracted = efi_boot_dir.join("bootmgfw.efi");
    let bootx64 = efi_boot_dir.join("bootx64.efi");
    if extracted.is_file() {
        fs::rename(extracted, bootx64)?;
        Ok(())
    } else {
        bail!("bootmgfw.efi not produced by wimextract")
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<usize> {
    let mut count = 0;
    for entry in WalkDir::new(src).follow_links(false) {
        let entry = entry?;
        let rel = entry.path().strip_prefix(src)?;
        let out_path = dst.join(rel);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&out_path)?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(entry.path(), &out_path)?;
            count += 1;
        }
    }
    Ok(count)
}

fn install_legacy_bios_bootloader(
    dev_path: &Path,
    target_root: &Path,
    events: &Option<Sender<FlashEvent>>,
) -> Result<()> {
    if command_exists("ms-sys") {
        let out = Command::new(resolve_command("ms-sys"))
            .arg("-7")
            .arg(dev_path)
            .output()
            .context("Failed to run ms-sys")?;
        if out.status.success() {
            emit(
                events,
                FlashEvent::Log("Installed Windows 7/10/11 MBR boot code via ms-sys.".to_string()),
            );
            return Ok(());
        }
    }

    if has_grub_i386_pc() {
        let boot_dir = target_root.join("boot");
        let grub_dir = boot_dir.join("grub");
        fs::create_dir_all(&grub_dir)?;
        let out = Command::new(resolve_command("grub-install"))
            .args([
                "--target=i386-pc",
                "--force",
                "--removable",
                &format!("--boot-directory={}", boot_dir.display()),
            ])
            .arg(dev_path)
            .output()
            .context("Failed to run grub-install --target=i386-pc")?;
        if !out.status.success() {
            bail!(
                "grub-install (i386-pc) failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let grub_cfg = "insmod part_msdos\ninsmod ntfs\ninsmod fat\ninsmod ntldr\nsearch --no-floppy --file --set=root /bootmgr\nntldr /bootmgr\nboot\n";
        fs::write(grub_dir.join("grub.cfg"), grub_cfg)?;
        emit(
            events,
            FlashEvent::Log("Installed GRUB2 Legacy BIOS chainloader for /bootmgr.".to_string()),
        );
        return Ok(());
    }

    emit(
        events,
        FlashEvent::Log(
            "Warning: --legacy-bios requested, but neither `ms-sys` nor `grub-pc-bin` (/usr/lib/grub/i386-pc) is installed. Drive remains UEFI-bootable."
                .to_string(),
        ),
    );
    Ok(())
}

pub(crate) fn sync_with_live_monitoring(
    dev_path: &Path,
    events: &Option<Sender<FlashEvent>>,
) -> Result<()> {
    let dev = dev_path.to_path_buf();
    let handle = thread::spawn(move || {
        // SAFETY: libc::sync() is a safe POSIX syscall that flushes all dirty buffers to disk.
        unsafe { libc::sync() };
        flush_blockdev(&dev)
    });

    while !handle.is_finished() {
        let dirty = read_dirty_writeback_bytes();
        emit(events, FlashEvent::SyncProgress { dirty_bytes: dirty });
        thread::sleep(Duration::from_millis(200));
    }
    handle
        .join()
        .map_err(|_| anyhow::anyhow!("Device flush worker panicked"))??;
    emit(events, FlashEvent::SyncProgress { dirty_bytes: 0 });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncated_source_is_not_reported_as_a_complete_copy() {
        let source = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let file = source.path().join("setup.exe");
        fs::write(&file, b"original").unwrap();
        let (files, total) = collect_files_to_copy(source.path(), None).unwrap();
        fs::write(file, b"short").unwrap();
        let err =
            copy_files_with_progress(source.path(), target.path(), &files, total, &None, None)
                .unwrap_err();
        assert!(err.to_string().contains("Incomplete copy"));
    }
}
