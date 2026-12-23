use crate::device::{unmount_all_partitions, validate_target_device};
use crate::doctor::{is_root, resolve_command};
use crate::flasher::sync_with_live_monitoring;
use crate::types::{FlashConfig, FlashEvent, FlashPhase, format_bytes};
use crate::verify;
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

const WRITE_BUF_SIZE: usize = 4 * 1024 * 1024;
const FSYNC_INTERVAL_BYTES: u64 = 32 * 1024 * 1024;
const PROBE_HEADER_BYTES: usize = 64 * 1024;

/// Raw/DD image kind recognized without extracting or mounting the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawKind {
    /// ISO9660 image with an isohybrid MBR/GPT table; can be written byte-for-byte.
    HybridIso,
    /// Raw disk image (.img / .raw / .dd / .bin or a disk image with MBR/GPT).
    DiskImage,
}

impl fmt::Display for RawKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RawKind::HybridIso => write!(f, "hybrid ISO (raw/DD)"),
            RawKind::DiskImage => write!(f, "raw disk image (DD)"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RawImageInfo {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub kind: RawKind,
    pub has_iso9660: bool,
    pub has_gpt: bool,
    pub has_mbr_sig: bool,
    pub has_mbr_table: bool,
    pub bootable_mbr: bool,
    pub has_eltorito: bool,
}

#[derive(Debug, Clone)]
pub struct RawPlan {
    pub image: RawImageInfo,
    pub target_path: PathBuf,
    pub target_size_bytes: u64,
}

fn emit(tx: &Option<Sender<FlashEvent>>, event: FlashEvent) {
    if let Some(sender) = tx {
        let _ = sender.send(event);
    }
}

fn raw_extension(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "img" | "raw" | "dd" | "bin"
        )
    })
}

fn is_hybrid_iso_header(header: &[u8]) -> bool {
    let has_iso9660 = header.len() >= 32768 + 6 && &header[32768 + 1..32768 + 6] == b"CD001";
    if !has_iso9660 {
        return false;
    }
    let has_mbr_sig = header.len() >= 512 && header[510] == 0x55 && header[511] == 0xAA;
    if !has_mbr_sig {
        return false;
    }
    let mut has_mbr_table = false;
    let mut bootable_mbr = false;
    if header.len() >= 512 {
        for entry in (446..510).step_by(16) {
            if header[entry + 4] != 0 {
                has_mbr_table = true;
                if header[entry] & 0x80 != 0 {
                    bootable_mbr = true;
                }
            }
        }
    }
    let has_gpt = header.len() >= 520 && &header[512..520] == b"EFI PART";
    has_mbr_table && (bootable_mbr || has_gpt)
}

fn analyze_header(header: &[u8], path: PathBuf, size_bytes: u64) -> RawImageInfo {
    let has_mbr_sig = header.len() >= 512 && header[510] == 0x55 && header[511] == 0xAA;
    let mut has_mbr_table = false;
    let mut bootable_mbr = false;
    if has_mbr_sig && header.len() >= 512 {
        for entry in (446..510).step_by(16) {
            if header[entry + 4] != 0 {
                has_mbr_table = true;
                if header[entry] & 0x80 != 0 {
                    bootable_mbr = true;
                }
            }
        }
    }
    let has_gpt = header.len() >= 520 && &header[512..520] == b"EFI PART";
    let has_iso9660 = header.len() >= 32768 + 6 && &header[32768 + 1..32768 + 6] == b"CD001";
    let has_eltorito = header.len() >= 34816 + 40
        && header[34816] == 0
        && &header[34817..34822] == b"CD001"
        && header[34823..].starts_with(b"EL TORITO SPECIFICATION");

    let kind = if has_iso9660 && is_hybrid_iso_header(header) {
        RawKind::HybridIso
    } else {
        RawKind::DiskImage
    };

    RawImageInfo {
        path,
        size_bytes,
        kind,
        has_iso9660,
        has_gpt,
        has_mbr_sig,
        has_mbr_table,
        bootable_mbr,
        has_eltorito,
    }
}

