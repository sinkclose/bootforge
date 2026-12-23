use crate::device::{partition_path, unmount_all_partitions, validate_target_device};
use crate::doctor::{command_exists, is_root, resolve_command};
use crate::flasher::sync_with_live_monitoring;
use crate::iso::{IsoSource, inspect_iso};
use crate::partition::{
    MountGuard, apply_partition_script, format_data_partition, format_ext4_partition,
    wait_for_device_node, write_mbr_boot_code,
};
use crate::types::{
    FlashConfig, FlashEvent, FlashPhase, FsMode, IsoInfo, MIN_DISK_OVERHEAD_BYTES, PartitionScheme,
    ResolvedFsMode, format_bytes,
};
use crate::verify::{self, Manifest};
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};
use walkdir::WalkDir;

const COPY_BUF_SIZE: usize = 1024 * 1024;
const ESP_MIB: u64 = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractFs {
    Fat32,
    Ext4,
}

impl fmt::Display for ExtractFs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExtractFs::Fat32 => write!(f, "FAT32 (single partition)"),
            ExtractFs::Ext4 => write!(f, "ext4 + FAT32 ESP (dual partition)"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExtractPlan {
    pub iso_info: IsoInfo,
    pub target_path: PathBuf,
    pub target_size_bytes: u64,
    pub scheme: PartitionScheme,
    pub fs: ExtractFs,
    pub label: String,
    pub has_efi_boot: bool,
    pub has_syslinux_config: bool,
    pub has_grub_config: bool,
}

fn emit(tx: &Option<Sender<FlashEvent>>, event: FlashEvent) {
    if let Some(sender) = tx {
        let _ = sender.send(event);
    }
}

fn sanitize_label(label: &str, fs_mode: ExtractFs) -> String {
    let max_len = match fs_mode {
        ExtractFs::Fat32 => 11,
        ExtractFs::Ext4 => 16,
    };
    let cleaned: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(max_len)
        .collect();
    if cleaned.is_empty() {
        "LINUX_USB".to_string()
    } else if fs_mode == ExtractFs::Fat32 {
        cleaned.to_ascii_uppercase()
    } else {
        cleaned
    }
}

fn extract_label(cfg: &FlashConfig, iso_label: Option<&str>, fs_mode: ExtractFs) -> String {
    let requested = cfg.label.trim();
    let source = if requested.is_empty() || requested.eq_ignore_ascii_case("win_install") {
        iso_label
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| cfg.iso_path.file_stem().and_then(|s| s.to_str()))
            .unwrap_or("LINUX_USB")
    } else {
        requested
    };
    sanitize_label(source, fs_mode)
}

/// Validate config, ISO and target device and produce a Linux extract plan.
pub fn build_extract_plan(cfg: &FlashConfig) -> Result<ExtractPlan> {
    if cfg.raw {
        bail!("Choose either --raw or --extract, not both.");
    }
    if cfg.windows_to_go.is_some() {
        bail!("Windows To Go cannot be combined with Linux extract mode.");
    }
    if cfg.legacy_bios {
        bail!("--legacy-bios is a Windows MBR-only option and does not apply to extract mode.");
    }
    if cfg.drivers_dir.is_some() {
        bail!("--drivers does not apply to Linux extract mode.");
    }
    if cfg.tweaks.any_enabled() {
        bail!("Windows installer tweaks do not apply to Linux extract mode.");
    }

    let iso_info = inspect_iso(&cfg.iso_path)?;
    if iso_info.is_likely_windows_iso() {
        bail!(
            "{} looks like a Windows installer ISO. Extract mode is for Linux/BSD ISOs; Windows ISOs use installer mode (omit --extract).",
            cfg.iso_path.display()
        );
    }

    let device = validate_target_device(&cfg.target_device, cfg.allow_non_removable)?;
    let scheme = cfg.scheme.unwrap_or(PartitionScheme::Gpt);

    let fs_mode = match cfg.fs_mode {
        FsMode::Auto => {
            if iso_info.oversized_files.is_empty() {
                ExtractFs::Fat32
            } else {
                ExtractFs::Ext4
            }
        }
        FsMode::Fat32 => {
            if !iso_info.oversized_files.is_empty() {
                let list: Vec<String> = iso_info
                    .oversized_files
                    .iter()
                    .map(|(p, s)| format!("{p} ({})", format_bytes(*s)))
                    .collect();
                bail!(
                    "FAT32 cannot store files > 4 GiB: {}. Use `--fs ext4` for extract mode.",
                    list.join(", ")
                );
            }
            ExtractFs::Fat32
        }
        FsMode::Ext4 => ExtractFs::Ext4,
        FsMode::Ntfs => {
            bail!("NTFS is not supported in Linux extract mode; use `--fs fat32` or `--fs ext4`.")
        }
    };

    let overhead = match fs_mode {
        ExtractFs::Fat32 => MIN_DISK_OVERHEAD_BYTES,
        ExtractFs::Ext4 => (ESP_MIB + 64) * 1024 * 1024,
    };
    ensure!(
        device.size_bytes >= iso_info.total_content_bytes.saturating_add(overhead),
        "Target drive {} ({}) is too small for extracted ISO contents ({} + {} overhead).",
        device.path.display(),
        format_bytes(device.size_bytes),
        format_bytes(iso_info.total_content_bytes),
        format_bytes(overhead)
    );

    let has_syslinux_config = iso_info.has_isolinux_cfg || iso_info.has_syslinux_cfg;
    let has_efi_boot = iso_info.has_uefi_bootloader();
    let has_grub_config = iso_info.has_boot_grub_cfg;
    let label = extract_label(cfg, iso_info.volume_label.as_deref(), fs_mode);

    Ok(ExtractPlan {
        iso_info,
        target_path: device.path,
        target_size_bytes: device.size_bytes,
        scheme,
        fs: fs_mode,
        label,
        has_efi_boot,
        has_syslinux_config,
        has_grub_config,
    })
}

