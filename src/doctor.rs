use std::fs;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone)]
pub struct ToolCheck {
    pub name: &'static str,
    pub required: bool,
    pub found: bool,
    pub purpose: &'static str,
    pub package_hint: &'static str,
}

#[derive(Debug, Clone)]
pub struct DoctorReport {
    pub host_arch: &'static str,
    pub is_root: bool,
    pub tools: Vec<ToolCheck>,
    pub kernel_filesystems: Vec<String>,
    pub has_uefi_ntfs_embedded: bool,
}

impl DoctorReport {
    pub fn has_tool(&self, name: &str) -> bool {
        self.tools.iter().any(|t| t.name == name && t.found)
    }

    pub fn all_required_ok(&self) -> bool {
        let base_ok = self.tools.iter().filter(|t| t.required).all(|t| t.found);
        let iso_tool_ok = self.has_tool("7z") || self.has_tool("7zz") || self.has_tool("bsdtar");
        base_ok && iso_tool_ok
    }
}

pub fn command_exists(bin: &str) -> bool {
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(bin);
            if candidate.is_file() {
                return true;
            }
        }
    }
    // Also check /usr/sbin and /sbin (often omitted from non-root PATH)
    for extra in ["/usr/sbin", "/sbin", "/usr/bin", "/bin"] {
        if Path::new(extra).join(bin).is_file() {
            return true;
        }
    }
    false
}

pub fn resolve_command(bin: &str) -> String {
    for dir in ["/usr/sbin", "/sbin", "/usr/bin", "/bin"] {
        let candidate = Path::new(dir).join(bin);
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    bin.to_string()
}

pub fn is_root() -> bool {
    // SAFETY: geteuid is a thread-safe POSIX syscall with no preconditions.
    unsafe { libc::geteuid() == 0 }
}

pub fn run_doctor() -> DoctorReport {
    let specs: &[(&str, bool, &str, &str)] = &[
        ("lsblk", true, "USB/disk discovery", "util-linux"),
        ("aria2c", false, "Download Microsoft ISO", "aria2"),
        (
            "wimlib-imagex",
            false,
            "Apply Windows To Go images",
            "wimtools",
        ),
        ("bcd-sys", false, "Windows To Go boot files", "BCD-SYS"),
        ("sfdisk", true, "GPT/MBR partitioning", "fdisk / util-linux"),
        (
            "wipefs",
            true,
            "Wiping stale partition signatures",
            "util-linux",
        ),
        (
            "mkfs.vfat",
            true,
            "Formatting FAT32 partitions",
            "dosfstools",
        ),
        ("mkfs.ntfs", true, "Formatting NTFS partitions", "ntfs-3g"),
        (
            "mount",
            true,
            "Mounting ISO & USB filesystems",
            "mount / util-linux",
        ),
        (
            "umount",
            true,
            "Unmounting partitions cleanly",
            "mount / util-linux",
        ),
        (
            "wimsplit",
            false,
            "Splitting >4 GiB install.wim for Secure Boot FAT32",
            "wimtools",
        ),
        (
            "wimextract",
            false,
            "Extracting missing bootmgfw.efi on older ISOs",
            "wimtools",
        ),
        (
            "7z",
            false,
            "Non-root UDF/ISO inspection & extraction fallback",
            "7zip / p7zip-full",
        ),
        ("7zz", false, "Standalone UDF/ISO support", "7zip"),
        (
            "bsdtar",
            false,
            "ISO fallback (limited UDF support)",
            "libarchive-tools",
        ),
        (
            "udevadm",
            false,
            "Waiting for kernel partition nodes",
            "udev",
        ),
        (
            "blockdev",
            false,
            "Flushing raw block device buffers",
            "util-linux",
        ),
        (
            "mkfs.ext4",
            false,
            "Formatting the ext4 root in Linux extract mode",
            "e2fsprogs",
        ),
        (
            "syslinux",
            false,
            "BIOS bootloader for Linux extract on FAT32",
            "syslinux",
        ),
        (
            "extlinux",
            false,
            "BIOS bootloader for Linux extract on ext4",
            "extlinux",
        ),
        (
            "grub-install",
            false,
            "Optional Legacy BIOS x86/x64 boot support",
            "grub-pc-bin / grub-efi-amd64-bin",
        ),
        (
            "ms-sys",
            false,
            "Optional native Windows MBR/PBR boot code",
            "ms-sys",
        ),
    ];

    let tools = specs
        .iter()
        .map(|(name, required, purpose, package_hint)| ToolCheck {
            name,
            required: *required,
            found: command_exists(name),
            purpose,
            package_hint,
        })
        .collect();

    let mut kernel_filesystems = Vec::new();
    if let Ok(content) = fs::read_to_string("/proc/filesystems") {
        for wanted in ["vfat", "ntfs3", "ext4", "udf", "iso9660", "fuse"] {
            if content
                .lines()
                .any(|l| l.split_whitespace().last() == Some(wanted))
            {
                kernel_filesystems.push(wanted.to_string());
            }
        }
    }

    // Check if ntfs-3g binary is available as well
    if (command_exists("mount.ntfs-3g") || command_exists("ntfs-3g"))
        && !kernel_filesystems.contains(&"ntfs-3g".to_string())
    {
        kernel_filesystems.push("ntfs-3g".to_string());
    }

    DoctorReport {
        host_arch: std::env::consts::ARCH,
        is_root: is_root(),
        tools,
        kernel_filesystems,
        has_uefi_ntfs_embedded: true,
    }
}

pub fn has_grub_i386_pc() -> bool {
    Path::new("/usr/lib/grub/i386-pc").is_dir()
        && Command::new(resolve_command("grub-install"))
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
}
