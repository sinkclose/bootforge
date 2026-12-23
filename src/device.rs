use crate::types::format_bytes;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const CRITICAL_MOUNTPOINTS: &[&str] = &[
    "/",
    "/boot",
    "/boot/efi",
    "/home",
    "/usr",
    "/var",
    "/etc",
    "/opt",
    "/nix",
    "/snap",
];

#[derive(Debug, Clone)]
pub struct PartitionInfo {
    pub name: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub fstype: Option<String>,
    pub label: Option<String>,
    pub mountpoints: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct BlockDevice {
    pub name: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub dev_type: String,
    pub transport: Option<String>,
    pub removable: bool,
    pub hotplug: bool,
    pub read_only: bool,
    pub model: String,
    pub vendor: String,
    pub serial: Option<String>,
    pub mountpoints: Vec<String>,
    pub partitions: Vec<PartitionInfo>,
    pub is_system_disk: bool,
    pub system_reasons: Vec<String>,
}

impl BlockDevice {
    pub fn is_usb_or_removable(&self) -> bool {
        self.removable
            || self.hotplug
            || matches!(
                self.transport
                    .as_deref()
                    .map(|s| s.to_ascii_lowercase())
                    .as_deref(),
                Some("usb") | Some("mmc")
            )
    }

    pub fn display_label(&self) -> String {
        let vendor = self.vendor.trim();
        let model = self.model.trim();
        let desc = match (vendor.is_empty(), model.is_empty()) {
            (false, false) => format!("{vendor} {model}"),
            (true, false) => model.to_string(),
            (false, true) => vendor.to_string(),
            (true, true) => "Unknown Drive".to_string(),
        };
        let tran = self
            .transport
            .as_deref()
            .unwrap_or(if self.dev_type == "loop" {
                "loop"
            } else {
                "disk"
            });
        format!(
            "{}  [{}]  {}  ({})",
            self.path.display(),
            format_bytes(self.size_bytes),
            desc,
            tran.to_uppercase()
        )
    }

    pub fn all_mountpoints(&self) -> Vec<String> {
        let mut mounts = self.mountpoints.clone();
        for p in &self.partitions {
            mounts.extend(p.mountpoints.iter().cloned());
        }
        mounts.retain(|m| !m.is_empty());
        mounts
    }
}

#[derive(Debug, Deserialize)]
struct LsblkOutput {
    blockdevices: Vec<LsblkDevice>,
}

#[derive(Debug, Deserialize)]
struct LsblkDevice {
    name: String,
    path: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(rename = "type")]
    dev_type: Option<String>,
    tran: Option<String>,
    #[serde(default)]
    rm: Option<bool>,
    #[serde(default)]
    hotplug: Option<bool>,
    #[serde(default)]
    ro: Option<bool>,
    model: Option<String>,
    vendor: Option<String>,
    serial: Option<String>,
    #[serde(default)]
    mountpoints: Option<Vec<Option<String>>>,
    mountpoint: Option<String>,
    fstype: Option<String>,
    label: Option<String>,
    #[serde(default)]
    children: Option<Vec<LsblkDevice>>,
}

/// Compute Linux partition device path for a given whole-disk device path and 1-based partition index.
/// E.g., `/dev/sdb` + 1 -> `/dev/sdb1`, `/dev/nvme0n1` + 1 -> `/dev/nvme0n1p1`, `/dev/loop0` + 2 -> `/dev/loop0p2`.
pub fn partition_path(disk_path: &Path, part_num: u8) -> PathBuf {
    let s = disk_path.to_string_lossy();
    let needs_p = s
        .chars()
        .last()
        .map(|c| c.is_ascii_digit())
        .unwrap_or(false);
    if needs_p {
        PathBuf::from(format!("{s}p{part_num}"))
    } else {
        PathBuf::from(format!("{s}{part_num}"))
    }
}

fn collect_swap_devices() -> HashSet<String> {
    let mut swaps = HashSet::new();
    if let Ok(content) = fs::read_to_string("/proc/swaps") {
        for line in content.lines().skip(1) {
            if let Some(dev) = line.split_whitespace().next() {
                swaps.insert(dev.to_string());
                if let Ok(canon) = fs::canonicalize(dev) {
                    swaps.insert(canon.to_string_lossy().into_owned());
                }
            }
        }
    }
    swaps
}

fn collect_proc_mounts() -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Ok(content) = fs::read_to_string("/proc/mounts") {
        for line in content.lines() {
            let mut parts = line.split_whitespace();
            if let (Some(src), Some(target)) = (parts.next(), parts.next()) {
                // Unescape \040 (space) in /proc/mounts
                let target = target.replace("\\040", " ");
                out.push((src.to_string(), target));
            }
        }
    }
    out
}