#[derive(Debug, Clone)]
struct ExtractLayout {
    root_partition: PathBuf,
    esp_partition: Option<PathBuf>,
}

fn query_blockdev_u64(device: &Path, flag: &str) -> Result<u64> {
    let out = Command::new(resolve_command("blockdev"))
        .args([flag])
        .arg(device)
        .output()
        .with_context(|| format!("Failed to run blockdev {flag} on {}", device.display()))?;
    if !out.status.success() {
        bail!(
            "blockdev {flag} failed on {}: {}",
            device.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u64>()
        .with_context(|| format!("Failed to parse blockdev {flag} output"))
}

fn create_extract_layout(
    device_path: &Path,
    device_size: u64,
    scheme: PartitionScheme,
    fs_mode: ExtractFs,
) -> Result<ExtractLayout> {
    let sector_size = query_blockdev_u64(device_path, "--getss")?;
    let total_bytes = query_blockdev_u64(device_path, "--getsize64")?;
    if !(512..=4096).contains(&sector_size) || !sector_size.is_power_of_two() {
        bail!("Unsupported logical sector size: {sector_size}");
    }
    if total_bytes != device_size || total_bytes % sector_size != 0 {
        bail!(
            "Unexpected device size for {}. Refresh the drive list.",
            device_path.display()
        );
    }
    let total_sectors = total_bytes / sector_size;
    let mib_sectors = (1024 * 1024) / sector_size;

    const ESP_TYPE_GPT: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
    const LINUX_TYPE_GPT: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";

    let (script, root_part, esp_part) = match (scheme, fs_mode) {
        (PartitionScheme::Gpt, ExtractFs::Fat32) => {
            let reserved = 2 * mib_sectors;
            if total_sectors <= reserved + mib_sectors {
                bail!("Target drive is too small for extract layout.");
            }
            let size = total_sectors - reserved;
            (
                format!(
                    "label: gpt\nstart={mib_sectors}, size={size}, type={ESP_TYPE_GPT}, name=\"LINUX_ESP\"\n"
                ),
                partition_path(device_path, 1),
                None,
            )
        }
        (PartitionScheme::Mbr, ExtractFs::Fat32) => {
            let reserved = 2 * mib_sectors;
            if total_sectors <= reserved + mib_sectors {
                bail!("Target drive is too small for extract layout.");
            }
            let size = total_sectors - reserved;
            (
                format!("label: dos\nstart={mib_sectors}, size={size}, type=ef, bootable\n"),
                partition_path(device_path, 1),
                None,
            )
        }
        (PartitionScheme::Gpt, ExtractFs::Ext4) => {
            let esp_sectors = ESP_MIB * mib_sectors;
            let reserved = mib_sectors + esp_sectors + mib_sectors;
            if total_sectors <= reserved + mib_sectors {
                bail!("Target drive is too small for dual-partition extract layout.");
            }
            let data_sectors = total_sectors - reserved;
            (
                format!(
                    "label: gpt\n\
                     start={mib_sectors}, size={esp_sectors}, type={ESP_TYPE_GPT}, name=\"ESP\"\n\
                     size={data_sectors}, type={LINUX_TYPE_GPT}, name=\"LINUX\"\n"
                ),
                partition_path(device_path, 2),
                Some(partition_path(device_path, 1)),
            )
        }
        (PartitionScheme::Mbr, ExtractFs::Ext4) => {
            let esp_sectors = ESP_MIB * mib_sectors;
            let reserved = mib_sectors + esp_sectors + mib_sectors;
            if total_sectors <= reserved + mib_sectors {
                bail!("Target drive is too small for dual-partition extract layout.");
            }
            let data_sectors = total_sectors - reserved;
            (
                format!(
                    "label: dos\n\
                     start={mib_sectors}, size={esp_sectors}, type=ef\n\
                     size={data_sectors}, type=83, bootable\n"
                ),
                partition_path(device_path, 2),
                Some(partition_path(device_path, 1)),
            )
        }
    };

    apply_partition_script(device_path, &script)?;
    wait_for_device_node(&root_part, Duration::from_secs(10))?;
    if let Some(ref esp) = esp_part {
        wait_for_device_node(esp, Duration::from_secs(10))?;
    }
    Ok(ExtractLayout {
        root_partition: root_part,
        esp_partition: esp_part,
    })
}

fn find_case_insensitive_path(root: &Path, rel: &[&str]) -> Option<PathBuf> {
    let mut cur = root.to_path_buf();
    for component in rel {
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
    Some(cur)
}

fn find_syslinux_config(iso_root: &Path) -> Option<PathBuf> {
    for rel in [
        &["isolinux", "isolinux.cfg"][..],
        &["syslinux", "syslinux.cfg"][..],
        &["boot", "syslinux", "syslinux.cfg"][..],
        &["boot", "isolinux", "isolinux.cfg"][..],
        &["extlinux", "extlinux.conf"][..],
        &["isolinux.cfg"][..],
        &["syslinux.cfg"][..],
    ] {
        if let Some(p) = find_case_insensitive_path(iso_root, rel)
            && p.is_file()
        {
            return Some(p);
        }
    }
    None
}

fn copy_dir_deref(src: &Path, dst: &Path) -> Result<usize> {
    fs::create_dir_all(dst)?;
    let mut count = 0;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::metadata(&path)?;
        let out = dst.join(entry.file_name());
        if meta.is_dir() {
            count += copy_dir_deref(&path, &out)?;
        } else if meta.is_file() {
            fs::copy(&path, &out)?;
            count += 1;
        }
    }
    Ok(count)
}

fn host_syslinux_modules_dir() -> Option<PathBuf> {
    [
        "/usr/lib/syslinux/modules/bios",
        "/usr/share/syslinux",
        "/usr/lib/syslinux",
    ]
    .into_iter()
    .map(PathBuf::from)
    .find(|p| p.is_dir())
}

fn copy_host_syslinux_modules(dst: &Path, events: &Option<Sender<FlashEvent>>) -> Result<usize> {
    let Some(src) = host_syslinux_modules_dir() else {
        return Ok(0);
    };
    let mut count = 0;
    for entry in fs::read_dir(&src)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_c32 = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("c32"));
        if !is_c32 {
            continue;
        }
        fs::copy(&path, dst.join(entry.file_name()))?;
        count += 1;
    }
    if count > 0 {
        emit(
            events,
            FlashEvent::Log(format!(
                "Installed {count} syslinux modules from {}",
                src.display()
            )),
        );
    }
    Ok(count)
}

