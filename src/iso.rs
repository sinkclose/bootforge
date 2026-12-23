use crate::doctor::{command_exists, resolve_command};
use crate::types::{
    FAT32_MAX_FILE_SIZE, FsMode, IsoEntry, IsoInfo, PartitionScheme, ResolvedFsMode, TargetArch,
    format_bytes,
};
use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

pub(crate) const NO_SPLIT: &str = "install.wim exceeds 4 GiB and `wimsplit` is not installed; falling back to NTFS + UEFI:NTFS (install `wimtools` for Secure Boot FAT32 splitting).";
pub(crate) const NO_EFI: &str = "No EFI bootloader found under efi/boot/ (older Windows 7/8 ISO? Will attempt to extract bootmgfw.efi from install.wim).";
pub(crate) const ARM_GPT: &str = "ARM64 Windows ISO detected: GPT partition scheme is strongly recommended (ARM64 devices require UEFI).";

/// Parse a Windows PE executable header (EFI binary or setup.exe) to identify target CPU architecture.
pub fn detect_pe_arch(bytes: &[u8]) -> Option<TargetArch> {
    if bytes.len() < 0x40 || &bytes[0..2] != b"MZ" {
        return None;
    }
    let pe_offset =
        u32::from_le_bytes([bytes[0x3C], bytes[0x3D], bytes[0x3E], bytes[0x3F]]) as usize;
    if pe_offset + 6 > bytes.len() {
        return None;
    }
    if &bytes[pe_offset..pe_offset + 4] != b"PE\0\0" {
        return None;
    }
    let machine = u16::from_le_bytes([bytes[pe_offset + 4], bytes[pe_offset + 5]]);
    match machine {
        0x8664 => Some(TargetArch::X64),
        0xAA64 => Some(TargetArch::Arm64),
        0x014C => Some(TargetArch::X86),
        _ => None,
    }
}

pub fn detect_pe_arch_from_file(path: &Path) -> Option<TargetArch> {
    let mut file = fs::File::open(path).ok()?;
    let mut buf = vec![0u8; 4096];
    let n = file.read(&mut buf).ok()?;
    detect_pe_arch(&buf[..n])
}

fn seven_zip() -> Option<Command> {
    ["7z", "7zz"]
        .into_iter()
        .find(|name| command_exists(name))
        .map(|name| Command::new(resolve_command(name)))
}

/// Extract a single small file's bytes from an ISO using `7z` to inspect its PE header without mounting.
fn read_iso_file_header_via_7z(iso_path: &Path, inner_path: &str) -> Option<Vec<u8>> {
    let output = seven_zip()?
        .args(["e", "-so", "-bd"])
        .arg(iso_path)
        .arg(inner_path)
        .output()
        .ok()?;
    if output.status.success() && !output.stdout.is_empty() {
        Some(output.stdout)
    } else {
        None
    }
}

/// List all files inside a Windows ISO/UDF image without requiring root privileges.
fn list_iso_entries(iso_path: &Path) -> Result<Vec<IsoEntry>> {
    if let Some(command) = seven_zip() {
        return list_iso_entries_7z(command, iso_path);
    }
    if command_exists("bsdtar") {
        return list_iso_entries_bsdtar(iso_path);
    }
    bail!(
        "Neither `7z` (package: 7zip) nor `bsdtar` (package: libarchive-tools) is installed to inspect ISO files."
    )
}

