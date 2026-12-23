use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;

/// Maximum file size supported by FAT32 (4 GiB - 1 byte).
pub const FAT32_MAX_FILE_SIZE: u64 = 4_294_967_295;

/// Default WIM split chunk size in MiB (3800 MiB safely below 4096 MiB FAT32 limit).
pub const WIM_SPLIT_CHUNK_MIB: u64 = 3800;

/// Minimum USB size overhead in bytes (partition alignment + UEFI:NTFS + filesystem metadata).
pub const MIN_DISK_OVERHEAD_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TargetArch {
    X64,
    Arm64,
    X86,
    MultiArch(Vec<TargetArch>),
    Unknown,
}

impl TargetArch {
    pub fn unattend_arches(&self) -> Vec<&'static str> {
        match self {
            TargetArch::X64 => vec!["amd64"],
            TargetArch::Arm64 => vec!["arm64"],
            TargetArch::X86 => vec!["x86"],
            TargetArch::MultiArch(list) => {
                let mut out = Vec::new();
                for a in list {
                    for s in a.unattend_arches() {
                        if !out.contains(&s) {
                            out.push(s);
                        }
                    }
                }
                if out.is_empty() {
                    vec!["amd64", "arm64"]
                } else {
                    out
                }
            }
            TargetArch::Unknown => vec!["amd64", "arm64"],
        }
    }

    pub fn includes_arm64(&self) -> bool {
        match self {
            TargetArch::Arm64 => true,
            TargetArch::MultiArch(v) => v.iter().any(|a| a.includes_arm64()),
            _ => false,
        }
    }

    pub fn includes_x64(&self) -> bool {
        match self {
            TargetArch::X64 => true,
            TargetArch::MultiArch(v) => v.iter().any(|a| a.includes_x64()),
            _ => false,
        }
    }
}