fn extract_mountpoints(dev: &LsblkDevice) -> Vec<String> {
    let mut mps = Vec::new();
    if let Some(list) = &dev.mountpoints {
        for item in list.iter().flatten() {
            if !item.is_empty() {
                mps.push(item.clone());
            }
        }
    } else if let Some(mp) = &dev.mountpoint
        && !mp.is_empty()
    {
        mps.push(mp.clone());
    }
    mps
}

fn flatten_children(children: &[LsblkDevice], out: &mut Vec<PartitionInfo>) {
    for child in children {
        let path = child
            .path
            .clone()
            .unwrap_or_else(|| format!("/dev/{}", child.name));
        out.push(PartitionInfo {
            name: child.name.clone(),
            path: PathBuf::from(path),
            size_bytes: child.size.unwrap_or(0),
            fstype: child.fstype.clone(),
            label: child.label.clone(),
            mountpoints: extract_mountpoints(child),
        });
        if let Some(grand) = &child.children {
            flatten_children(grand, out);
        }
    }
}

fn is_critical_mount(mp: &str) -> bool {
    if mp == "[SWAP]" {
        return true;
    }
    CRITICAL_MOUNTPOINTS
        .iter()
        .any(|crit| mp == *crit || (*crit != "/" && mp.starts_with(&format!("{crit}/"))))
}

fn run_lsblk() -> Result<LsblkOutput> {
    let output = Command::new("lsblk")
        .args([
            "-J",
            "-b",
            "-o",
            "NAME,PATH,SIZE,TYPE,TRAN,RM,HOTPLUG,RO,MODEL,VENDOR,SERIAL,MOUNTPOINTS,FSTYPE,LABEL",
        ])
        .output()
        .context("Failed to execute lsblk (is util-linux installed?)")?;

    if !output.status.success() {
        // Fallback for older lsblk versions without MOUNTPOINTS column
        let fallback = Command::new("lsblk")
            .args([
                "-J",
                "-b",
                "-o",
                "NAME,PATH,SIZE,TYPE,TRAN,RM,HOTPLUG,RO,MODEL,VENDOR,SERIAL,MOUNTPOINT,FSTYPE,LABEL",
            ])
            .output()
            .context("Failed to execute lsblk fallback")?;
        if !fallback.status.success() {
            bail!(
                "lsblk failed: {}",
                String::from_utf8_lossy(&fallback.stderr)
            );
        }
        return serde_json::from_slice(&fallback.stdout)
            .context("Failed to parse lsblk JSON output");
    }

    serde_json::from_slice(&output.stdout).context("Failed to parse lsblk JSON output")
}

/// Discover block devices on Linux.
/// When `include_all` is false, returns only removable/USB disks (excluding system disks and loop/ram/zram).
/// When `include_all` is true, returns all whole disks (and writable loop devices) with `is_system_disk` marked.
pub fn list_block_devices(include_all: bool) -> Result<Vec<BlockDevice>> {
    let parsed = run_lsblk()?;
    let swaps = collect_swap_devices();
    let proc_mounts = collect_proc_mounts();

    let mut devices = Vec::new();
    for raw in parsed.blockdevices {
        let dev_type = raw.dev_type.clone().unwrap_or_default();
        let include_type = match dev_type.as_str() {
            "disk" => true,
            "loop" => include_all && !raw.ro.unwrap_or(false) && raw.size.unwrap_or(0) > 0,
            _ => false,
        };
        if !include_type {
            continue;
        }

        let path_str = raw
            .path
            .clone()
            .unwrap_or_else(|| format!("/dev/{}", raw.name));
        let path = PathBuf::from(&path_str);

        let mut partitions = Vec::new();
        if let Some(children) = &raw.children {
            flatten_children(children, &mut partitions);
        }

        let mut mountpoints = extract_mountpoints(&raw);
        // Cross-check /proc/mounts for any mount missed by lsblk
        for (src, target) in &proc_mounts {
            if src == &path_str && !mountpoints.contains(target) {
                mountpoints.push(target.clone());
            }
            for p in &mut partitions {
                if src == p.path.to_string_lossy().as_ref() && !p.mountpoints.contains(target) {
                    p.mountpoints.push(target.clone());
                }
            }
        }

        let mut system_reasons = Vec::new();
        for mp in &mountpoints {
            if is_critical_mount(mp) {
                system_reasons.push(format!("mounted on {mp}"));
            }
        }
        if swaps.contains(&path_str) {
            system_reasons.push("active swap device".to_string());
        }
        for p in &partitions {
            let p_str = p.path.to_string_lossy().to_string();
            if swaps.contains(&p_str) {
                system_reasons.push(format!("{} is active swap", p.name));
            }
            for mp in &p.mountpoints {
                if is_critical_mount(mp) {
                    system_reasons.push(format!("{} mounted on {mp}", p.name));
                }
            }
        }

        let dev = BlockDevice {
            name: raw.name,
            path,
            size_bytes: raw.size.unwrap_or(0),
            dev_type,
            transport: raw.tran,
            removable: raw.rm.unwrap_or(false),
            hotplug: raw.hotplug.unwrap_or(false),
            read_only: raw.ro.unwrap_or(false),
            model: raw.model.unwrap_or_default().trim().to_string(),
            vendor: raw.vendor.unwrap_or_default().trim().to_string(),
            serial: raw.serial.map(|s| s.trim().to_string()),
            mountpoints,
            partitions,
            is_system_disk: !system_reasons.is_empty(),
            system_reasons,
        };

        if !include_all && (!dev.is_usb_or_removable() || dev.is_system_disk) {
            continue;
        }
        devices.push(dev);
    }

    Ok(devices)
}