/// Inspect a raw disk image or hybrid ISO and determine whether it can be written byte-for-byte.
pub fn detect_raw_image(path: &Path) -> Result<RawImageInfo> {
    let meta = fs::metadata(path)
        .with_context(|| format!("Image file does not exist: {}", path.display()))?;
    if !meta.is_file() {
        bail!("Raw image path is not a regular file: {}", path.display());
    }
    let size_bytes = meta.len();
    if size_bytes == 0 {
        bail!("Raw image is empty: {}", path.display());
    }

    let mut file =
        File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let header_len = (size_bytes as usize).min(PROBE_HEADER_BYTES);
    let mut header = vec![0u8; header_len];
    file.read_exact(&mut header)
        .with_context(|| format!("Failed to read header of {}", path.display()))?;

    let info = analyze_header(&header, path.to_path_buf(), size_bytes);

    if info.has_iso9660 {
        if info.kind != RawKind::HybridIso {
            bail!(
                "ISO {} is not hybrid/raw-bootable (no isohybrid MBR/GPT partition table). \
                 Windows ISOs must use installer mode; Linux ISOs need an isohybrid layout.",
                path.display()
            );
        }
        return Ok(info);
    }

    if raw_extension(path) || info.has_gpt || (info.has_mbr_sig && info.has_mbr_table) {
        Ok(info)
    } else {
        bail!(
            "{} does not look like a raw disk image or hybrid ISO",
            path.display()
        );
    }
}

/// Decide whether the image should take the raw/DD path.
/// With `force`, the image must be raw-writable; otherwise only obvious raw images are selected.
pub fn select_raw_mode(path: &Path, force: bool) -> Result<Option<RawImageInfo>> {
    if !path.is_file() {
        if force || raw_extension(path) {
            bail!("Image file does not exist: {}", path.display());
        }
        return Ok(None);
    }
    if force || raw_extension(path) {
        return detect_raw_image(path).map(Some);
    }
    match detect_raw_image(path) {
        Ok(info) if info.kind == RawKind::HybridIso => Ok(Some(info)),
        Ok(_) => Ok(None),
        Err(_) => Ok(None),
    }
}

/// Validate raw image and target device, returning a concrete raw write plan.
pub fn build_raw_plan(cfg: &FlashConfig) -> Result<RawPlan> {
    if cfg.windows_to_go.is_some() {
        bail!("Windows To Go cannot be combined with raw image mode.");
    }
    if cfg.legacy_bios {
        bail!("--legacy-bios does not apply to raw image mode.");
    }
    if cfg.drivers_dir.is_some() {
        bail!("--drivers does not apply to raw image mode.");
    }
    if cfg.tweaks.any_enabled() {
        bail!("Windows installer tweaks do not apply to raw image mode.");
    }
    if cfg.scheme.is_some() {
        bail!("--scheme does not apply to raw image mode (partition table comes from the image).");
    }
    if cfg.fs_mode != crate::types::FsMode::Auto {
        bail!("--fs does not apply to raw image mode (filesystem comes from the image).");
    }

    let image = detect_raw_image(&cfg.iso_path)?;
    let device = validate_target_device(&cfg.target_device, cfg.allow_non_removable)?;
    if device.size_bytes < image.size_bytes {
        bail!(
            "Target drive {} ({}) is too small for raw image {} ({}).",
            device.path.display(),
            format_bytes(device.size_bytes),
            image.path.display(),
            format_bytes(image.size_bytes)
        );
    }
    Ok(RawPlan {
        image,
        target_path: device.path,
        target_size_bytes: device.size_bytes,
    })
}