impl fmt::Display for TargetArch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TargetArch::X64 => write!(f, "x64 (amd64)"),
            TargetArch::Arm64 => write!(f, "ARM64 (aarch64)"),
            TargetArch::X86 => write!(f, "x86 (i386)"),
            TargetArch::MultiArch(list) => {
                let parts: Vec<String> = list.iter().map(|a| a.to_string()).collect();
                write!(f, "Multi-Arch [{}]", parts.join(" + "))
            }
            TargetArch::Unknown => write!(f, "Unknown"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
pub enum PartitionScheme {
    /// GPT partition table (Recommended for UEFI x64 and required for ARM64)
    Gpt,
    /// MBR partition table (UEFI + Legacy BIOS CSM on x64/x86)
    Mbr,
}

impl fmt::Display for PartitionScheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PartitionScheme::Gpt => write!(f, "GPT (UEFI)"),
            PartitionScheme::Mbr => write!(f, "MBR (BIOS/UEFI)"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
pub enum FsMode {
    /// Automatically pick FAT32 (+ WIM split if needed for Secure Boot) or NTFS + UEFI:NTFS
    /// (Windows), or FAT32/ext4 for Linux extract mode
    Auto,
    /// Pure FAT32 (splits install.wim > 4 GiB into .swm; 100% Secure Boot compatible on x64 & ARM64)
    Fat32,
    /// Rufus-style NTFS + 1 MiB UEFI:NTFS boot partition (no WIM split; supports x64 & ARM64 UEFI)
    Ntfs,
    /// ext4 root + ESP (Linux extract mode only; preserves symlinks and permissions)
    Ext4,
}

impl fmt::Display for FsMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FsMode::Auto => write!(f, "Auto"),
            FsMode::Fat32 => write!(f, "FAT32 (+ WIM Split)"),
            FsMode::Ntfs => write!(f, "NTFS + UEFI:NTFS"),
            FsMode::Ext4 => write!(f, "ext4 (Linux extract)"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResolvedFsMode {
    Fat32,
    Fat32WimSplit,
    NtfsUefiNtfs,
    WindowsToGo,
}

impl fmt::Display for ResolvedFsMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResolvedFsMode::WindowsToGo => write!(f, "Windows To Go (NTFS + EFI)"),
            ResolvedFsMode::Fat32 => write!(f, "FAT32 (Secure Boot native)"),
            ResolvedFsMode::Fat32WimSplit => {
                write!(f, "FAT32 + WIM Split (.swm, Secure Boot native)")
            }
            ResolvedFsMode::NtfsUefiNtfs => {
                write!(f, "NTFS + UEFI:NTFS (x64 & ARM64 UEFI, no WIM split)")
            }
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Win11Tweaks {
    /// Bypass TPM 2.0, Secure Boot, 4 GiB RAM, CPU, and Storage checks (LabConfig)
    pub bypass_hw_checks: bool,
    /// Bypass Microsoft Account / internet requirement in OOBE (BypassNRO)
    pub bypass_nro: bool,
    /// Disable automatic BitLocker device encryption
    pub disable_bitlocker: bool,
    /// Skip privacy / telemetry questions in OOBE
    pub disable_telemetry: bool,
    /// Create a local administrator account automatically
    pub local_user: Option<String>,
}

impl Win11Tweaks {
    pub fn any_enabled(&self) -> bool {
        self.bypass_hw_checks
            || self.bypass_nro
            || self.disable_bitlocker
            || self.disable_telemetry
            || self
                .local_user
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IsoEntry {
    pub path: String,
    pub size: u64,
    pub is_dir: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IsoInfo {
    pub path: PathBuf,
    pub iso_size_bytes: u64,
    pub volume_label: Option<String>,
    pub total_content_bytes: u64,
    pub file_count: usize,
    pub arch: TargetArch,
    pub has_bootx64: bool,
    pub has_bootaa64: bool,
    pub has_bootia32: bool,
    pub has_bootmgr: bool,
    pub has_setup_exe: bool,
    pub has_isolinux_cfg: bool,
    pub has_syslinux_cfg: bool,
    pub has_boot_grub_cfg: bool,
    pub install_wim_path: Option<String>,
    pub install_wim_size: Option<u64>,
    pub install_esd_path: Option<String>,
    pub install_esd_size: Option<u64>,
    pub boot_wim_path: Option<String>,
    pub oversized_files: Vec<(String, u64)>,
    pub recommended_scheme: PartitionScheme,
    pub recommended_fs: ResolvedFsMode,
    pub warnings: Vec<String>,
}

impl IsoInfo {
    pub fn is_likely_windows_iso(&self) -> bool {
        self.has_setup_exe
            || self.boot_wim_path.is_some()
            || self.install_wim_path.is_some()
            || self.install_esd_path.is_some()
            || self.has_bootmgr
    }

    pub fn has_uefi_bootloader(&self) -> bool {
        self.has_bootx64 || self.has_bootaa64 || self.has_bootia32
    }
}

#[derive(Debug, Clone)]
pub struct FlashConfig {
    pub check_blocks: bool,
    pub verify: bool,
    pub windows_to_go: Option<u32>,
    pub iso_path: PathBuf,
    pub target_device: PathBuf,
    pub scheme: Option<PartitionScheme>,
    pub fs_mode: FsMode,
    pub label: String,
    pub tweaks: Win11Tweaks,
    pub drivers_dir: Option<PathBuf>,
    pub legacy_bios: bool,
    pub allow_non_removable: bool,
    pub dry_run: bool,
    /// Force raw/DD mode (hybrid Linux ISO or raw disk image). Auto-detected when false.
    pub raw: bool,
    /// Force Linux extract mode (copy ISO files to FAT32/ext4 and install a bootloader).
    pub extract: bool,
}

impl FlashConfig {
    /// Sanitize volume label for FAT32 (<= 11 ASCII chars, uppercase) or NTFS (<= 32 chars).
    pub fn sanitized_label(&self, is_ntfs: bool) -> String {
        let max_len = if is_ntfs { 32 } else { 11 };
        let cleaned: String = self
            .label
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(max_len)
            .collect();
        let cleaned = if cleaned.is_empty() {
            "WIN_INSTALL".to_string()
        } else {
            cleaned
        };
        if is_ntfs {
            cleaned
        } else {
            cleaned.to_ascii_uppercase()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashPhase {
    Scan,
    Apply,
    Verify,
    Preflight,
    Unmount,
    Partition,
    Format,
    WriteUefiNtfs,
    MountIso,
    CopyFiles,
    SplitWim,
    PostProcess,
    InstallBootloader,
    WriteRaw,
    SyncBuffers,
    Done,
}

impl fmt::Display for FlashPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FlashPhase::Scan => write!(f, "Read-only media scan"),
            FlashPhase::Apply => write!(f, "Applying Windows To Go"),
            FlashPhase::Verify => write!(f, "Verifying written files"),
            FlashPhase::Preflight => write!(f, "Preflight & ISO inspection"),
            FlashPhase::Unmount => write!(f, "Unmounting target partitions"),
            FlashPhase::Partition => write!(f, "Wiping & creating partition table"),
            FlashPhase::Format => write!(f, "Formatting filesystems"),
            FlashPhase::WriteUefiNtfs => write!(f, "Writing UEFI:NTFS boot partition"),
            FlashPhase::MountIso => write!(f, "Opening source image"),
            FlashPhase::CopyFiles => write!(f, "Copying files to target drive"),
            FlashPhase::SplitWim => write!(f, "Splitting install.wim for FAT32"),
            FlashPhase::PostProcess => write!(f, "Applying Windows tweaks & boot files"),
            FlashPhase::InstallBootloader => write!(f, "Installing bootloader & boot files"),
            FlashPhase::WriteRaw => write!(f, "Writing raw image byte-for-byte"),
            FlashPhase::SyncBuffers => write!(f, "Flushing write caches to USB"),
            FlashPhase::Done => write!(f, "Completed"),
        }
    }
}

#[derive(Debug, Clone)]
pub enum FlashEvent {
    Phase(FlashPhase),
    Log(String),
    CopyProgress {
        bytes_copied: u64,
        total_bytes: u64,
        current_file: String,
    },
    SyncProgress {
        dirty_bytes: u64,
    },
    Finished {
        summary: String,
    },
    Error(String),
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut val = bytes as f64;
    let mut idx = 0;
    while val >= 1024.0 && idx < UNITS.len() - 1 {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else {
        format!("{val:.2} {}", UNITS[idx])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_label_sanitization() {
        let cfg = FlashConfig {
            check_blocks: false,
            verify: false,
            windows_to_go: None,
            iso_path: PathBuf::from("win.iso"),
            target_device: PathBuf::from("/dev/sdb"),
            scheme: None,
            fs_mode: FsMode::Auto,
            label: "Windows 11 ARM64!".into(),
            tweaks: Win11Tweaks::default(),
            drivers_dir: None,
            legacy_bios: false,
            allow_non_removable: false,
            dry_run: false,
            raw: false,
            extract: false,
        };
        assert_eq!(cfg.sanitized_label(false), "WINDOWS11AR");
        assert_eq!(cfg.sanitized_label(true), "Windows11ARM64");
    }

    #[test]
    fn test_format_bytes() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024 * 1024), "1.00 MiB");
        assert_eq!(format_bytes(5 * 1024 * 1024 * 1024), "5.00 GiB");
    }
}