/// Validate that a target block device path is safe to wipe and flash.
pub fn validate_target_device(target: &Path, allow_non_removable: bool) -> Result<BlockDevice> {
    if !target.exists() {
        bail!("Target device does not exist: {}", target.display());
    }
    let canonical = fs::canonicalize(target)
        .with_context(|| format!("Failed to resolve target path {}", target.display()))?;

    let all = list_block_devices(true)?;
    let found = all.into_iter().find(|d| {
        d.path == canonical
            || fs::canonicalize(&d.path)
                .map(|c| c == canonical)
                .unwrap_or(false)
    });

    let dev = match found {
        Some(d) => d,
        None => {
            bail!(
                "Target {} is not a whole-disk block device (did you pass a partition like /dev/sdb1 instead of /dev/sdb?)",
                canonical.display()
            );
        }
    };

    if dev.is_system_disk {
        bail!(
            "REFUSING to write to system disk {} ({})!",
            dev.path.display(),
            dev.system_reasons.join(", ")
        );
    }

    if dev.read_only {
        bail!(
            "Target device {} is read-only (check hardware write-protect switch).",
            dev.path.display()
        );
    }

    if dev.size_bytes == 0 {
        bail!(
            "Target device {} reports 0 bytes (is media inserted?).",
            dev.path.display()
        );
    }

    if !dev.is_usb_or_removable() && !allow_non_removable {
        bail!(
            "Target device {} does not look like a USB/removable drive (transport: {:?}, rm: {}). \
             Pass --allow-non-removable if this is an external USB enclosure or loop device.",
            dev.path.display(),
            dev.transport,
            dev.removable
        );
    }

    Ok(dev)
}

/// Unmount all mounted partitions belonging to `device`.
pub fn unmount_all_partitions(device: &BlockDevice) -> Result<Vec<String>> {
    let mut unmounted = Vec::new();
    let proc_mounts = collect_proc_mounts();
    let dev_prefix = device.path.to_string_lossy().to_string();

    let mut targets_to_umount: Vec<String> = Vec::new();
    for (src, target) in &proc_mounts {
        let matches_dev = src == &dev_prefix
            || src.starts_with(&dev_prefix)
            || device
                .partitions
                .iter()
                .any(|p| p.path.to_string_lossy().as_ref() == src);
        if matches_dev && !targets_to_umount.contains(target) {
            targets_to_umount.push(target.clone());
        }
    }

    // Unmount deepest mountpoints first
    targets_to_umount.sort_by_key(|t| std::cmp::Reverse(t.len()));

    for mp in targets_to_umount {
        let status = Command::new("umount")
            .arg(&mp)
            .status()
            .with_context(|| format!("Failed to invoke umount on {mp}"))?;
        if !status.success() {
            bail!(
                "Failed to unmount {mp} (close any file manager or terminal using the USB drive)"
            );
        }
        unmounted.push(mp);
    }

    Ok(unmounted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_partition_path_naming() {
        assert_eq!(
            partition_path(Path::new("/dev/sdb"), 1),
            PathBuf::from("/dev/sdb1")
        );
        assert_eq!(
            partition_path(Path::new("/dev/sdb"), 2),
            PathBuf::from("/dev/sdb2")
        );
        assert_eq!(
            partition_path(Path::new("/dev/nvme0n1"), 1),
            PathBuf::from("/dev/nvme0n1p1")
        );
        assert_eq!(
            partition_path(Path::new("/dev/mmcblk0"), 2),
            PathBuf::from("/dev/mmcblk0p2")
        );
        assert_eq!(
            partition_path(Path::new("/dev/loop12"), 1),
            PathBuf::from("/dev/loop12p1")
        );
    }

    #[test]
    fn test_critical_mountpoints() {
        assert!(is_critical_mount("/"));
        assert!(is_critical_mount("/boot"));
        assert!(is_critical_mount("/boot/efi"));
        assert!(is_critical_mount("/home"));
        assert!(is_critical_mount("[SWAP]"));
        assert!(!is_critical_mount("/media/ubuntu/WIN11"));
        assert!(!is_critical_mount("/mnt/usb"));
    }
}