/// Prepare `/syslinux` on the target from the ISO's isolinux/syslinux directory and config.
fn prepare_syslinux_files(
    iso_root: &Path,
    target_root: &Path,
    events: &Option<Sender<FlashEvent>>,
) -> Result<bool> {
    let Some(cfg_path) = find_syslinux_config(iso_root) else {
        return Ok(false);
    };
    let src_dir = cfg_path.parent().context("syslinux config has no parent")?;
    let dst_dir = target_root.join("syslinux");
    if dst_dir.exists() {
        fs::remove_dir_all(&dst_dir)?;
    }
    let count = copy_dir_deref(src_dir, &dst_dir)?;
    let config_text = fs::read_to_string(&cfg_path).unwrap_or_default();
    let rewritten = config_text
        .replace("/isolinux/", "/syslinux/")
        .replace("isolinux/", "syslinux/")
        .replace("/isolinux", "/syslinux")
        .replace("isolinux.cfg", "syslinux.cfg");
    fs::write(dst_dir.join("syslinux.cfg"), rewritten.as_bytes())?;
    // extlinux looks for extlinux.conf in the directory where ldlinux.sys is installed.
    fs::write(dst_dir.join("extlinux.conf"), rewritten.as_bytes())?;
    let modules = copy_host_syslinux_modules(&dst_dir, events)?;
    emit(
        events,
        FlashEvent::Log(format!(
            "Prepared /syslinux from {} ({count} files, {modules} host modules, config {})",
            src_dir.display(),
            cfg_path.file_name().unwrap_or_default().to_string_lossy()
        )),
    );
    Ok(true)
}

struct CopyCtx<'a> {
    events: &'a Option<Sender<FlashEvent>>,
    manifest: Option<&'a mut Manifest>,
    bytes_copied: u64,
    total_bytes: u64,
    last_emit: Instant,
    last_sync: u64,
    preserve_symlinks: bool,
}

