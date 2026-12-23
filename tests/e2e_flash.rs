use dildows_deployer::device::{partition_path, validate_target_device};
use dildows_deployer::doctor::is_root;
use dildows_deployer::extract::{ExtractFs, flash_linux_usb};
use dildows_deployer::flasher::flash_windows_usb;
use dildows_deployer::iso::inspect_iso;
use dildows_deployer::partition::{MountGuard, UEFI_NTFS_IMG};
use dildows_deployer::raw::{RawKind, flash_raw_image};
use dildows_deployer::types::{
    FlashConfig, FsMode, PartitionScheme, ResolvedFsMode, TargetArch, Win11Tweaks,
};
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::symlink;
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
    fs::write(
        staging.join("sources/install.wim"),
        vec![0x49u8; 256 * 1024],
    )
    .unwrap();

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
        assert!(
            res.is_err(),
            "System disk /dev/sda must always be rejected!"
        );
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
    fs::write(
        drv_dir.join("qcnvme.inf"),
        b"[Version]\nSignature=\"$WINDOWS NT$\"\n",
    )
    .unwrap();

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
        raw: false,
        extract: false,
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
        raw: false,
        extract: false,
    };

    let plan_x64 = flash_windows_usb(&cfg_x64, None).expect("x64 NTFS+UEFI:NTFS flash failed");
    assert_eq!(plan_x64.resolved_fs, ResolvedFsMode::NtfsUefiNtfs);

    // Verify Partition 1 (NTFS) contents
    let p1_ntfs = partition_path(&loop_x64.dev, 1);
    let ntfs_guard =
        MountGuard::mount(&p1_ntfs, ResolvedFsMode::NtfsUefiNtfs).expect("mount NTFS p1");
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
    assert_eq!(
        p2_bytes, UEFI_NTFS_IMG,
        "UEFI:NTFS partition image mismatch"
    );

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
        raw: false,
        extract: false,
    };
    let plan_mbr = flash_windows_usb(&cfg_mbr, None).expect("MBR NTFS+UEFI:NTFS flash failed");
    assert_eq!(plan_mbr.scheme, PartitionScheme::Mbr);
    drop(loop_x64);
}

fn synthetic_hybrid_iso(size: usize) -> Vec<u8> {
    let mut buf = vec![0u8; size];
    buf[510] = 0x55;
    buf[511] = 0xAA;
    buf[446] = 0x80;
    buf[446 + 4] = 0x17;
    buf[32768] = 1;
    buf[32769..32774].copy_from_slice(b"CD001");
    buf[32774] = 1;
    buf[34816] = 0;
    buf[34817..34822].copy_from_slice(b"CD001");
    buf[34823..34823 + 23].copy_from_slice(b"EL TORITO SPECIFICATION");
    buf
}

