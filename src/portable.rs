use crate::doctor::{command_exists, resolve_command};
use crate::partition::{MountGuard, PartitionLayout, format_data_partition};
use crate::types::{FlashConfig, FsMode, IsoInfo, PartitionScheme, ResolvedFsMode, TargetArch};
use anyhow::{Context, Result, ensure};
use std::path::Path;
use std::process::Command;

pub fn validate(cfg: &FlashConfig, iso: &IsoInfo, index: u32, capacity: u64) -> Result<()> {
    ensure!(index > 0, "WIM image indices start at 1");
    ensure!(
        iso.arch == TargetArch::X64 && iso.has_bootx64,
        "Windows To Go requires an x64 UEFI ISO"
    );
    ensure!(
        iso.install_wim_path.is_some() || iso.install_esd_path.is_some(),
        "Missing install.wim or install.esd"
    );
    ensure!(
        cfg.scheme != Some(PartitionScheme::Mbr)
            && cfg.fs_mode != FsMode::Fat32
            && !cfg.legacy_bios,
        "Windows To Go requires GPT + NTFS + UEFI"
    );
    ensure!(
        !cfg.tweaks.any_enabled() && cfg.drivers_dir.is_none(),
        "Setup tweaks and driver injection require installer mode"
    );
    ensure!(
        capacity >= 32_000_000_000,
        "Windows To Go needs a 32 GB or larger drive"
    );
    for tool in [
        "wimlib-imagex",
        "bcd-sys",
        "hivexsh",
        "hivexregedit",
        "setfattr",
        "fatattr",
        "peres",
        "xxd",
        "mkfs.ntfs",
        "mkfs.vfat",
    ] {
        ensure!(command_exists(tool), "Windows To Go requires {tool}");
    }
    Ok(())
}

fn run(command: &mut Command) -> Result<String> {
    let tool = command.get_program().to_string_lossy().into_owned();
    let output = command
        .env("LC_ALL", "C.UTF-8")
        .output()
        .with_context(|| format!("Running {tool}"))?;
    ensure!(
        output.status.success(),
        "{tool} failed: {} {}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn inspect(wim: &Path, index: u32, capacity: u64) -> Result<String> {
    let info = run(Command::new(resolve_command("wimlib-imagex"))
        .arg("info")
        .arg(wim)
        .arg(index.to_string()))?;
    let field = |name: &str| {
        info.lines()
            .find_map(|s| s.strip_prefix(name))
            .map(str::trim)
    };
    let bytes: u64 = field("Total Bytes:")
        .context("Unknown expanded image size")?
        .parse()?;
    ensure!(
        bytes > 0 && bytes.saturating_add(4 << 30) <= capacity,
        "Not enough space for expanded Windows image and 4 GiB reserve"
    );
    let arch = field("Architecture:").unwrap_or_default();
    ensure!(
        matches!(arch, "x86_64" | "amd64" | "x64"),
        "Image #{index} is not x64: {arch}"
    );
    Ok(format!("#{index} {}", field("Name:").unwrap_or("Windows")))
}

pub fn apply(wim: &Path, index: u32, layout: &PartitionLayout) -> Result<(MountGuard, MountGuard)> {
    let esp = layout.esp.as_deref().context("Missing EFI partition")?;
    format_data_partition(esp, ResolvedFsMode::Fat32, "ESP")?;
    // Direct NTFS application preserves ACLs, hard links and reparse points.
    run(Command::new(resolve_command("wimlib-imagex"))
        .arg("apply")
        .arg(wim)
        .arg(index.to_string())
        .arg(&layout.data_partition)
        .args(["--check", "--quiet"]))?;
    let windows = MountGuard::mount(&layout.data_partition, ResolvedFsMode::WindowsToGo)?;
    let efi = MountGuard::mount(esp, ResolvedFsMode::Fat32)?;
    // Always specify the USB ESP: never let BCD-SYS choose a host system partition.
    run(Command::new(resolve_command("bcd-sys"))
        .arg(windows.path())
        .args(["-f", "uefi", "-s"])
        .arg(efi.path()))?;
    for rel in ["EFI/BOOT/BOOTX64.EFI", "EFI/Microsoft/Boot/BCD"] {
        ensure!(efi.path().join(rel).metadata()?.len() > 0, "Missing {rel}");
    }
    Ok((windows, efi))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn validates_real_wim_index_arch_and_capacity() {
        if !command_exists("wimlib-imagex") {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("source");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("payload"), b"test").unwrap();
        let wim = temp.path().join("image.wim");
        run(Command::new("wimlib-imagex")
            .arg("capture")
            .arg(&src)
            .arg(&wim)
            .arg("Test"))
        .unwrap();
        assert!(inspect(&wim, 1, 64 << 30).is_err());
        run(Command::new("wimlib-imagex")
            .arg("info")
            .arg(&wim)
            .args(["1", "--image-property=WINDOWS/ARCH=9"]))
        .unwrap();
        assert_eq!(inspect(&wim, 1, 64 << 30).unwrap(), "#1 Test");
        assert!(inspect(&wim, 2, 64 << 30).is_err());
        assert!(inspect(&wim, 1, 100).is_err());
    }
}