impl CopyCtx<'_> {
    fn emit_progress(&mut self, file: &str) {
        if self.last_emit.elapsed() >= Duration::from_millis(80) {
            emit(
                self.events,
                FlashEvent::CopyProgress {
                    bytes_copied: self.bytes_copied,
                    total_bytes: self.total_bytes.max(self.bytes_copied),
                    current_file: file.to_string(),
                },
            );
            self.last_emit = Instant::now();
        }
    }
}

fn skip_from_manifest(rel: &Path) -> bool {
    // /syslinux is regenerated/rewritten during bootloader setup.
    rel.components().next().is_some_and(|c| {
        c.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case("syslinux")
    })
}

fn copy_regular_file(
    src: &Path,
    dst: &Path,
    rel: &Path,
    keep_permissions: bool,
    ctx: &mut CopyCtx<'_>,
) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut input = File::open(src).with_context(|| format!("Failed to open {}", src.display()))?;
    let mut output =
        File::create(dst).with_context(|| format!("Failed to create {}", dst.display()))?;
    let mut hash = ctx.manifest.as_ref().map(|_| Sha256::new());
    let mut buf = vec![0u8; COPY_BUF_SIZE];
    loop {
        let n = input
            .read(&mut buf)
            .with_context(|| format!("Failed reading {}", src.display()))?;
        if n == 0 {
            break;
        }
        output
            .write_all(&buf[..n])
            .with_context(|| format!("Failed writing {}", dst.display()))?;
        if let Some(hash) = &mut hash {
            hash.update(&buf[..n]);
        }
        ctx.bytes_copied = ctx.bytes_copied.saturating_add(n as u64);
        // Avoid fsync per MiB; files are synced on unmount and block flush.
        let _ = ctx.last_sync;
        ctx.emit_progress(&rel.to_string_lossy());
    }
    output.sync_all()?;
    if keep_permissions {
        let perms = fs::metadata(src)?.permissions();
        fs::set_permissions(dst, perms)?;
    }
    if let (Some(manifest), Some(hash)) = (ctx.manifest.as_deref_mut(), hash)
        && !skip_from_manifest(rel)
    {
        manifest.record(rel, hash);
    }
    Ok(())
}

fn copy_tree(
    src_root: &Path,
    dst_root: &Path,
    keep_permissions: bool,
    ctx: &mut CopyCtx<'_>,
) -> Result<()> {
    copy_tree_with_prefix(src_root, dst_root, keep_permissions, Path::new(""), ctx)
}

fn copy_tree_with_prefix(
    src_root: &Path,
    dst_root: &Path,
    keep_permissions: bool,
    manifest_prefix: &Path,
    ctx: &mut CopyCtx<'_>,
) -> Result<()> {
    fs::create_dir_all(dst_root)?;
    let mut dir_modes: Vec<(PathBuf, fs::Permissions)> = Vec::new();
    for entry in WalkDir::new(src_root).follow_links(false).min_depth(1) {
        let entry = entry?;
        let rel = entry.path().strip_prefix(src_root)?.to_path_buf();
        let dst = dst_root.join(&rel);
        let file_type = entry.file_type();
        if file_type.is_dir() {
            fs::create_dir_all(&dst)?;
            if keep_permissions {
                let perms = fs::metadata(entry.path())?.permissions();
                dir_modes.push((dst, perms));
            }
        } else if file_type.is_symlink() {
            let target = fs::read_link(entry.path())?;
            if ctx.preserve_symlinks {
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                let _ = fs::remove_file(&dst);
                symlink(&target, &dst)
                    .with_context(|| format!("Failed creating symlink {}", dst.display()))?;
            } else {
                let resolved = if target.is_absolute() {
                    target.clone()
                } else {
                    entry
                        .path()
                        .parent()
                        .unwrap_or_else(|| Path::new("/"))
                        .join(&target)
                };
                match fs::metadata(&resolved) {
                    Ok(meta) if meta.is_file() => {
                        let rel = manifest_prefix.join(&rel);
                        copy_regular_file(&resolved, &dst, &rel, keep_permissions, ctx)?;
                    }
                    Ok(meta) if meta.is_dir() => {
                        // Self-referential directory links (e.g. /ubuntu -> .) cannot be
                        // represented on FAT32; skip them to avoid recursive copies.
                    }
                    _ => {}
                }
            }
        } else if file_type.is_file() {
            let rel = manifest_prefix.join(&rel);
            copy_regular_file(entry.path(), &dst, &rel, keep_permissions, ctx)?;
        }
    }
    if keep_permissions {
        for (path, perms) in dir_modes.into_iter().rev() {
            if path != dst_root {
                let _ = fs::set_permissions(path, perms);
            }
        }
    }
    Ok(())
}

fn tree_size(root: &Path) -> Result<u64> {
    let mut total = 0u64;
    for entry in WalkDir::new(root) {
        let entry = entry?;
        if entry.file_type().is_file() {
            total = total.saturating_add(entry.metadata().map(|m| m.len()).unwrap_or(0));
        }
    }
    Ok(total)
}

