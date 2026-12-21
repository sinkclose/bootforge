# dildows-deployer

## Usage

### Build

```bash
# Native (aarch64 or x86_64)
cargo build --release

# Cross-compile for x86_64 Linux
cargo build --release --target x86_64-unknown-linux-gnu
```

Required runtime tools: `util-linux` (`lsblk`, `sfdisk`, `wipefs`, `mount`, `umount`, `blockdev`), `dosfstools`, `ntfs-3g`, `wimtools` (for >4 GiB `install.wim` FAT32 splitting), `7zip` or `libarchive-tools`.

### Interactive TUI

```bash
sudo dildows-deployer
sudo dildows-deployer tui --iso /path/to/Windows.iso
```

### CLI

```bash
# Check system tools and kernel filesystem drivers
dildows-deployer doctor

# List USB / removable drives
dildows-deployer list
dildows-deployer list --all

# Inspect a Windows ISO (arch x64/ARM64, bootloaders, install.wim/esd size)
dildows-deployer inspect /path/to/Windows.iso

# Flash (auto: FAT32 + WIM split for Secure Boot, or NTFS + UEFI:NTFS)
sudo dildows-deployer flash /path/to/Windows.iso /dev/sdX

# Flash with Windows 11 bypasses (TPM/SecureBoot/RAM/CPU + BypassNRO)
sudo dildows-deployer flash /path/to/Win11_ARM64.iso /dev/sdX \
  --bypass-win11 \
  --disable-bitlocker \
  --disable-telemetry \
  --local-user Admin

# Flash using NTFS + embedded UEFI:NTFS (no WIM split, x64 & ARM64 UEFI)
sudo dildows-deployer flash /path/to/Win11_x64.iso /dev/sdX --fs ntfs --bypass-win11

# Flash with custom drivers copied into $WinPEDriver$ (e.g. ARM64 / NVMe / Wi-Fi)
sudo dildows-deployer flash /path/to/Win11_ARM64.iso /dev/sdX --drivers ./drivers

# MBR + Legacy BIOS (x64 only; requires ms-sys or grub-pc-bin)
sudo dildows-deployer flash /path/to/Win10_x64.iso /dev/sdX --scheme mbr --legacy-bios

# Dry run (validate ISO & device without writing)
dildows-deployer flash /path/to/Windows.iso /dev/sdX --dry-run
```

### Flash Flags

- `--scheme <gpt|mbr>` — Partition table (default: `gpt`)
- `--fs <auto|fat32|ntfs>` — Filesystem mode (default: `auto`)
- `--label <LABEL>` — Volume label (default: `WIN_INSTALL`)
- `--bypass-win11` — Enable `--bypass-hw` and `--bypass-nro`
- `--bypass-hw` — Bypass TPM 2.0, Secure Boot, RAM, CPU, and Storage checks
- `--bypass-nro` — Bypass Microsoft Account / internet requirement
- `--disable-bitlocker` — Disable automatic BitLocker encryption
- `--disable-telemetry` — Skip OOBE privacy/telemetry prompts
- `--local-user <NAME>` — Create a local administrator account
- `--drivers <DIR>` — Copy driver directory into `$WinPEDriver$`
- `--legacy-bios` — Install Legacy BIOS bootloader on MBR x64 drives
- `--allow-non-removable` — Allow external non-removable / loop block devices (system disks are always blocked)
- `--dry-run` — Validate and print plan without modifying the device
- `-y, --yes` — Skip wipe confirmation prompt