#[test]
fn test_e2e_raw_hybrid_iso_write_and_verify() {
    if !is_root() {
        eprintln!("Skipping root loopback raw E2E test (run with `sudo -E cargo test`)");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let image_bytes = synthetic_hybrid_iso(4 * 1024 * 1024);
    let image_path = tmp.path().join("linux-hybrid.iso");
    fs::write(&image_path, &image_bytes).unwrap();

    let target_img = tmp.path().join("usb_raw.img");
    let loop_dev = LoopGuard::attach_new_image(&target_img, 8);

    let cfg = FlashConfig {
        check_blocks: true,
        verify: true,
        windows_to_go: None,
        iso_path: image_path,
        target_device: loop_dev.dev.clone(),
        scheme: None,
        fs_mode: FsMode::Auto,
        label: "IGNORED".to_string(),
        tweaks: Win11Tweaks::default(),
        drivers_dir: None,
        legacy_bios: false,
        allow_non_removable: true,
        dry_run: false,
        raw: true,
        extract: false,
    };

    let plan = flash_raw_image(&cfg, None).expect("raw hybrid ISO write failed");
    assert_eq!(plan.image.kind, RawKind::HybridIso);
    assert_eq!(plan.image.size_bytes, image_bytes.len() as u64);

    let written = fs::read(&loop_dev.dev).unwrap();
    assert_eq!(&written[..image_bytes.len()], image_bytes.as_slice());
    assert!(written[image_bytes.len()..].iter().all(|b| *b == 0));
    drop(loop_dev);

    // Too-small target must be rejected.
    let small_img = tmp.path().join("usb_small.img");
    let small_loop = LoopGuard::attach_new_image(&small_img, 2);
    let mut small_cfg = cfg;
    small_cfg.iso_path = tmp.path().join("linux-hybrid.iso");
    small_cfg.target_device = small_loop.dev.clone();
    let err = flash_raw_image(&small_cfg, None).unwrap_err().to_string();
    assert!(err.contains("too small"), "unexpected error: {err}");
}

fn build_synthetic_linux_iso(dir: &Path) -> PathBuf {
    let staging = dir.join("staging_linux");
    fs::create_dir_all(staging.join("EFI/BOOT")).unwrap();
    fs::create_dir_all(staging.join("isolinux")).unwrap();
    fs::create_dir_all(staging.join("live")).unwrap();
    fs::write(staging.join("EFI/BOOT/BOOTX64.EFI"), b"efi-stub").unwrap();
    fs::write(
        staging.join("isolinux/isolinux.cfg"),
        b"DEFAULT live\nLABEL live\n  KERNEL /isolinux/vmlinuz\n  APPEND initrd=/isolinux/initrd.img\n",
    )
    .unwrap();
    fs::write(staging.join("isolinux/vmlinuz"), b"kernel-stub").unwrap();
    fs::write(staging.join("isolinux/initrd.img"), b"initrd-stub").unwrap();
    fs::write(
        staging.join("live/hello.txt"),
        b"hello from extracted iso\n",
    )
    .unwrap();
    symlink("hello.txt", staging.join("live/link.txt")).unwrap();
    symlink(".", staging.join("ubuntu")).unwrap();

    let iso_path = dir.join("linux-extract-test.iso");
    let status = Command::new("xorriso")
        .args([
            "-as",
            "mkisofs",
            "-quiet",
            "-R",
            "-J",
            "-V",
            "LINUX_TEST",
            "-o",
        ])
        .arg(&iso_path)
        .arg(&staging)
        .status()
        .expect("xorriso must be installed to run integration tests");
    assert!(status.success(), "xorriso failed to build Linux test ISO");
    iso_path
}

#[test]
fn test_e2e_linux_extract_fat32_and_ext4() {
    if !is_root() {
        eprintln!("Skipping root loopback extract E2E test (run with `sudo -E cargo test`)");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let iso = build_synthetic_linux_iso(tmp.path());
    let info = inspect_iso(&iso).unwrap();
    assert!(!info.is_likely_windows_iso());
    assert_eq!(info.volume_label.as_deref(), Some("LINUX_TEST"));

    // --- FAT32 single partition ---
    let fat_img = tmp.path().join("extract_fat32.img");
    let fat_loop = LoopGuard::attach_new_image(&fat_img, 128);
    let cfg_fat = FlashConfig {
        check_blocks: true,
        verify: true,
        windows_to_go: None,
        iso_path: iso.clone(),
        target_device: fat_loop.dev.clone(),
        scheme: Some(PartitionScheme::Gpt),
        fs_mode: FsMode::Fat32,
        label: "IGNORED_FOR_EXTRACT".into(),
        tweaks: Win11Tweaks::default(),
        drivers_dir: None,
        legacy_bios: false,
        allow_non_removable: true,
        dry_run: false,
        raw: false,
        extract: true,
    };
    // Explicit label is honored.
    let plan_fat = flash_linux_usb(&cfg_fat, None).expect("FAT32 Linux extract failed");
    assert_eq!(plan_fat.fs, ExtractFs::Fat32);
    assert_eq!(plan_fat.label, "IGNORED_FOR");

    // Inspect the written partition contents.
    let p1 = partition_path(&fat_loop.dev, 1);
    let guard = MountGuard::mount(&p1, ResolvedFsMode::Fat32).expect("mount FAT32 extract");
    assert!(guard.path().join("EFI/BOOT/BOOTX64.EFI").is_file());
    assert_eq!(
        fs::read(guard.path().join("live/link.txt")).unwrap(),
        b"hello from extracted iso\n"
    );
    assert!(guard.path().join("syslinux/syslinux.cfg").is_file());
    let syslinux_cfg = fs::read_to_string(guard.path().join("syslinux/syslinux.cfg")).unwrap();
    assert!(syslinux_cfg.contains("/syslinux/vmlinuz"));
    assert!(!guard.path().join("ubuntu").exists());
    guard.unmount().unwrap();
    drop(fat_loop);

    // Default extract label uses the ISO volume label instead of WIN_INSTALL.
    let fat_img2 = tmp.path().join("extract_fat32_default_label.img");
    let fat_loop2 = LoopGuard::attach_new_image(&fat_img2, 128);
    let mut cfg_default = cfg_fat;
    cfg_default.target_device = fat_loop2.dev.clone();
    cfg_default.label = "WIN_INSTALL".into();
    cfg_default.fs_mode = FsMode::Auto;
    cfg_default.check_blocks = false;
    cfg_default.verify = false;
    let plan_default =
        flash_linux_usb(&cfg_default, None).expect("Linux extract with default settings failed");
    assert_eq!(plan_default.fs, ExtractFs::Fat32);
    assert_eq!(plan_default.label, "LINUX_TEST");
    drop(fat_loop2);

    // --- ext4 root + FAT32 ESP ---
    let ext_img = tmp.path().join("extract_ext4.img");
    let ext_loop = LoopGuard::attach_new_image(&ext_img, 320);
    let cfg_ext = FlashConfig {
        check_blocks: false,
        verify: true,
        windows_to_go: None,
        iso_path: iso,
        target_device: ext_loop.dev.clone(),
        scheme: Some(PartitionScheme::Gpt),
        fs_mode: FsMode::Ext4,
        label: "WIN_INSTALL".into(),
        tweaks: Win11Tweaks::default(),
        drivers_dir: None,
        legacy_bios: false,
        allow_non_removable: true,
        dry_run: false,
        raw: false,
        extract: true,
    };
    let plan_ext = flash_linux_usb(&cfg_ext, None).expect("ext4 Linux extract failed");
    assert_eq!(plan_ext.fs, ExtractFs::Ext4);
    assert_eq!(plan_ext.label, "LINUX_TEST");

    let esp = partition_path(&ext_loop.dev, 1);
    let root = partition_path(&ext_loop.dev, 2);
    let esp_guard = MountGuard::read_only(&esp, ResolvedFsMode::Fat32).expect("mount ESP");
    assert!(esp_guard.path().join("EFI/BOOT/BOOTX64.EFI").is_file());
    esp_guard.unmount().unwrap();
    let root_guard = MountGuard::read_only_ext4(&root).expect("mount ext4 root");
    assert!(root_guard.path().join("live/hello.txt").is_file());
    let link_target = fs::read_link(root_guard.path().join("live/link.txt")).unwrap();
    assert_eq!(link_target, PathBuf::from("hello.txt"));
    assert!(root_guard.path().join("ubuntu").is_symlink());
    assert!(root_guard.path().join("syslinux/extlinux.conf").is_file());
    root_guard.unmount().unwrap();
    drop(ext_loop);
}

#[test]
fn test_e2e_linux_extract_mbr_fat32_ext4_and_too_small() {
    if !is_root() {
        eprintln!("Skipping root loopback extract MBR test (run with `sudo -E cargo test`)");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let iso = build_synthetic_linux_iso(tmp.path());

    // MBR + FAT32 (auto filesystem)
    let fat_img = tmp.path().join("extract_mbr_fat32.img");
    let fat_loop = LoopGuard::attach_new_image(&fat_img, 128);
    let cfg_fat = FlashConfig {
        check_blocks: false,
        verify: true,
        windows_to_go: None,
        iso_path: iso.clone(),
        target_device: fat_loop.dev.clone(),
        scheme: Some(PartitionScheme::Mbr),
        fs_mode: FsMode::Auto,
        label: "WIN_INSTALL".into(),
        tweaks: Win11Tweaks::default(),
        drivers_dir: None,
        legacy_bios: false,
        allow_non_removable: true,
        dry_run: false,
        raw: false,
        extract: true,
    };
    let plan_fat = flash_linux_usb(&cfg_fat, None).expect("MBR FAT32 Linux extract failed");
    assert_eq!(plan_fat.scheme, PartitionScheme::Mbr);
    assert_eq!(plan_fat.fs, ExtractFs::Fat32);
    assert_eq!(plan_fat.label, "LINUX_TEST");
    let mut mbr = [0u8; 512];
    File::open(&fat_loop.dev)
        .unwrap()
        .read_exact(&mut mbr)
        .unwrap();
    assert_eq!((mbr[510], mbr[511]), (0x55, 0xAA), "MBR signature missing");
    assert_eq!(mbr[446] & 0x80, 0x80, "MBR partition must be bootable");
    assert_eq!(mbr[446 + 4], 0xef, "MBR FAT32 extract partition type");
    let p1 = partition_path(&fat_loop.dev, 1);
    let guard = MountGuard::read_only(&p1, ResolvedFsMode::Fat32).expect("mount MBR FAT32");
    assert!(guard.path().join("EFI/BOOT/BOOTX64.EFI").is_file());
    assert_eq!(
        fs::read(guard.path().join("live/hello.txt")).unwrap(),
        b"hello from extracted iso\n"
    );
    guard.unmount().unwrap();
    drop(fat_loop);

    // MBR + ext4 root + ESP
    let ext_img = tmp.path().join("extract_mbr_ext4.img");
    let ext_loop = LoopGuard::attach_new_image(&ext_img, 320);
    let mut cfg_ext = cfg_fat;
    cfg_ext.target_device = ext_loop.dev.clone();
    cfg_ext.fs_mode = FsMode::Ext4;
    let plan_ext = flash_linux_usb(&cfg_ext, None).expect("MBR ext4 Linux extract failed");
    assert_eq!(plan_ext.scheme, PartitionScheme::Mbr);
    assert_eq!(plan_ext.fs, ExtractFs::Ext4);
    let mut mbr = [0u8; 512];
    File::open(&ext_loop.dev)
        .unwrap()
        .read_exact(&mut mbr)
        .unwrap();
    assert_eq!((mbr[510], mbr[511]), (0x55, 0xAA));
    assert_eq!(mbr[446], 0x00, "MBR ESP is not the BIOS boot partition");
    assert_eq!(mbr[446 + 4], 0xef, "MBR ESP partition type");
    assert_eq!(
        mbr[446 + 16] & 0x80,
        0x80,
        "MBR ext4 root must be active for extlinux BIOS boot"
    );
    assert_eq!(mbr[446 + 16 + 4], 0x83, "MBR ext4 partition type");
    let esp = partition_path(&ext_loop.dev, 1);
    let root = partition_path(&ext_loop.dev, 2);
    let esp_guard = MountGuard::read_only(&esp, ResolvedFsMode::Fat32).expect("mount MBR ESP");
    assert!(esp_guard.path().join("EFI/BOOT/BOOTX64.EFI").is_file());
    esp_guard.unmount().unwrap();
    let root_guard = MountGuard::read_only_ext4(&root).expect("mount MBR ext4 root");
    assert_eq!(
        fs::read(root_guard.path().join("live/hello.txt")).unwrap(),
        b"hello from extracted iso\n"
    );
    assert!(root_guard.path().join("ubuntu").is_symlink());
    root_guard.unmount().unwrap();
    drop(ext_loop);

    // Too-small target must be rejected before modification.
    let small_img = tmp.path().join("extract_too_small.img");
    let small_loop = LoopGuard::attach_new_image(&small_img, 16);
    let cfg_small = FlashConfig {
        check_blocks: false,
        verify: false,
        windows_to_go: None,
        iso_path: iso,
        target_device: small_loop.dev.clone(),
        scheme: Some(PartitionScheme::Gpt),
        fs_mode: FsMode::Auto,
        label: "WIN_INSTALL".into(),
        tweaks: Win11Tweaks::default(),
        drivers_dir: None,
        legacy_bios: false,
        allow_non_removable: true,
        dry_run: false,
        raw: false,
        extract: true,
    };
    let err = flash_linux_usb(&cfg_small, None).unwrap_err().to_string();
    assert!(err.contains("too small"), "unexpected error: {err}");
    let small_bytes = fs::read(&small_loop.dev).unwrap();
    assert!(
        small_bytes.iter().all(|b| *b == 0),
        "too-small target must not be modified"
    );
    drop(small_loop);
}

#[test]
fn test_e2e_cli_extract_dispatch_and_flags() {
    if !is_root() {
        eprintln!("Skipping root CLI E2E test (run with `sudo -E cargo test`)");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let iso = build_synthetic_linux_iso(tmp.path());
    let bin = env!("CARGO_BIN_EXE_dildows-deployer");

    // Hybrid ISO: auto dispatch is raw/DD, --extract forces extract mode.
    let hybrid = tmp.path().join("hybrid-linux.iso");
    let mut bytes = fs::read(&iso).unwrap();
    bytes[510] = 0x55;
    bytes[511] = 0xAA;
    bytes[446] = 0x80;
    bytes[446 + 4] = 0x17;
    fs::write(&hybrid, bytes).unwrap();

    let raw_img = tmp.path().join("cli_raw_dry.img");
    let raw_loop = LoopGuard::attach_new_image(&raw_img, 128);
    let out = Command::new(bin)
        .args(["flash"])
        .arg(&hybrid)
        .arg(&raw_loop.dev)
        .args(["--dry-run", "--allow-non-removable"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "raw dry-run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Raw Image Flash Plan (DD mode)"),
        "{stdout}"
    );

    let out = Command::new(bin)
        .args(["flash"])
        .arg(&hybrid)
        .arg(&raw_loop.dev)
        .args(["--extract", "--dry-run", "--allow-non-removable"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "extract dry-run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Linux Extract Flash Plan"), "{stdout}");
    assert!(stdout.contains("FAT32 (single partition)"), "{stdout}");

    let out = Command::new(bin)
        .args(["flash"])
        .arg(&hybrid)
        .arg(&raw_loop.dev)
        .args(["--extract", "--raw", "--dry-run", "--allow-non-removable"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("Choose either --raw or --extract"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    drop(raw_loop);

    // Non-hybrid Linux ISO: auto dispatch extracts and verifies through the CLI.
    let extract_img = tmp.path().join("cli_extract_write.img");
    let extract_loop = LoopGuard::attach_new_image(&extract_img, 128);
    let out = Command::new(bin)
        .args(["flash"])
        .arg(&iso)
        .arg(&extract_loop.dev)
        .args(["--yes", "--verify", "--allow-non-removable"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "CLI extract failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Linux Extract Flash Plan"), "{stdout}");
    assert!(stdout.contains("Verify: true"), "{stdout}");
    assert!(stdout.contains("Successfully extracted"), "{stdout}");
    let p1 = partition_path(&extract_loop.dev, 1);
    let guard = MountGuard::read_only(&p1, ResolvedFsMode::Fat32).expect("mount CLI extract");
    assert!(guard.path().join("EFI/BOOT/BOOTX64.EFI").is_file());
    assert!(guard.path().join("syslinux/syslinux.cfg").is_file());
    guard.unmount().unwrap();
    drop(extract_loop);
}