fn list_iso_entries_7z(mut command: Command, iso_path: &Path) -> Result<Vec<IsoEntry>> {
    let output = command
        .args(["l", "-slt", "-ba"])
        .arg(iso_path)
        .output()
        .with_context(|| format!("Failed to run 7z on {}", iso_path.display()))?;

    if !output.status.success() {
        bail!(
            "7z failed to inspect {}: {}",
            iso_path.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut entries = Vec::new();
    let mut cur_path: Option<String> = None;
    let mut cur_size: u64 = 0;
    let mut cur_is_dir = false;

    let flush = |entries: &mut Vec<IsoEntry>,
                 cur_path: &mut Option<String>,
                 cur_size: &mut u64,
                 cur_is_dir: &mut bool| {
        if let Some(p) = cur_path.take() {
            let normalized = p.replace('\\', "/").trim_start_matches('/').to_string();
            if !normalized.is_empty() {
                entries.push(IsoEntry {
                    path: normalized,
                    size: *cur_size,
                    is_dir: *cur_is_dir,
                });
            }
        }
        *cur_size = 0;
        *cur_is_dir = false;
    };

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            flush(&mut entries, &mut cur_path, &mut cur_size, &mut cur_is_dir);
            continue;
        }
        if let Some(val) = trimmed.strip_prefix("Path = ") {
            cur_path = Some(val.to_string());
        } else if let Some(val) = trimmed.strip_prefix("Size = ") {
            if let Ok(sz) = val.trim().parse::<u64>() {
                cur_size = sz;
            }
        } else if let Some(val) = trimmed.strip_prefix("Folder = ") {
            cur_is_dir = val.trim() == "+";
        } else if let Some(val) = trimmed.strip_prefix("Attributes = ")
            && val.starts_with('D')
        {
            cur_is_dir = true;
        }
    }
    flush(&mut entries, &mut cur_path, &mut cur_size, &mut cur_is_dir);

    Ok(entries)
}

