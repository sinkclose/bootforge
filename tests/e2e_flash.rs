use dildows_deployer::device::{partition_path, validate_target_device};
use dildows_deployer::doctor::is_root;
use dildows_deployer::flasher::flash_windows_usb;
use dildows_deployer::iso::inspect_iso;
use dildows_deployer::partition::{MountGuard, UEFI_NTFS_IMG};
use dildows_deployer::types::{
    FlashConfig, FsMode, PartitionScheme, ResolvedFsMode, TargetArch, Win11Tweaks,
};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

fn make_pe_stub(machine: u16) -> Vec<u8> {
    let mut buf = vec![0u8; 512];
    buf[0] = b'M';
    buf[1] = b'Z';
    buf[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    buf[0x80..0x84].copy_from_slice(b"PE\0\0");
    buf[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
    buf
}

fn build_synthetic_windows_iso(
    dir: &Path,
    name: &str,
    include_x64: bool,
    include_arm64: bool,
) -> PathBuf {
    let staging = dir.join(format!("staging_{name}"));
    fs::create_dir_all(staging.join("efi/boot")).unwrap();
    fs::create_dir_all(staging.join("sources")).unwrap();

    if include_x64 {
        fs::write(staging.join("efi/boot/bootx64.efi"), make_pe_stub(0x8664)).unwrap();
    }
    if include_arm64 {
        fs::write(staging.join("efi/boot/bootaa64.efi"), make_pe_stub(0xAA64)).unwrap();
    }
    let setup_machine = if include_arm64 && !include_x64 {
        0xAA64
    } else {
        0x8664
    };
    fs::write(staging.join("setup.exe"), make_pe_stub(setup_machine)).unwrap();
    fs::write(staging.join("bootmgr"), b"BOOTMGR_STUB").unwrap();
    fs::write(staging.join("sources/boot.wim"), vec![0x57u8; 64 * 1024]).unwrap();
    fs::write(staging.join("sources/install.wim"), vec![0x49u8; 256 * 1024]).unwrap();

    let iso_path = dir.join(format!("{name}.iso"));
    let status = Command::new("xorriso")
        .args(["-as", "mkisofs", "-U", "-r", "-J", "-V", "WIN_TEST", "-o"])
        .arg(&iso_path)
        .arg(&staging)
        .status()
        .expect("xorriso must be installed to run integration tests");
    assert!(status.success(), "xorriso failed to build test ISO");
    iso_path
}

struct LoopGuard {
    dev: PathBuf,
}

impl LoopGuard {
    fn attach_new_image(img_path: &Path, size_mib: u64) -> Self {
        let f = File::create(img_path).unwrap();
        f.set_len(size_mib * 1024 * 1024).unwrap();
        drop(f);

        let out = Command::new("losetup")
            .args(["--find", "--show", "--partscan"])
            .arg(img_path)
            .output()
            .expect("losetup failed");
        assert!(
            out.status.success(),
            "losetup failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let dev = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        Self { dev }
    }
}

impl Drop for LoopGuard {
    fn drop(&mut self) {
        let _ = Command::new("losetup").args(["-d"]).arg(&self.dev).status();
    }
}

#[test]
fn test_inspect_x64_arm64_and_multiarch_isos() {
    let tmp = TempDir::new().unwrap();

    let x64_iso = build_synthetic_windows_iso(tmp.path(), "win11_x64", true, false);
    let x64_info = inspect_iso(&x64_iso).unwrap();
    assert_eq!(x64_info.arch, TargetArch::X64);
    assert!(x64_info.has_bootx64);
    assert!(!x64_info.has_bootaa64);
    assert!(x64_info.is_likely_windows_iso());
    assert_eq!(x64_info.recommended_scheme, PartitionScheme::Gpt);
    assert_eq!(x64_info.recommended_fs, ResolvedFsMode::Fat32);

    let arm64_iso = build_synthetic_windows_iso(tmp.path(), "win11_arm64", false, true);
    let arm64_info = inspect_iso(&arm64_iso).unwrap();
    assert_eq!(arm64_info.arch, TargetArch::Arm64);
    assert!(arm64_info.has_bootaa64);
    assert!(!arm64_info.has_bootx64);
    assert!(arm64_info.is_likely_windows_iso());

    let multi_iso = build_synthetic_windows_iso(tmp.path(), "win11_multi", true, true);
    let multi_info = inspect_iso(&multi_iso).unwrap();
    assert!(multi_info.arch.includes_x64());
    assert!(multi_info.arch.includes_arm64());
}

#[test]
fn test_refuses_system_root_disk() {
    // /dev/sda holds "/" on this host; validate_target_device MUST refuse it even with allow_non_removable=true.
    if Path::new("/dev/sda").exists() {
        let res = validate_target_device(Path::new("/dev/sda"), true);
        assert!(res.is_err(), "System disk /dev/sda must always be rejected!");
        let err_msg = res.unwrap_err().to_string();
        assert!(
            err_msg.contains("REFUSING") || err_msg.contains("system disk"),
            "Unexpected error message: {err_msg}"
        );
    }
}

#[test]
fn test_e2e_flash_arm64_gpt_fat32_and_x64_gpt_ntfs_uefi_ntfs() {
    if !is_root() {
        eprintln!("Skipping root loopback E2E flash test (run with `sudo -E cargo test`)");
        return;
    }

    let tmp = TempDir::new().unwrap();

    // --- 1. ARM64 ISO -> GPT + FAT32 + Win11 Tweaks + $WinPEDriver$ ---
    let arm64_iso = build_synthetic_windows_iso(tmp.path(), "win11_arm64", false, true);
    let drv_dir = tmp.path().join("arm64_drivers");
    fs::create_dir_all(&drv_dir).unwrap();
    fs::write(drv_dir.join("qcnvme.inf"), b"[Version]\nSignature=\"$WINDOWS NT$\"\n").unwrap();

    let arm64_img = tmp.path().join("usb_arm64.img");
    let loop_arm64 = LoopGuard::attach_new_image(&arm64_img, 128);

    let cfg_arm64 = FlashConfig {
        check_blocks: true,
        verify: true,
        windows_to_go: None,
        iso_path: arm64_iso,
        target_device: loop_arm64.dev.clone(),
        scheme: Some(PartitionScheme::Gpt),
        fs_mode: FsMode::Fat32,
        label: "WIN11_ARM64".to_string(),
        tweaks: Win11Tweaks {
            bypass_hw_checks: true,
            bypass_nro: true,
            disable_bitlocker: true,
            disable_telemetry: true,
            local_user: Some("ArmAdmin".to_string()),
        },
        drivers_dir: Some(drv_dir),
        legacy_bios: false,
        allow_non_removable: true,
        dry_run: false,
    };

    let plan_arm64 = flash_windows_usb(&cfg_arm64, None).expect("ARM64 FAT32 flash failed");
    assert_eq!(plan_arm64.resolved_fs, ResolvedFsMode::Fat32);
    assert_eq!(plan_arm64.iso_info.arch, TargetArch::Arm64);

    // Mount partition 1 and verify contents
    let p1 = partition_path(&loop_arm64.dev, 1);
    let guard = MountGuard::mount(&p1, ResolvedFsMode::Fat32).expect("mount FAT32 p1");
    assert!(guard.path().join("efi/boot/bootaa64.efi").is_file());
    assert!(guard.path().join("sources/install.wim").is_file());
    assert!(guard.path().join("$WinPEDriver$/qcnvme.inf").is_file());
    let unattend = fs::read_to_string(guard.path().join("autounattend.xml")).unwrap();
    assert!(unattend.contains("processorArchitecture=\"arm64\""));
    assert!(unattend.contains("BypassTPMCheck"));
    assert!(unattend.contains("BypassNRO"));
    assert!(unattend.contains("PreventDeviceEncryption"));
    assert!(unattend.contains("<Name>ArmAdmin</Name>"));
    guard.unmount().unwrap();
    drop(loop_arm64);

    // --- 2. x64 ISO -> GPT + NTFS + UEFI:NTFS (Rufus dual-partition mode) ---
    let x64_iso = build_synthetic_windows_iso(tmp.path(), "win11_x64", true, false);
    let x64_img = tmp.path().join("usb_x64_ntfs.img");
    let loop_x64 = LoopGuard::attach_new_image(&x64_img, 128);

    let cfg_x64 = FlashConfig {
        check_blocks: true,
        verify: true,
        windows_to_go: None,
        iso_path: x64_iso,
        target_device: loop_x64.dev.clone(),
        scheme: Some(PartitionScheme::Gpt),
        fs_mode: FsMode::Ntfs,
        label: "WIN11_X64".to_string(),
        tweaks: Win11Tweaks {
            bypass_hw_checks: true,
            bypass_nro: true,
            ..Default::default()
        },
        drivers_dir: None,
        legacy_bios: false,
        allow_non_removable: true,
        dry_run: false,
    };

    let plan_x64 = flash_windows_usb(&cfg_x64, None).expect("x64 NTFS+UEFI:NTFS flash failed");
    assert_eq!(plan_x64.resolved_fs, ResolvedFsMode::NtfsUefiNtfs);

    // Verify Partition 1 (NTFS) contents
    let p1_ntfs = partition_path(&loop_x64.dev, 1);
    let ntfs_guard = MountGuard::mount(&p1_ntfs, ResolvedFsMode::NtfsUefiNtfs).expect("mount NTFS p1");
    assert!(ntfs_guard.path().join("efi/boot/bootx64.efi").is_file());
    assert!(ntfs_guard.path().join("sources/install.wim").is_file());
    let unattend_x64 = fs::read_to_string(ntfs_guard.path().join("autounattend.xml")).unwrap();
    assert!(unattend_x64.contains("processorArchitecture=\"amd64\""));
    ntfs_guard.unmount().unwrap();

    // Verify Partition 2 (UEFI:NTFS) matches exact embedded 1 MiB image
    let p2_uefi = partition_path(&loop_x64.dev, 2);
    let mut p2_file = File::open(&p2_uefi).expect("open p2 UEFI:NTFS");
    let mut p2_bytes = vec![0u8; UEFI_NTFS_IMG.len()];
    p2_file.read_exact(&mut p2_bytes).unwrap();
    assert_eq!(p2_bytes, UEFI_NTFS_IMG, "UEFI:NTFS partition image mismatch");

    // --- 3. x64 ISO -> MBR + NTFS + UEFI:NTFS ---
    let mbr_iso = build_synthetic_windows_iso(tmp.path(), "win11_mbr", true, false);
    let cfg_mbr = FlashConfig {
        check_blocks: false,
        verify: false,
        windows_to_go: None,
        iso_path: mbr_iso,
        target_device: loop_x64.dev.clone(),
        scheme: Some(PartitionScheme::Mbr),
        fs_mode: FsMode::Ntfs,
        label: "WIN11_MBR".to_string(),
        tweaks: Win11Tweaks::default(),
        drivers_dir: None,
        legacy_bios: false,
        allow_non_removable: true,
        dry_run: false,
    };
    let plan_mbr = flash_windows_usb(&cfg_mbr, None).expect("MBR NTFS+UEFI:NTFS flash failed");
    assert_eq!(plan_mbr.scheme, PartitionScheme::Mbr);
    drop(loop_x64);
}
