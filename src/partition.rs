use crate::device::{BlockDevice, partition_path};
use crate::doctor::{command_exists, resolve_command};
use crate::types::{PartitionScheme, ResolvedFsMode};
use anyhow::{Context, Result, bail};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Embedded Rufus UEFI:NTFS 1 MiB FAT partition image (supports x64, ARM64, IA32, ARM, RISC-V 64).
pub const UEFI_NTFS_IMG: &[u8] = include_bytes!("../assets/uefi-ntfs.img");

#[derive(Debug, Clone)]
pub struct PartitionLayout {
    pub data_partition: PathBuf,
    pub esp: Option<PathBuf>,
    pub uefi_ntfs_partition: Option<PathBuf>,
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

/// Wipe existing partition table signatures and create fresh GPT or MBR layout on `device`.
pub fn wipe_and_partition(
    device: &BlockDevice,
    scheme: PartitionScheme,
    fs_mode: ResolvedFsMode,
) -> Result<PartitionLayout> {
    let dev_path = &device.path;

    // Never guess the geometry or erase signatures before validating the layout.
    let sector_size = query_blockdev_u64(dev_path, "--getss")?;
    let total_bytes = query_blockdev_u64(dev_path, "--getsize64")?;
    if !(512..=4096).contains(&sector_size) || !sector_size.is_power_of_two() {
        bail!("Unsupported logical sector size: {sector_size}");
    }
    if total_bytes != device.size_bytes || total_bytes % sector_size != 0 {
        bail!(
            "Unexpected device size for {}. Refresh the drive list.",
            dev_path.display()
        );
    }
    let total_sectors = total_bytes / sector_size;

    let mib_sectors = (1024 * 1024) / sector_size; // 2048 for 512B sectors, 256 for 4Kn
    let uefi_img_bytes = UEFI_NTFS_IMG.len() as u64;
    let uefi_sectors = uefi_img_bytes.div_ceil(sector_size).max(mib_sectors);

    let needs_uefi_ntfs = matches!(fs_mode, ResolvedFsMode::NtfsUefiNtfs);

    let portable = fs_mode == ResolvedFsMode::WindowsToGo;
    let script = match (scheme, needs_uefi_ntfs) {
        (PartitionScheme::Gpt, _) if portable => {
            let esp_sectors = 512 * mib_sectors;
            format!(
                "label: gpt\n\
                 start={mib_sectors}, size={esp_sectors}, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, name=\"EFI\"\n\
                 type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, name=\"Windows\"\n"
            )
        }
        (PartitionScheme::Mbr, _) if portable => bail!("Windows To Go requires GPT"),
        (PartitionScheme::Gpt, false) => {
            // Single FAT32 partition with Microsoft Basic Data GUID (universally bootable on UEFI x64 & ARM64
            // AND assigned a drive letter by Windows Setup!)
            format!(
                "label: gpt\nstart={mib_sectors}, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, name=\"Windows Install\"\n"
            )
        }
        (PartitionScheme::Gpt, true) => {
            // Reserve 1 MiB start alignment + UEFI:NTFS size + 1 MiB tail buffer for backup GPT header
            let reserved = mib_sectors + uefi_sectors + mib_sectors;
            if total_sectors <= reserved + mib_sectors {
                bail!("Target drive is too small for dual-partition GPT layout.");
            }
            let data_sectors = total_sectors - reserved;
            // Partition 1: Microsoft Basic Data (NTFS), Partition 2: EFI System Partition (1 MiB UEFI:NTFS)
            format!(
                "label: gpt\n\
                 start={mib_sectors}, size={data_sectors}, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, name=\"Windows Install\"\n\
                 size={uefi_sectors}, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, name=\"UEFI_NTFS\"\n"
            )
        }
        (PartitionScheme::Mbr, false) => {
            // Single active FAT32 LBA (0x0C) partition
            format!("label: dos\nstart={mib_sectors}, type=c, bootable\n")
        }
        (PartitionScheme::Mbr, true) => {
            let reserved = mib_sectors + uefi_sectors + mib_sectors;
            if total_sectors <= reserved + mib_sectors {
                bail!("Target drive is too small for dual-partition MBR layout.");
            }
            let data_sectors = total_sectors - reserved;
            // Partition 1: NTFS (0x07, bootable), Partition 2: EFI FAT (0xEF, 1 MiB UEFI:NTFS)
            format!(
                "label: dos\n\
                 start={mib_sectors}, size={data_sectors}, type=7, bootable\n\
                 size={uefi_sectors}, type=ef\n"
            )
        }
    };

    apply_partition_script(dev_path, &script)?;

    let p1 = partition_path(dev_path, 1);
    let p2 = if needs_uefi_ntfs || portable {
        Some(partition_path(dev_path, 2))
    } else {
        None
    };

    wait_for_device_node(&p1, Duration::from_secs(10))?;
    if let Some(ref p2_path) = p2 {
        wait_for_device_node(p2_path, Duration::from_secs(10))?;
    }

    Ok(PartitionLayout {
        data_partition: if portable {
            partition_path(dev_path, 2)
        } else {
            p1.clone()
        },
        esp: portable.then_some(p1),
        uefi_ntfs_partition: p2.filter(|_| needs_uefi_ntfs),
    })
}

/// Wipe signatures, apply an sfdisk script and ask the kernel to reread partitions.
pub fn apply_partition_script(dev_path: &Path, script: &str) -> Result<()> {
    let wipe_out = Command::new(resolve_command("wipefs"))
        .args(["-a", "-f"])
        .arg(dev_path)
        .output()
        .with_context(|| format!("Failed to run wipefs on {}", dev_path.display()))?;
    if !wipe_out.status.success() {
        bail!(
            "wipefs failed on {}: {}",
            dev_path.display(),
            String::from_utf8_lossy(&wipe_out.stderr)
        );
    }

    let mut child = Command::new(resolve_command("sfdisk"))
        .args(["--wipe", "always", "--wipe-partitions", "always"])
        .arg(dev_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to spawn sfdisk")?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(script.as_bytes())
            .context("Failed to write sfdisk script")?;
    }
    let sfdisk_out = child
        .wait_with_output()
        .context("Failed waiting for sfdisk")?;
    if !sfdisk_out.status.success() {
        bail!(
            "sfdisk failed on {}:\nstdout: {}\nstderr: {}",
            dev_path.display(),
            String::from_utf8_lossy(&sfdisk_out.stdout),
            String::from_utf8_lossy(&sfdisk_out.stderr)
        );
    }

    let _ = Command::new(resolve_command("blockdev"))
        .arg("--rereadpt")
        .arg(dev_path)
        .output();
    if command_exists("partprobe") {
        let _ = Command::new(resolve_command("partprobe"))
            .arg(dev_path)
            .output();
    }
    if command_exists("udevadm") {
        let _ = Command::new(resolve_command("udevadm"))
            .args(["settle", "--timeout=15"])
            .output();
    }
    Ok(())
}

pub(crate) fn wait_for_device_node(path: &Path, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(150));
    }
    bail!(
        "Timed out waiting for partition device node {} to appear",
        path.display()
    )
}