fn sha256_hex(digest: &[u8]) -> String {
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn reread_partition_table(dev_path: &Path) {
    let _ = Command::new(resolve_command("blockdev"))
        .arg("--rereadpt")
        .arg(dev_path)
        .output();
}

/// Write a raw disk image or hybrid ISO byte-for-byte to the target device.
pub fn flash_raw_image(cfg: &FlashConfig, events: Option<Sender<FlashEvent>>) -> Result<RawPlan> {
    emit(&events, FlashEvent::Phase(FlashPhase::Preflight));

    if !cfg.dry_run && !is_root() {
        bail!(
            "Root privileges are required to write raw images to block devices. Re-run with `sudo`."
        );
    }

    let plan = build_raw_plan(cfg)?;
    emit(
        &events,
        FlashEvent::Log(format!(
            "Raw image: {} | Type: {} | Size: {}",
            plan.image.path.display(),
            plan.image.kind,
            format_bytes(plan.image.size_bytes)
        )),
    );
    emit(
        &events,
        FlashEvent::Log(format!(
            "Target: {} ({}) | Mode: raw/DD byte-for-byte (no partition table or filesystem changes)",
            plan.target_path.display(),
            format_bytes(plan.target_size_bytes)
        )),
    );
    if plan.image.has_iso9660 && plan.image.has_eltorito && !plan.image.bootable_mbr {
        emit(
            &events,
            FlashEvent::Log(
                "Note: image has El Torito boot catalog but no bootable MBR partition; some firmware may need BIOS/UEFI CSM settings.".into(),
            ),
        );
    }

    if cfg.dry_run {
        emit(
            &events,
            FlashEvent::Finished {
                summary: format!(
                    "Dry run complete — would write raw {} ({}) onto {} byte-for-byte (DD)",
                    plan.image.kind,
                    plan.image.path.display(),
                    plan.target_path.display(),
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

    emit(&events, FlashEvent::Phase(FlashPhase::WriteRaw));
    let image_size = plan.image.size_bytes;
    let source_hash = {
        let mut src = File::open(&plan.image.path)
            .with_context(|| format!("Failed to open {}", plan.image.path.display()))?;
        let mut dst = OpenOptions::new()
            .write(true)
            .open(&plan.target_path)
            .with_context(|| format!("Failed to open {}", plan.target_path.display()))?;
        let mut buf = vec![0u8; WRITE_BUF_SIZE];
        let mut copied = 0u64;
        let mut since_sync = 0u64;
        let mut hasher = Sha256::new();
        let mut last_emit = Instant::now() - Duration::from_secs(1);
        let label = plan
            .image
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "raw image".to_string());

        loop {
            let n = src
                .read(&mut buf)
                .with_context(|| format!("Failed reading {}", plan.image.path.display()))?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n])
                .with_context(|| format!("Failed writing {}", plan.target_path.display()))?;
            hasher.update(&buf[..n]);
            copied = copied.saturating_add(n as u64);
            since_sync = since_sync.saturating_add(n as u64);
            if since_sync >= FSYNC_INTERVAL_BYTES {
                dst.sync_data()
                    .with_context(|| format!("Failed syncing {}", plan.target_path.display()))?;
                since_sync = 0;
            }
            if last_emit.elapsed() >= Duration::from_millis(80) {
                emit(
                    &events,
                    FlashEvent::CopyProgress {
                        bytes_copied: copied,
                        total_bytes: image_size,
                        current_file: label.clone(),
                    },
                );
                last_emit = Instant::now();
            }
        }
        ensure!(
            copied == image_size,
            "Incomplete raw write: expected {image_size} bytes, wrote {copied}"
        );
        dst.sync_all()
            .with_context(|| format!("Failed syncing {}", plan.target_path.display()))?;
        emit(
            &events,
            FlashEvent::CopyProgress {
                bytes_copied: image_size,
                total_bytes: image_size,
                current_file: "Raw image written".to_string(),
            },
        );
        hasher.finalize()
    };

    emit(&events, FlashEvent::Phase(FlashPhase::SyncBuffers));
    emit(
        &events,
        FlashEvent::Log("Flushing kernel write buffers and block device cache...".to_string()),
    );
    sync_with_live_monitoring(&plan.target_path, &events)?;
    reread_partition_table(&plan.target_path);

    if cfg.verify {
        emit(&events, FlashEvent::Phase(FlashPhase::Verify));
        let mut dev = File::open(&plan.target_path)
            .with_context(|| format!("Failed to reopen {}", plan.target_path.display()))?;
        let mut buf = vec![0u8; WRITE_BUF_SIZE];
        let mut read_back = 0u64;
        let mut hasher = Sha256::new();
        let mut last_log = Instant::now();
        while read_back < image_size {
            let want = ((image_size - read_back) as usize).min(buf.len());
            dev.read_exact(&mut buf[..want])
                .with_context(|| format!("Failed reading back {}", plan.target_path.display()))?;
            hasher.update(&buf[..want]);
            read_back += want as u64;
            if last_log.elapsed() >= Duration::from_millis(300) {
                emit(
                    &events,
                    FlashEvent::Log(format!(
                        "Verified {} / {}",
                        format_bytes(read_back),
                        format_bytes(image_size)
                    )),
                );
                last_log = Instant::now();
            }
        }
        let expected = source_hash;
        let actual = hasher.finalize();
        ensure!(
            expected.as_slice() == actual.as_slice(),
            "Raw image verification failed: SHA-256 mismatch"
        );
        emit(
            &events,
            FlashEvent::Log(format!(
                "SHA-256 verified: {}",
                sha256_hex(expected.as_slice())
            )),
        );
        emit(&events, FlashEvent::Log("Verification passed.".into()));
    }

    let summary = format!(
        "Successfully wrote raw {} ({}) to {} byte-for-byte. SHA-256: {}",
        plan.image.kind,
        plan.image.path.display(),
        plan.target_path.display(),
        sha256_hex(&source_hash),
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

    fn synthetic_hybrid_iso(size: usize) -> Vec<u8> {
        let mut buf = vec![0u8; size];
        // MBR signature + one bootable Linux partition entry.
        buf[510] = 0x55;
        buf[511] = 0xAA;
        buf[446] = 0x80;
        buf[446 + 4] = 0x17;
        // ISO9660 Primary Volume Descriptor at sector 16.
        buf[32768] = 1;
        buf[32769..32774].copy_from_slice(b"CD001");
        buf[32774] = 1;
        // El Torito boot record at sector 17.
        buf[34816] = 0;
        buf[34817..34822].copy_from_slice(b"CD001");
        buf[34823..34823 + 23].copy_from_slice(b"EL TORITO SPECIFICATION");
        buf
    }

    #[test]
    fn detects_hybrid_iso_header() {
        let buf = synthetic_hybrid_iso(64 * 1024);
        let info = analyze_header(&buf, PathBuf::from("linux.iso"), buf.len() as u64);
        assert_eq!(info.kind, RawKind::HybridIso);
        assert!(info.has_iso9660);
        assert!(info.bootable_mbr);
        assert!(info.has_eltorito);
        assert!(is_hybrid_iso_header(&buf));
    }

    #[test]
    fn windows_iso_header_is_not_hybrid() {
        let mut buf = vec![0u8; 64 * 1024];
        buf[32768] = 1;
        buf[32769..32774].copy_from_slice(b"CD001");
        assert!(!is_hybrid_iso_header(&buf));
        let info = analyze_header(&buf, PathBuf::from("windows.iso"), buf.len() as u64);
        assert!(info.has_iso9660);
        assert_ne!(info.kind, RawKind::HybridIso);
    }

    #[test]
    fn detects_gpt_disk_image() {
        let mut buf = vec![0u8; 64 * 1024];
        buf[510] = 0x55;
        buf[511] = 0xAA;
        buf[446 + 4] = 0xEE; // protective MBR
        buf[512..520].copy_from_slice(b"EFI PART");
        let info = analyze_header(&buf, PathBuf::from("disk.img"), buf.len() as u64);
        assert_eq!(info.kind, RawKind::DiskImage);
        assert!(info.has_gpt);
        assert!(info.has_mbr_table);
    }

    #[test]
    fn detect_raw_image_round_trips_files() {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("linux.iso");
        fs::write(&iso, synthetic_hybrid_iso(64 * 1024)).unwrap();
        assert_eq!(detect_raw_image(&iso).unwrap().kind, RawKind::HybridIso);
        assert!(select_raw_mode(&iso, false).unwrap().is_some());

        let img = dir.path().join("disk.img");
        let mut raw = vec![0u8; 64 * 1024];
        raw[510] = 0x55;
        raw[511] = 0xAA;
        raw[446 + 4] = 0x83;
        fs::write(&img, raw).unwrap();
        assert_eq!(detect_raw_image(&img).unwrap().kind, RawKind::DiskImage);

        let plain_iso = dir.path().join("plain.iso");
        let mut buf = vec![0u8; 64 * 1024];
        buf[32768] = 1;
        buf[32769..32774].copy_from_slice(b"CD001");
        fs::write(&plain_iso, buf).unwrap();
        assert!(detect_raw_image(&plain_iso).is_err());
        assert!(select_raw_mode(&plain_iso, false).unwrap().is_none());
        assert!(select_raw_mode(&plain_iso, true).is_err());

        let txt = dir.path().join("notes.txt");
        fs::write(&txt, b"hello").unwrap();
        assert!(detect_raw_image(&txt).is_err());
    }

    #[test]
    fn raw_plan_rejects_windows_only_options() {
        let mut cfg = FlashConfig {
            check_blocks: false,
            verify: false,
            windows_to_go: None,
            iso_path: PathBuf::from("linux.iso"),
            target_device: PathBuf::from("/dev/sdb"),
            scheme: None,
            fs_mode: crate::types::FsMode::Auto,
            label: "WIN_INSTALL".into(),
            tweaks: crate::types::Win11Tweaks::default(),
            drivers_dir: None,
            legacy_bios: false,
            allow_non_removable: false,
            dry_run: true,
            raw: true,
            extract: false,
        };
        assert!(build_raw_plan(&cfg).is_err()); // missing image file
        cfg.iso_path = PathBuf::from("/nonexistent/linux.iso");
        assert!(build_raw_plan(&cfg).is_err());

        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("linux.iso");
        fs::write(&iso, synthetic_hybrid_iso(64 * 1024)).unwrap();
        cfg.iso_path = iso;
        cfg.tweaks.bypass_hw_checks = true;
        assert!(
            build_raw_plan(&cfg)
                .unwrap_err()
                .to_string()
                .contains("tweaks")
        );
        cfg.tweaks = crate::types::Win11Tweaks::default();
        cfg.scheme = Some(crate::types::PartitionScheme::Gpt);
        assert!(
            build_raw_plan(&cfg)
                .unwrap_err()
                .to_string()
                .contains("--scheme")
        );
    }
}
