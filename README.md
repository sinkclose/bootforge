# bootforge

## Usage

### Linux packages

The release workflow builds these formats for `x86_64` and `aarch64`:

| Distribution family | Artifact |
| --- | --- |
| Debian, Ubuntu, Mint, Pop!_OS | `.deb` (`amd64` or `arm64`) |
| Fedora, RHEL derivatives, openSUSE | `.rpm` |
| Arch Linux, Manjaro, EndeavourOS | `.pkg.tar.zst` |
| Alpine Linux | `.apk` |
| Other Linux distributions | static musl binary or `.tar.gz` |

Check the release `SHA256SUMS.txt` before installation. These are standalone
packages, not signed distro repositories. Repository availability of codecs,
NTFS and WIM tools varies; run `bootforge doctor` after installation.
Use the static archive if a dependency is missing from your distribution.

### Build

```bash
# Native (aarch64 or x86_64)
cargo build --release

# Cross-compile for x86_64 Linux
cargo build --release --target x86_64-unknown-linux-gnu
```

Required runtime tools: `util-linux` (`lsblk`, `sfdisk`, `wipefs`, `mount`, `umount`, `blockdev`), `dosfstools`, `ntfs-3g`, `wimtools` (for >4 GiB `install.wim` FAT32 splitting), `7zip` (`7z` or `7zz` for Windows UDF images). Linux extract mode additionally uses `e2fsprogs` (`mkfs.ext4`) for `--fs ext4`, `syslinux` for Legacy BIOS on FAT32, and `extlinux` for Legacy BIOS on ext4; `bootforge doctor` reports their availability.

To package a local build, install nFPM 2.49.2 and `envsubst`, build the matching
`*-unknown-linux-musl` release target, then run
`bash .github/package.sh x86_64 v1.1.0 target/dist` (or use `aarch64`).

Every branch push builds all release packages as nightly artifacts and updates
the rolling `nightly` prerelease. Pushing a `v*` tag, or running the workflow
manually with a `tag` input, publishes a normal GitHub release instead.

### Interactive TUI

```bash
sudo bootforge
sudo bootforge tui --iso /path/to/Windows.iso
```

Press `l` or click the language indicator to switch between English and Russian
without resetting the form. The TUI uses the first nonempty value of
`BOOTFORGE_LANG`, `LC_ALL`, `LC_MESSAGES`, `LANG`, defaulting to English.
For example: `sudo BOOTFORGE_LANG=ru bootforge tui`.
Paths, device names, typed values and diagnostic output retain their original case.

Use a mouse-capable terminal (72 x 20 or larger) or navigate with `Tab` / `Shift+Tab`.
Click a drive, setting or checkbox. Scroll over the drive list or ISO field to cycle choices.
`O` opens the ISO browser; click a directory or file, or use arrows, `Enter` and `Backspace`.
Click a text field to edit it; `Enter` applies changes and `Esc` cancels.
`R` refreshes drives, `A` toggles all disks, `E` switches between raw/DD and Linux extract for a hybrid Linux ISO, and `Q` quits setup.
**Review & write** opens a separate erase confirmation. Check the target path and size
before clicking **Erase and write** or pressing `Y`. `Esc` cancels.

**P — Write options** toggles the read scan (`B`), SHA-256 verification (`V`) and
experimental Windows To Go (`W`). Use `+` / `-` to select the WIM/ESD image index.
All three features are off by default.