/// Format the main Windows installation data partition as FAT32 or NTFS (quick format).
pub fn format_data_partition(part_path: &Path, fs_mode: ResolvedFsMode, label: &str) -> Result<()> {
    match fs_mode {
        ResolvedFsMode::Fat32 | ResolvedFsMode::Fat32WimSplit => {
            let out = Command::new(resolve_command("mkfs.vfat"))
                .args(["-F", "32", "-n", label])
                .arg(part_path)
                .output()
                .with_context(|| format!("Failed to run mkfs.vfat on {}", part_path.display()))?;
            if !out.status.success() {
                bail!(
                    "mkfs.vfat failed on {}: {}",
                    part_path.display(),
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
        ResolvedFsMode::NtfsUefiNtfs | ResolvedFsMode::WindowsToGo => {
            let out = Command::new(resolve_command("mkfs.ntfs"))
                .args(["-f", "-L", label])
                .arg(part_path)
                .output()
                .with_context(|| format!("Failed to run mkfs.ntfs on {}", part_path.display()))?;
            if !out.status.success() {
                bail!(
                    "mkfs.ntfs failed on {}: {}",
                    part_path.display(),
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
    }
    Ok(())
}

/// Format a partition as ext4 (Linux extract mode).
pub fn format_ext4_partition(part_path: &Path, label: &str) -> Result<()> {
    let out = Command::new(resolve_command("mkfs.ext4"))
        .args(["-F", "-q", "-L", label])
        .arg(part_path)
        .output()
        .with_context(|| format!("Failed to run mkfs.ext4 on {}", part_path.display()))?;
    if !out.status.success() {
        bail!(
            "mkfs.ext4 failed on {}: {}",
            part_path.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

/// Write raw boot code (e.g. syslinux mbr.bin / gptmbr.bin) into the first 440 bytes of the disk.
pub fn write_mbr_boot_code(dev_path: &Path, code: &[u8]) -> Result<()> {
    let take = code.len().min(440);
    let mut f = OpenOptions::new()
        .write(true)
        .open(dev_path)
        .with_context(|| format!("Failed to open {} for boot code", dev_path.display()))?;
    f.write_all(&code[..take])
        .with_context(|| format!("Failed to write boot code to {}", dev_path.display()))?;
    f.sync_all()?;
    Ok(())
}

/// Write the embedded Rufus `uefi-ntfs.img` directly onto the 1 MiB UEFI:NTFS partition.
pub fn write_uefi_ntfs_partition(part2_path: &Path) -> Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .open(part2_path)
        .with_context(|| {
            format!(
                "Failed to open {} for writing UEFI:NTFS",
                part2_path.display()
            )
        })?;
    f.write_all(UEFI_NTFS_IMG).with_context(|| {
        format!(
            "Failed to write UEFI:NTFS image to {}",
            part2_path.display()
        )
    })?;
    f.sync_all()
        .context("Failed to sync UEFI:NTFS partition to disk")?;
    Ok(())
}

enum MountFs {
    Vfat,
    Ntfs,
    Ext4,
}

/// RAII mount guard for the target USB data partition; always cleanly unmounts on drop.
pub struct MountGuard {
    dir: TempDir,
    mounted: bool,
}

impl MountGuard {
    pub fn mount(part_path: &Path, fs_mode: ResolvedFsMode) -> Result<Self> {
        Self::open(part_path, fs_mode, false)
    }

    pub fn read_only(part_path: &Path, fs_mode: ResolvedFsMode) -> Result<Self> {
        Self::open(part_path, fs_mode, true)
    }

    pub fn mount_ext4(part_path: &Path) -> Result<Self> {
        Self::open_fstype(part_path, MountFs::Ext4, false)
    }

    pub fn read_only_ext4(part_path: &Path) -> Result<Self> {
        Self::open_fstype(part_path, MountFs::Ext4, true)
    }

    fn open(part_path: &Path, fs_mode: ResolvedFsMode, read_only: bool) -> Result<Self> {
        let kind = match fs_mode {
            ResolvedFsMode::Fat32 | ResolvedFsMode::Fat32WimSplit => MountFs::Vfat,
            ResolvedFsMode::NtfsUefiNtfs | ResolvedFsMode::WindowsToGo => MountFs::Ntfs,
        };
        Self::open_fstype(part_path, kind, read_only)
    }

    fn open_fstype(part_path: &Path, fs_kind: MountFs, read_only: bool) -> Result<Self> {
        let dir = TempDir::new().context("Failed to create mountpoint directory")?;
        let access = if read_only { "-r" } else { "-w" };

        match fs_kind {
            MountFs::Vfat => {
                let out = Command::new(resolve_command("mount"))
                    .arg(access)
                    .args(["-t", "vfat", "-o", "utf8,shortname=mixed"])
                    .arg(part_path)
                    .arg(dir.path())
                    .output()
                    .context("Failed to run mount for vfat")?;
                if !out.status.success() {
                    // Retry without extra mount options
                    let retry = Command::new(resolve_command("mount"))
                        .arg(access)
                        .args(["-t", "vfat"])
                        .arg(part_path)
                        .arg(dir.path())
                        .output()
                        .context("Failed to run vfat mount fallback")?;
                    if !retry.status.success() {
                        bail!(
                            "Failed to mount FAT32 partition {}: {}",
                            part_path.display(),
                            String::from_utf8_lossy(&retry.stderr)
                        );
                    }
                }
            }
            MountFs::Ntfs => {
                // Prefer fast in-kernel ntfs3 driver, fallback to FUSE ntfs-3g, then auto
                let attempts: &[(&str, &[&str])] = &[
                    ("ntfs3", &["-t", "ntfs3", "-o", "iocharset=utf8"]),
                    ("ntfs-3g", &["-t", "ntfs-3g", "-o", "big_writes"]),
                    ("ntfs-3g-plain", &["-t", "ntfs-3g"]),
                    ("auto", &[]),
                ];
                let mut mounted = false;
                let mut last_err = String::new();
                for (_name, args) in attempts {
                    let mut cmd = Command::new(resolve_command("mount"));
                    cmd.arg(access).args(*args).arg(part_path).arg(dir.path());
                    if let Ok(out) = cmd.output() {
                        if out.status.success() {
                            mounted = true;
                            break;
                        }
                        last_err = String::from_utf8_lossy(&out.stderr).into_owned();
                    }
                }
                if !mounted {
                    bail!(
                        "Failed to mount NTFS partition {}: {}",
                        part_path.display(),
                        last_err.trim()
                    );
                }
            }
            MountFs::Ext4 => {
                let out = Command::new(resolve_command("mount"))
                    .arg(access)
                    .args(["-t", "ext4"])
                    .arg(part_path)
                    .arg(dir.path())
                    .output()
                    .context("Failed to run ext4 mount")?;
                if !out.status.success() {
                    bail!(
                        "Failed to mount ext4 partition {}: {}",
                        part_path.display(),
                        String::from_utf8_lossy(&out.stderr)
                    );
                }
            }
        }

        Ok(Self { dir, mounted: true })
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn unmount(mut self) -> Result<()> {
        if self.mounted {
            let out = Command::new(resolve_command("umount"))
                .arg(self.dir.path())
                .output()
                .context("Failed to invoke umount")?;
            if !out.status.success() {
                bail!(
                    "Failed to unmount target partition {}: {}",
                    self.dir.path().display(),
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            self.mounted = false;
        }
        Ok(())
    }
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        if self.mounted {
            let _ = Command::new(resolve_command("umount"))
                .arg(self.dir.path())
                .status();
            self.mounted = false;
        }
    }
}

/// Flush block device buffers via `blockdev --flushbufs`.
pub fn flush_blockdev(dev_path: &Path) -> Result<()> {
    let out = Command::new(resolve_command("blockdev"))
        .arg("--flushbufs")
        .arg(dev_path)
        .output()
        .with_context(|| format!("Failed to flush {}", dev_path.display()))?;
    if !out.status.success() {
        bail!(
            "Failed to flush {}: {}",
            dev_path.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

/// Read kernel dirty + writeback page cache size in bytes from `/proc/meminfo`.
pub fn read_dirty_writeback_bytes() -> u64 {
    let Ok(content) = fs::read_to_string("/proc/meminfo") else {
        return 0;
    };
    let mut total_kib = 0u64;
    for line in content.lines() {
        if (line.starts_with("Dirty:") || line.starts_with("Writeback:"))
            && let Some(num) = line.split_whitespace().nth(1)
            && let Ok(kb) = num.parse::<u64>()
        {
            total_kib = total_kib.saturating_add(kb);
        }
    }
    total_kib * 1024
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_embedded_uefi_ntfs_img_valid() {
        // Exact 1 MiB FAT boot image with 0x55AA signature
        assert_eq!(UEFI_NTFS_IMG.len(), 1024 * 1024);
        assert_eq!(UEFI_NTFS_IMG[510], 0x55);
        assert_eq!(UEFI_NTFS_IMG[511], 0xAA);
    }
}