fn install_syslinux_on_fat32(part: &Path, events: &Option<Sender<FlashEvent>>) -> Result<bool> {
    if !command_exists("syslinux") {
        emit(
            events,
            FlashEvent::Log(
                "Note: `syslinux` is not installed; BIOS bootloader not written (UEFI boot still works). Install package `syslinux` for Legacy BIOS.".into(),
            ),
        );
        return Ok(false);
    }
    let out = Command::new(resolve_command("syslinux"))
        .args(["--install", "-d", "/syslinux"])
        .arg(part)
        .output()
        .context("Failed to run syslinux")?;
    if !out.status.success() {
        bail!(
            "syslinux --install failed on {}: {}",
            part.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    emit(
        events,
        FlashEvent::Log(format!(
            "Installed syslinux boot sector and ldlinux.sys on {}",
            part.display()
        )),
    );
    Ok(true)
}

fn install_extlinux_on_ext4(
    root_mount: &Path,
    events: &Option<Sender<FlashEvent>>,
) -> Result<bool> {
    if !command_exists("extlinux") {
        emit(
            events,
            FlashEvent::Log(
                "Note: `extlinux` is not installed; BIOS bootloader not written (UEFI boot still works). Install package `extlinux` for Legacy BIOS.".into(),
            ),
        );
        return Ok(false);
    }
    let dir = root_mount.join("syslinux");
    ensure!(dir.is_dir(), "Missing /syslinux directory for extlinux");
    let out = Command::new(resolve_command("extlinux"))
        .arg("--install")
        .arg(&dir)
        .output()
        .context("Failed to run extlinux")?;
    if !out.status.success() {
        bail!(
            "extlinux --install failed on {}: {}",
            dir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    emit(
        events,
        FlashEvent::Log(format!(
            "Installed extlinux boot sector and ldlinux.sys in {}",
            dir.display()
        )),
    );
    Ok(true)
}

fn try_install_grub_bios(
    device_path: &Path,
    root_mount: &Path,
    scheme: PartitionScheme,
    events: &Option<Sender<FlashEvent>>,
) -> Result<bool> {
    let modules_dir = Path::new("/usr/lib/grub/i386-pc");
    if !command_exists("grub-install") || !modules_dir.is_dir() {
        return Ok(false);
    }
    if scheme == PartitionScheme::Gpt {
        emit(
            events,
            FlashEvent::Log(
                "Note: GRUB BIOS on GPT needs a bios_grub partition; not installing GRUB BIOS. Use syslinux/extlinux or UEFI.".into(),
            ),
        );
        return Ok(false);
    }
    let boot_dir = root_mount.join("boot");
    let out = Command::new(resolve_command("grub-install"))
        .arg("--target=i386-pc")
        .arg("--no-nvram")
        .arg(format!("--boot-directory={}", boot_dir.display()))
        .arg(device_path)
        .output()
        .context("Failed to run grub-install (i386-pc)")?;
    if !out.status.success() {
        emit(
            events,
            FlashEvent::Log(format!(
                "Warning: grub-install (i386-pc) failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )),
        );
        return Ok(false);
    }
    emit(
        events,
        FlashEvent::Log(
            "Installed GRUB2 Legacy BIOS bootloader (grub-install --target=i386-pc).".into(),
        ),
    );
    Ok(true)
}

fn write_syslinux_mbr_code(
    device_path: &Path,
    scheme: PartitionScheme,
    events: &Option<Sender<FlashEvent>>,
) -> Result<()> {
    let candidates: &[&str] = match scheme {
        PartitionScheme::Gpt => &[
            "/usr/lib/syslinux/mbr/gptmbr.bin",
            "/usr/share/syslinux/gptmbr.bin",
            "/usr/lib/syslinux/gptmbr.bin",
        ],
        PartitionScheme::Mbr => &[
            "/usr/lib/syslinux/mbr/mbr.bin",
            "/usr/share/syslinux/mbr.bin",
            "/usr/lib/syslinux/mbr.bin",
        ],
    };
    let Some(path) = candidates.iter().map(PathBuf::from).find(|p| p.is_file()) else {
        emit(
            events,
            FlashEvent::Log(
                "Warning: syslinux MBR/GPT boot code (mbr.bin / gptmbr.bin) not found; Legacy BIOS boot may fail. Install syslinux-common."
                    .into(),
            ),
        );
        return Ok(());
    };
    let code = fs::read(&path)?;
    write_mbr_boot_code(device_path, &code)?;
    emit(
        events,
        FlashEvent::Log(format!("Wrote boot code from {}", path.display())),
    );
    Ok(())
}

fn copy_efi_tree(
    iso_root: &Path,
    esp_mount: &Path,
    ctx: &mut CopyCtx<'_>,
    events: &Option<Sender<FlashEvent>>,
) -> Result<bool> {
    let Some(efi_dir) = find_case_insensitive_path(iso_root, &["EFI"]) else {
        return Ok(false);
    };
    if !efi_dir.is_dir() {
        return Ok(false);
    }
    copy_tree_with_prefix(
        &efi_dir,
        &esp_mount.join("EFI"),
        false,
        Path::new("EFI"),
        ctx,
    )?;
    emit(
        events,
        FlashEvent::Log(format!(
            "Copied ISO EFI boot tree from {} to ESP",
            efi_dir.display()
        )),
    );
    Ok(true)
}

/// Extract a Linux ISO to FAT32 or ext4 and install boot files/bootloaders.
pub fn flash_linux_usb(
    cfg: &FlashConfig,
    events: Option<Sender<FlashEvent>>,
) -> Result<ExtractPlan> {
    emit(&events, FlashEvent::Phase(FlashPhase::Preflight));

    if !cfg.dry_run && !is_root() {
        bail!(
            "Root privileges are required to partition, format, and mount USB drives. Re-run with `sudo`."
        );
    }

    let plan = build_extract_plan(cfg)?;
    emit(
        &events,
        FlashEvent::Log(format!(
            "ISO: {} | Content: {} ({} files)",
            plan.iso_info.path.display(),
            format_bytes(plan.iso_info.total_content_bytes),
            plan.iso_info.file_count
        )),
    );
    emit(
        &events,
        FlashEvent::Log(format!(
            "Plan: {} | {} | Label: {} | UEFI boot files: {} | syslinux config: {}",
            plan.scheme,
            plan.fs,
            plan.label,
            if plan.has_efi_boot { "yes" } else { "no" },
            if plan.has_syslinux_config {
                "yes"
            } else {
                "no"
            }
        )),
    );

    if cfg.dry_run {
        emit(
            &events,
            FlashEvent::Finished {
                summary: format!(
                    "Dry run complete — would extract {} ({}) onto {} using {} / {}",
                    plan.iso_info.path.display(),
                    plan.iso_info.arch,
                    plan.target_path.display(),
                    plan.scheme,
                    plan.fs
                ),
            },
        );
        return Ok(plan);
    }

    let device = validate_target_device(&cfg.target_device, cfg.allow_non_removable)?;
    if device.path != plan.target_path || device.size_bytes != plan.target_size_bytes {
        bail!("Target changed during preparation");
    }

    emit(&events, FlashEvent::Phase(FlashPhase::Unmount));
    let unmounted = unmount_all_partitions(&device)?;
    for mp in unmounted {
        emit(&events, FlashEvent::Log(format!("Unmounted {mp}")));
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

    emit(&events, FlashEvent::Phase(FlashPhase::Partition));
    let layout = create_extract_layout(&device.path, device.size_bytes, plan.scheme, plan.fs)?;
    emit(
        &events,
        FlashEvent::Log(format!(
            "Created root partition: {}",
            layout.root_partition.display()
        )),
    );
    if let Some(ref esp) = layout.esp_partition {
        emit(
            &events,
            FlashEvent::Log(format!("Created EFI system partition: {}", esp.display())),
        );
    }

    emit(&events, FlashEvent::Phase(FlashPhase::Format));
    match plan.fs {
        ExtractFs::Fat32 => {
            format_data_partition(&layout.root_partition, ResolvedFsMode::Fat32, &plan.label)?;
            emit(
                &events,
                FlashEvent::Log(format!(
                    "Formatted {} as FAT32 ({})",
                    layout.root_partition.display(),
                    plan.label
                )),
            );
        }
        ExtractFs::Ext4 => {
            let esp = layout
                .esp_partition
                .as_ref()
                .context("Missing ESP partition")?;
            format_data_partition(esp, ResolvedFsMode::Fat32, "EFI")?;
            format_ext4_partition(&layout.root_partition, &plan.label)?;
            emit(
                &events,
                FlashEvent::Log(format!(
                    "Formatted {} as FAT32 (EFI) and {} as ext4 ({})",
                    esp.display(),
                    layout.root_partition.display(),
                    plan.label
                )),
            );
        }
    }

    emit(&events, FlashEvent::Phase(FlashPhase::MountIso));
    let iso_source = IsoSource::open(&cfg.iso_path)?;

    let mut data_manifest = Manifest::default();
    let mut boot_manifest = Manifest::default();
    let had_syslinux;
    let mut bios_boot_installed = false;
    let efi_copied;

    let mut total_bytes = plan.iso_info.total_content_bytes;
    if plan.fs == ExtractFs::Ext4
        && let Some(efi_dir) = find_case_insensitive_path(iso_source.root(), &["EFI"])
        && efi_dir.is_dir()
    {
        total_bytes = total_bytes.saturating_add(tree_size(&efi_dir).unwrap_or(0));
    }

    {
        emit(&events, FlashEvent::Phase(FlashPhase::CopyFiles));
        let root_mount = match plan.fs {
            ExtractFs::Fat32 => MountGuard::mount(&layout.root_partition, ResolvedFsMode::Fat32)?,
            ExtractFs::Ext4 => MountGuard::mount_ext4(&layout.root_partition)?,
        };
        let mut ctx = CopyCtx {
            events: &events,
            manifest: if cfg.verify {
                Some(&mut data_manifest)
            } else {
                None
            },
            bytes_copied: 0,
            total_bytes,
            last_emit: Instant::now() - Duration::from_secs(1),
            last_sync: 0,
            preserve_symlinks: plan.fs == ExtractFs::Ext4,
        };
        copy_tree(
            iso_source.root(),
            root_mount.path(),
            plan.fs == ExtractFs::Ext4,
            &mut ctx,
        )?;
        emit(
            &events,
            FlashEvent::CopyProgress {
                bytes_copied: ctx.bytes_copied,
                total_bytes: ctx.total_bytes.max(ctx.bytes_copied),
                current_file: "ISO files extracted".to_string(),
            },
        );
        emit(
            &events,
            FlashEvent::Log(format!(
                "Extracted {} into {}",
                format_bytes(ctx.bytes_copied),
                root_mount.path().display()
            )),
        );

        let esp_mount = if plan.fs == ExtractFs::Ext4 {
            let esp = layout
                .esp_partition
                .as_ref()
                .context("Missing ESP partition")?;
            let esp_mount = MountGuard::mount(esp, ResolvedFsMode::Fat32)?;
            let mut boot_ctx = CopyCtx {
                events: &events,
                manifest: if cfg.verify {
                    Some(&mut boot_manifest)
                } else {
                    None
                },
                bytes_copied: ctx.bytes_copied,
                total_bytes: ctx.total_bytes.max(ctx.bytes_copied),
                last_emit: Instant::now() - Duration::from_secs(1),
                last_sync: 0,
                preserve_symlinks: false,
            };
            efi_copied =
                copy_efi_tree(iso_source.root(), esp_mount.path(), &mut boot_ctx, &events)?;
            Some((esp_mount, boot_ctx.bytes_copied))
        } else {
            efi_copied = plan.has_efi_boot
                || find_case_insensitive_path(iso_source.root(), &["EFI"]).is_some();
            None
        };

        had_syslinux = prepare_syslinux_files(iso_source.root(), root_mount.path(), &events)?;
        if !had_syslinux && !plan.has_syslinux_config {
            emit(
                &events,
                FlashEvent::Log(
                    "Note: no isolinux/syslinux configuration found in ISO; skipping syslinux setup.".into(),
                ),
            );
        }

        emit(&events, FlashEvent::Phase(FlashPhase::InstallBootloader));
        if plan.fs == ExtractFs::Fat32 {
            if efi_copied {
                emit(
                    &events,
                    FlashEvent::Log(
                        "UEFI boot files copied to /EFI on the FAT32 partition (Secure Boot compatible if signed by vendor)."
                            .into(),
                    ),
                );
            } else {
                emit(
                    &events,
                    FlashEvent::Log(
                        "Note: no /EFI bootloader directory found in ISO; UEFI boot may not be available."
                            .into(),
                    ),
                );
            }
        } else {
            if efi_copied {
                emit(
                    &events,
                    FlashEvent::Log(
                        "UEFI boot tree copied to ESP; ISO EFI configs typically locate the ext4 root by marker files."
                            .into(),
                    ),
                );
            } else {
                emit(
                    &events,
                    FlashEvent::Log(
                        "Note: no /EFI bootloader directory found in ISO; UEFI boot may not be available."
                            .into(),
                    ),
                );
            }
        }

        if had_syslinux {
            if plan.fs == ExtractFs::Ext4 {
                bios_boot_installed = install_extlinux_on_ext4(root_mount.path(), &events)?;
            }
        } else if plan.has_grub_config
            || find_case_insensitive_path(iso_source.root(), &["boot", "grub", "grub.cfg"])
                .is_some()
        {
            bios_boot_installed =
                try_install_grub_bios(&device.path, root_mount.path(), plan.scheme, &events)?;
        }

        // Keep ESP guard alive until root copy is finished, then unmount both cleanly.
        if let Some((esp_mount, _)) = esp_mount {
            esp_mount.unmount()?;
        }
        root_mount.unmount()?;
    }
    emit(
        &events,
        FlashEvent::Log("Unmounted target partitions.".to_string()),
    );
    drop(iso_source);

    if plan.fs == ExtractFs::Fat32 && had_syslinux {
        bios_boot_installed = install_syslinux_on_fat32(&layout.root_partition, &events)?;
    }
    if bios_boot_installed {
        write_syslinux_mbr_code(&device.path, plan.scheme, &events)?;
    } else if had_syslinux {
        emit(
            &events,
            FlashEvent::Log(
                "Note: legacy BIOS bootloader was not installed; the drive can still boot via UEFI."
                    .into(),
            ),
        );
    }

    emit(&events, FlashEvent::Phase(FlashPhase::SyncBuffers));
    sync_with_live_monitoring(&device.path, &events)?;

    if cfg.verify {
        emit(&events, FlashEvent::Phase(FlashPhase::Verify));
        let mounted = match plan.fs {
            ExtractFs::Fat32 => {
                MountGuard::read_only(&layout.root_partition, ResolvedFsMode::Fat32)?
            }
            ExtractFs::Ext4 => MountGuard::read_only_ext4(&layout.root_partition)?,
        };
        data_manifest.verify(mounted.path(), &events)?;
        mounted.unmount()?;
        if let Some(ref esp) = layout.esp_partition {
            let esp_mount = MountGuard::read_only(esp, ResolvedFsMode::Fat32)?;
            boot_manifest.verify(esp_mount.path(), &events)?;
            esp_mount.unmount()?;
        }
        emit(&events, FlashEvent::Log("Verification passed.".into()));
    }

    let summary = format!(
        "Successfully extracted {} to {} using {} / {}!",
        plan.iso_info.path.display(),
        plan.target_path.display(),
        plan.scheme,
        plan.fs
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_extract_labels() {
        assert_eq!(sanitize_label("My Linux!", ExtractFs::Fat32), "MYLINUX");
        assert_eq!(
            sanitize_label("My Linux USB", ExtractFs::Ext4),
            "MyLinuxUSB"
        );
        assert_eq!(sanitize_label("!!!", ExtractFs::Fat32), "LINUX_USB");
    }

    #[test]
    fn default_extract_label_comes_from_iso_name() {
        let cfg = FlashConfig {
            check_blocks: false,
            verify: false,
            windows_to_go: None,
            iso_path: PathBuf::from("/tmp/ubuntu-24.04-desktop-amd64.iso"),
            target_device: PathBuf::from("/dev/null"),
            scheme: None,
            fs_mode: FsMode::Auto,
            label: "WIN_INSTALL".into(),
            tweaks: Default::default(),
            drivers_dir: None,
            legacy_bios: false,
            allow_non_removable: true,
            dry_run: true,
            raw: false,
            extract: true,
        };
        assert_eq!(extract_label(&cfg, None, ExtractFs::Fat32), "UBUNTU-2404");
        assert_eq!(
            extract_label(&cfg, None, ExtractFs::Ext4),
            "ubuntu-2404-desk"
        );
        assert_eq!(
            extract_label(&cfg, Some("Ubuntu 24.04 amd64"), ExtractFs::Fat32),
            "UBUNTU2404A"
        );
        assert_eq!(
            extract_label(&cfg, Some("Ubuntu 24.04 amd64"), ExtractFs::Ext4),
            "Ubuntu2404amd64"
        );
    }

    #[test]
    fn finds_syslinux_config_case_insensitively() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("ISOLINUX")).unwrap();
        fs::write(dir.path().join("ISOLINUX/ISOLINUX.CFG"), "DEFAULT linux\n").unwrap();
        let found = find_syslinux_config(dir.path()).unwrap();
        assert!(found.ends_with("ISOLINUX/ISOLINUX.CFG"));
    }

    #[test]
    fn prepares_rewritten_syslinux_config_and_skips_manifest() {
        let iso = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        fs::create_dir_all(iso.path().join("isolinux")).unwrap();
        fs::write(
            iso.path().join("isolinux/isolinux.cfg"),
            "DEFAULT live\nLABEL live\n  KERNEL /isolinux/vmlinuz\n  APPEND initrd=/isolinux/initrd.img\n",
        )
        .unwrap();
        fs::write(iso.path().join("isolinux/vmlinuz"), b"kernel").unwrap();
        assert!(prepare_syslinux_files(iso.path(), target.path(), &None).unwrap());
        let cfg = fs::read_to_string(target.path().join("syslinux/syslinux.cfg")).unwrap();
        assert!(cfg.contains("/syslinux/vmlinuz"));
        assert!(!cfg.contains("/isolinux/"));
        let ext = fs::read_to_string(target.path().join("syslinux/extlinux.conf")).unwrap();
        assert_eq!(cfg, ext);
        assert!(target.path().join("syslinux/vmlinuz").is_file());
    }

    #[test]
    fn skip_manifest_matches_syslinux_tree_only() {
        assert!(skip_from_manifest(Path::new("syslinux/syslinux.cfg")));
        assert!(skip_from_manifest(Path::new("SYSLINUX/ldlinux.c32")));
        assert!(!skip_from_manifest(Path::new("isolinux/vmlinuz")));
        assert!(!skip_from_manifest(Path::new("boot/grub/grub.cfg")));
    }
}