**D — ISO catalog** lists official Microsoft x64 evaluation images: Windows 10
and 11 Enterprise (including LTSC) in English and Windows Server 2022/2025 in
English and Russian. These are time-limited evaluation editions, not Home or Pro.
Click a row or use the arrow keys / mouse wheel, then press `Enter` to download.
For other editions, press `Tab` or paste a direct Microsoft HTTPS ISO link from
[Windows 11 x64](https://www.microsoft.com/software-download/windows11) or
[Windows 11 ARM64](https://www.microsoft.com/software-download/windows11arm64).

Install `aria2` (`aria2c`) for segmented downloads with up to eight connections.
Progress is estimated from allocated disk blocks. `Esc` cancels and removes
partial files. The downloader checks the catalog size and inspects the ISO before
saving it in the current directory and selecting it. Existing files are never
overwritten. Run without sudo to download as your own user. Inspection is not a
signature check; compare the SHA-256 with the value published by Microsoft.

### Linux images

Linux/BSD ISOs support two modes:

- **Raw/DD mode** (automatic for hybrid isohybrid ISOs and `.img`, `.raw`, `.dd`,
  `.bin` disk images): the image is written byte-for-byte to the whole target
  device with no partitioning, formatting or file copying. Use `--raw` to force
  raw/DD mode for an image that is not auto-detected.
- **Extract mode** (automatic for non-hybrid Linux/BSD ISOs, or force with
  `--extract`): ISO files are copied to a FAT32 partition or an ext4 root + FAT32
  EFI system partition, and bootloaders are installed. This is useful when raw
  writing is undesirable or when the ISO is not isohybrid.

```bash
# Hybrid Linux ISO -> raw/DD byte-for-byte (auto-detected)
sudo bootforge flash /path/to/ubuntu.iso /dev/sdX

# Force extract mode for a hybrid ISO
sudo bootforge flash /path/to/ubuntu.iso /dev/sdX --extract

# Raw disk image -> raw/DD byte-for-byte
sudo bootforge flash /path/to/raspios.img /dev/sdX

# Force raw/DD for another hybrid image
sudo bootforge flash /path/to/image.iso /dev/sdX --raw --verify
```

#### Linux extract mode

- `--fs auto` (default): uses FAT32 for a single partition unless any ISO file is
  larger than 4 GiB, in which case it uses ext4 + FAT32 ESP. `--fs fat32` forces
  FAT32 (fails if a file is too large); `--fs ext4` forces ext4 + ESP; `--fs ntfs`
  is not supported for Linux extract.
- UEFI boot files from `/EFI` are copied to the FAT32 root (`/EFI/...`) or to the
  ESP (`/EFI/...`). For Legacy BIOS boot, `isolinux`/`syslinux` configurations are
  prepared under `/syslinux`; `syslinux` (FAT32) or `extlinux` (ext4) is installed
  when available, with a GRUB `i386-pc` fallback when the ISO has a GRUB config.
  If no BIOS bootloader tool is installed, the drive still boots via UEFI and the
  tool prints a note.
- ext4 preserves symlinks and file permissions. FAT32 dereferences file symlinks
  and skips self-referential directory symlinks that FAT cannot represent.
- Volume label defaults to the original ISO volume label (or the ISO file name),
  sanitized to the filesystem limit, so labels referenced by boot configs are
  retained when they fit. Use `--label` to override.
- All Linux extract options (`--fs`, `--scheme`, `--label`) are ignored/rejected in
  raw mode; Windows installer options do not apply to Linux extract mode.
- In the TUI, press `e` to switch between raw/DD and Linux extract for a hybrid
  Linux ISO (or click the mode note). The mode is also shown in the details panel
  and confirmation dialog.

The target must be at least as large as the image/content. `--dry-run` shows the
plan without writing, `--check-blocks` scans the whole drive first, and `--verify`
compares the written bytes/data after unmounting. In raw/DD mode verification
compares the SHA-256 of the written bytes with the source image; in extract mode
it remounts the written filesystems read-only and verifies SHA-256 of every copied
file. Windows installer options (`--scheme` for raw, `--fs ntfs`, installer tweaks,
`--drivers`, `--legacy-bios`, `--windows-to-go`) do not apply to Linux modes.
Linux extract needs `mkfs.ext4` (`e2fsprogs`) for `--fs ext4`, `syslinux` for
Legacy BIOS on FAT32, and `extlinux` for Legacy BIOS on ext4.

### Windows To Go (experimental)

For x64 UEFI only, use a dedicated USB SSD of at least 32 GB (64 GB or larger
recommended). This mode creates a GPT with a 512 MiB FAT32 EFI system partition
and an NTFS Windows volume. It applies the specified image directly to NTFS and
uses [BCD-SYS](https://github.com/jpz4085/BCD-SYS) with the USB ESP explicitly
selected, not the host ESP. Install `wimlib-imagex` with NTFS support, `bcd-sys`
and its Linux dependencies (`hivexsh`, `hivexregedit`, `setfattr`, `fatattr`,
`peres`, `xxd`). Installer tweaks, driver injection and legacy BIOS are not used.

Use `wimlib-imagex info /path/to/sources/install.wim` on a mounted ISO to identify
the edition index (or use `install.esd`). Check the plan with `--dry-run` first:

```bash
bootforge flash /path/to/Windows.iso /dev/sdX --windows-to-go 1 --dry-run
```

This is an experimental portable deployment, not a guarantee of boot support
for every Windows edition or device. It does not configure Windows SAN policy
to keep internal drives offline. Do not assume the host's drives will be hidden.

### CLI

```bash
# Check system tools and kernel filesystem drivers
bootforge doctor

# List USB / removable drives
bootforge list
bootforge list --all

# Inspect a Windows ISO (arch x64/ARM64, bootloaders, install.wim/esd size)
# or a hybrid ISO / raw disk image (MBR/GPT, ISO9660, El Torito)
bootforge inspect /path/to/Windows.iso
bootforge inspect /path/to/ubuntu.iso

# Flash (auto: FAT32 + WIM split for Secure Boot, or NTFS + UEFI:NTFS)
sudo bootforge flash /path/to/Windows.iso /dev/sdX

# Hybrid Linux ISO or raw disk image (auto-detected, raw/DD byte-for-byte)
sudo bootforge flash /path/to/ubuntu.iso /dev/sdX
sudo bootforge flash /path/to/raspios.img /dev/sdX

# Force raw/DD mode for another hybrid image
sudo bootforge flash /path/to/image.iso /dev/sdX --raw

# Force Linux extract mode (copy files + install bootloader) on FAT32 or ext4
sudo bootforge flash /path/to/ubuntu.iso /dev/sdX --extract
sudo bootforge flash /path/to/ubuntu.iso /dev/sdX --extract --fs ext4 --verify

# Flash with Windows 11 bypasses (TPM/SecureBoot/RAM/CPU + BypassNRO)
sudo bootforge flash /path/to/Win11_ARM64.iso /dev/sdX \
  --bypass-win11 \
  --disable-bitlocker \
  --disable-telemetry \
  --local-user Admin

# Flash using NTFS + embedded UEFI:NTFS (no WIM split, x64 & ARM64 UEFI)
sudo bootforge flash /path/to/Win11_x64.iso /dev/sdX --fs ntfs --bypass-win11

# Flash with custom drivers copied into $WinPEDriver$ (e.g. ARM64 / NVMe / Wi-Fi)
sudo bootforge flash /path/to/Win11_ARM64.iso /dev/sdX --drivers ./drivers

# MBR + Legacy BIOS (x64 only; requires ms-sys or grub-pc-bin)
sudo bootforge flash /path/to/Win10_x64.iso /dev/sdX --scheme mbr --legacy-bios

# Dry run (validate ISO & device without writing)
bootforge flash /path/to/Windows.iso /dev/sdX --dry-run
```

### Flash Flags

- `--check-blocks` — Read the whole target before erasing, stopping on the first I/O error. This does not test writes or detect fake capacity.
- `--verify` — Flush and remount read-only, then compare SHA-256 hashes. Copied files are hashed from the ISO stream; generated files (including split WIMs and applied Windows files) are hashed before unmount and checked for persistence. The raw UEFI:NTFS image is compared byte-for-byte. In raw/DD mode the written image bytes are read back and compared by SHA-256 with the source.
- `--raw` — Write a hybrid Linux ISO or raw disk image byte-for-byte (auto-detected when omitted)
- `--extract` — Extract a Linux/BSD ISO to FAT32 or ext4 + ESP and install a bootloader
- `--windows-to-go <INDEX>` — Apply the selected 1-based x64 Windows image instead of creating an installer.
- `--scheme <gpt|mbr>` — Partition table (default: `gpt`)
- `--fs <auto|fat32|ntfs|ext4>` — Filesystem mode (default: `auto`; Windows supports `fat32`/`ntfs`, Linux extract supports `fat32`/`ext4`)
- `--label <LABEL>` — Volume label (Windows default: `WIN_INSTALL`; Linux extract default: ISO volume label or file name)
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