fn list_iso_entries_bsdtar(iso_path: &Path) -> Result<Vec<IsoEntry>> {
    let output = Command::new(resolve_command("bsdtar"))
        .args(["-tvf"])
        .arg(iso_path)
        .output()
        .with_context(|| format!("Failed to run bsdtar on {}", iso_path.display()))?;

    if !output.status.success() {
        bail!(
            "bsdtar failed to inspect {}: {}",
            iso_path.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut entries = Vec::new();
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 9 {
            continue;
        }
        let is_dir = parts[0].starts_with('d');
        let size = parts[4].parse::<u64>().unwrap_or(0);
        let path = parts[8..]
            .join(" ")
            .trim_start_matches("./")
            .trim_start_matches('/')
            .to_string();
        if !path.is_empty() && path != "." {
            entries.push(IsoEntry { path, size, is_dir });
        }
    }
    Ok(entries)
}

fn read_iso_volume_label(iso_path: &Path) -> Option<String> {
    let mut file = fs::File::open(iso_path).ok()?;
    file.seek(SeekFrom::Start(32768)).ok()?;
    let mut pvd = [0u8; 72];
    file.read_exact(&mut pvd).ok()?;
    if &pvd[1..6] != b"CD001" {
        return None;
    }
    let raw = &pvd[40..72];
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let label: String = raw[..end].iter().map(|&b| b as char).collect();
    let label = label.trim().to_string();
    (!label.is_empty()).then_some(label)
}

/// Inspect a Windows ISO image and determine its architecture (x64, ARM64, x86, Multi-Arch),
/// WIM/ESD layout, >4 GiB files, and recommended partition/filesystem settings.
pub fn inspect_iso(iso_path: &Path) -> Result<IsoInfo> {
    if !iso_path.is_file() {
        bail!("ISO file does not exist: {}", iso_path.display());
    }
    let meta = fs::metadata(iso_path)
        .with_context(|| format!("Failed to stat ISO {}", iso_path.display()))?;
    let iso_size_bytes = meta.len();
    let volume_label = read_iso_volume_label(iso_path);

    let entries = list_iso_entries(iso_path)?;
    if entries.is_empty() {
        bail!(
            "ISO {} appears empty or unreadable (corrupt image?).",
            iso_path.display()
        );
    }

    let mut total_content_bytes: u64 = 0;
    let mut file_count: usize = 0;
    let mut has_bootx64 = false;
    let mut has_bootaa64 = false;
    let mut has_bootia32 = false;
    let mut has_bootmgr = false;
    let mut has_setup_exe = false;
    let mut has_isolinux_cfg = false;
    let mut has_syslinux_cfg = false;
    let mut has_boot_grub_cfg = false;
    let mut setup_exe_rel: Option<String> = None;
    let mut bootx64_rel: Option<String> = None;
    let mut bootaa64_rel: Option<String> = None;
    let mut install_wim_path: Option<String> = None;
    let mut install_wim_size: Option<u64> = None;
    let mut install_esd_path: Option<String> = None;
    let mut install_esd_size: Option<u64> = None;
    let mut boot_wim_path: Option<String> = None;
    let mut oversized_files: Vec<(String, u64)> = Vec::new();

    for e in &entries {
        if e.is_dir {
            continue;
        }
        file_count += 1;
        total_content_bytes = total_content_bytes.saturating_add(e.size);
        let lower = e.path.to_ascii_lowercase();

        if lower == "efi/boot/bootx64.efi" {
            has_bootx64 = true;
            bootx64_rel = Some(e.path.clone());
        } else if lower == "efi/boot/bootaa64.efi" {
            has_bootaa64 = true;
            bootaa64_rel = Some(e.path.clone());
        } else if lower == "efi/boot/bootia32.efi" {
            has_bootia32 = true;
        } else if lower == "bootmgr" || lower == "bootmgr.efi" {
            has_bootmgr = true;
        } else if lower == "setup.exe" {
            has_setup_exe = true;
            setup_exe_rel = Some(e.path.clone());
        } else if lower == "isolinux/isolinux.cfg" || lower.ends_with("/isolinux/isolinux.cfg") {
            has_isolinux_cfg = true;
        } else if lower == "syslinux/syslinux.cfg" || lower.ends_with("/syslinux/syslinux.cfg") {
            has_syslinux_cfg = true;
        } else if lower == "boot/grub/grub.cfg"
            || lower.ends_with("/boot/grub/grub.cfg")
            || lower.ends_with("/grub2/grub.cfg")
        {
            has_boot_grub_cfg = true;
        } else if lower == "sources/install.wim" || lower.ends_with("/sources/install.wim") {
            install_wim_path = Some(e.path.clone());
            install_wim_size = Some(e.size);
        } else if lower == "sources/install.esd" || lower.ends_with("/sources/install.esd") {
            install_esd_path = Some(e.path.clone());
            install_esd_size = Some(e.size);
        } else if lower == "sources/boot.wim" || lower.ends_with("/sources/boot.wim") {
            boot_wim_path = Some(e.path.clone());
        }

        if e.size > FAT32_MAX_FILE_SIZE {
            oversized_files.push((e.path.clone(), e.size));
        }
    }

    // Determine target architecture from EFI bootloaders AND verify via PE headers when possible
    let mut detected_arches: Vec<TargetArch> = Vec::new();
    if has_bootx64 {
        let pe = bootx64_rel
            .as_deref()
            .and_then(|p| read_iso_file_header_via_7z(iso_path, p))
            .and_then(|b| detect_pe_arch(&b))
            .unwrap_or(TargetArch::X64);
        if !detected_arches.contains(&pe) {
            detected_arches.push(pe);
        }
    }
    if has_bootaa64 {
        let pe = bootaa64_rel
            .as_deref()
            .and_then(|p| read_iso_file_header_via_7z(iso_path, p))
            .and_then(|b| detect_pe_arch(&b))
            .unwrap_or(TargetArch::Arm64);
        if !detected_arches.contains(&pe) {
            detected_arches.push(pe);
        }
    }
    if has_bootia32 && !detected_arches.contains(&TargetArch::X86) {
        detected_arches.push(TargetArch::X86);
    }
    if detected_arches.is_empty()
        && let Some(ref setup) = setup_exe_rel
        && let Some(pe) =
            read_iso_file_header_via_7z(iso_path, setup).and_then(|b| detect_pe_arch(&b))
    {
        detected_arches.push(pe);
    }

    let arch = match detected_arches.len() {
        0 => TargetArch::Unknown,
        1 => detected_arches.remove(0),
        _ => TargetArch::MultiArch(detected_arches),
    };

    let has_wimsplit = command_exists("wimsplit");
    let recommended_scheme = PartitionScheme::Gpt;

    let mut warnings = Vec::new();
    let only_install_wim_oversized = !oversized_files.is_empty()
        && oversized_files.iter().all(|(p, _)| {
            install_wim_path
                .as_deref()
                .map(|w| w.eq_ignore_ascii_case(p))
                .unwrap_or(false)
        });

    let recommended_fs = if oversized_files.is_empty() {
        ResolvedFsMode::Fat32
    } else if only_install_wim_oversized && has_wimsplit {
        ResolvedFsMode::Fat32WimSplit
    } else {
        if only_install_wim_oversized && !has_wimsplit {
            warnings.push(NO_SPLIT.into());
        }
        ResolvedFsMode::NtfsUefiNtfs
    };

    if !has_bootx64 && !has_bootaa64 && !has_bootia32 {
        warnings.push(NO_EFI.into());
    }
    if arch.includes_arm64() {
        warnings.push(ARM_GPT.into());
    }

    Ok(IsoInfo {
        path: iso_path.to_path_buf(),
        iso_size_bytes,
        volume_label,
        total_content_bytes,
        file_count,
        arch,
        has_bootx64,
        has_bootaa64,
        has_bootia32,
        has_bootmgr,
        has_setup_exe,
        has_isolinux_cfg,
        has_syslinux_cfg,
        has_boot_grub_cfg,
        install_wim_path,
        install_wim_size,
        install_esd_path,
        install_esd_size,
        boot_wim_path,
        oversized_files,
        recommended_scheme,
        recommended_fs,
        warnings,
    })
}

/// Resolve the effective filesystem mode given user preference and ISO inspection results.
pub fn resolve_fs_mode(info: &IsoInfo, requested: FsMode) -> Result<ResolvedFsMode> {
    let has_wimsplit = command_exists("wimsplit");
    let only_install_wim_oversized = !info.oversized_files.is_empty()
        && info.oversized_files.iter().all(|(p, _)| {
            info.install_wim_path
                .as_deref()
                .map(|w| w.eq_ignore_ascii_case(p))
                .unwrap_or(false)
        });

    match requested {
        FsMode::Ext4 => bail!("ext4 is only supported for Linux extract mode, not Windows ISOs."),
        FsMode::Ntfs => Ok(ResolvedFsMode::NtfsUefiNtfs),
        FsMode::Fat32 => {
            if info.oversized_files.is_empty() {
                Ok(ResolvedFsMode::Fat32)
            } else if only_install_wim_oversized {
                if has_wimsplit {
                    Ok(ResolvedFsMode::Fat32WimSplit)
                } else {
                    bail!(
                        "install.wim is {} (>4 GiB FAT32 limit), and `wimsplit` is missing. \
                         Install `wimtools` or use `--fs ntfs` (UEFI:NTFS).",
                        format_bytes(info.install_wim_size.unwrap_or(0))
                    );
                }
            } else {
                let list: Vec<String> = info
                    .oversized_files
                    .iter()
                    .map(|(p, s)| format!("{p} ({})", format_bytes(*s)))
                    .collect();
                bail!(
                    "FAT32 cannot store non-WIM files > 4 GiB: {}. Use `--fs ntfs` (NTFS + UEFI:NTFS) instead.",
                    list.join(", ")
                );
            }
        }
        FsMode::Auto => {
            if info.oversized_files.is_empty() {
                Ok(ResolvedFsMode::Fat32)
            } else if only_install_wim_oversized && has_wimsplit {
                Ok(ResolvedFsMode::Fat32WimSplit)
            } else {
                Ok(ResolvedFsMode::NtfsUefiNtfs)
            }
        }
    }
}

/// RAII access to the contents of an ISO image: uses fast zero-copy kernel `mount -o loop,ro`
/// when possible, and automatically falls back to `7z x` / `bsdtar` extraction into a temp dir.
pub struct IsoSource {
    dir: TempDir,
    mounted: bool,
}

impl IsoSource {
    pub fn open(iso_path: &Path) -> Result<Self> {
        let dir = TempDir::new().context("Failed to create temporary directory for ISO")?;

        // Try fast zero-copy kernel loop mount first (supports UDF 1.02 + ISO9660 directly)
        let mount_res = Command::new(resolve_command("mount"))
            .args(["-o", "loop,ro"])
            .arg(iso_path)
            .arg(dir.path())
            .output();

        if let Ok(out) = mount_res
            && out.status.success()
        {
            // Verify mounted directory actually contains files (some UDF-only ISOs need -t udf)
            if fs::read_dir(dir.path())
                .map(|mut d| d.next().is_some())
                .unwrap_or(false)
            {
                return Ok(Self { dir, mounted: true });
            }
            let _ = Command::new(resolve_command("umount"))
                .arg(dir.path())
                .status();
        }

        // Retry explicitly as UDF (many modern Windows 10/11 ISOs are UDF 1.02 bridge)
        let udf_res = Command::new(resolve_command("mount"))
            .args(["-t", "udf", "-o", "loop,ro"])
            .arg(iso_path)
            .arg(dir.path())
            .output();
        if let Ok(out) = udf_res
            && out.status.success()
        {
            return Ok(Self { dir, mounted: true });
        }

        // Fallback: extract via 7z or bsdtar (works in containers without loop devices / udf.ko)
        if let Some(mut command) = seven_zip() {
            let status = command
                .args(["x", "-y", "-bd"])
                .arg(format!("-o{}", dir.path().display()))
                .arg(iso_path)
                .output()
                .context("Failed to run 7z extraction fallback")?;
            if status.status.success() {
                return Ok(Self {
                    dir,
                    mounted: false,
                });
            }
        }

        if command_exists("bsdtar") {
            let status = Command::new(resolve_command("bsdtar"))
                .args(["-xf"])
                .arg(iso_path)
                .arg("-C")
                .arg(dir.path())
                .output()
                .context("Failed to run bsdtar extraction fallback")?;
            if status.status.success() {
                return Ok(Self {
                    dir,
                    mounted: false,
                });
            }
        }

        bail!(
            "Could not mount or extract ISO {}. Ensure kernel loop/udf support or `7z`/`bsdtar` is available.",
            iso_path.display()
        )
    }

    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    pub fn is_loop_mounted(&self) -> bool {
        self.mounted
    }
}

impl Drop for IsoSource {
    fn drop(&mut self) {
        if self.mounted {
            let _ = Command::new(resolve_command("umount"))
                .arg(self.dir.path())
                .status();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_fake_pe(machine: u16) -> Vec<u8> {
        let mut buf = vec![0u8; 128];
        buf[0] = b'M';
        buf[1] = b'Z';
        // e_lfanew = 0x40
        buf[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        buf[0x40..0x44].copy_from_slice(b"PE\0\0");
        buf[0x44..0x46].copy_from_slice(&machine.to_le_bytes());
        buf
    }

    #[test]
    fn test_pe_arch_detection() {
        assert_eq!(detect_pe_arch(&make_fake_pe(0x8664)), Some(TargetArch::X64));
        assert_eq!(
            detect_pe_arch(&make_fake_pe(0xAA64)),
            Some(TargetArch::Arm64)
        );
        assert_eq!(detect_pe_arch(&make_fake_pe(0x014C)), Some(TargetArch::X86));
        assert_eq!(detect_pe_arch(b"not a pe file"), None);
    }
}
