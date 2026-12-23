use anyhow::Result;
use clap::{Parser, Subcommand};
use dildows_deployer::cli::{cmd_doctor, cmd_flash, cmd_inspect, cmd_list};
use dildows_deployer::tui::run_tui;
use dildows_deployer::types::{FlashConfig, FsMode, PartitionScheme, Win11Tweaks};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "dildows-deployer",
    version,
    about = "Rufus-like Linux utility in Rust for creating bootable Windows, Linux and raw USB drives"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Launch the interactive Rufus-style TUI (default when run with no arguments)
    Tui {
        /// Optional Windows ISO path to pre-select in the TUI
        #[arg(short, long)]
        iso: Option<PathBuf>,
    },

    /// List detected USB / removable drives
    List {
        /// Show all whole-disk block devices (including protected system disks & loop devices)
        #[arg(short, long)]
        all: bool,
    },

    /// Inspect a Windows ISO, Linux/BSD ISO, hybrid ISO or raw disk image and recommend a write mode
    Inspect {
        /// Path to the .iso / .img file
        iso: PathBuf,
    },

    /// Create a bootable USB drive from a Windows ISO, Linux ISO (raw or extract), or raw disk image
    Flash {
        /// Path to the .iso / .img image (Windows installer, Linux ISO, or raw disk image)
        iso: PathBuf,

        /// Target whole-disk block device (e.g. /dev/sdb — NOT /dev/sdb1)
        device: PathBuf,

        /// Read the entire drive before erasing; stop at the first unreadable block
        #[arg(long)]
        check_blocks: bool,

        /// Remount and verify file contents after flushing
        #[arg(long)]
        verify: bool,

        /// Experimental x64 Windows To Go: apply a 1-based WIM/ESD image index
        #[arg(long)]
        windows_to_go: Option<u32>,

        /// Partition table scheme (default: auto -> GPT for UEFI x64 & ARM64)
        #[arg(long, value_enum)]
        scheme: Option<PartitionScheme>,

        /// Filesystem mode: auto, fat32, ntfs (Rufus UEFI:NTFS) for Windows; auto/fat32/ext4 for Linux extract
        #[arg(long, value_enum, default_value_t = FsMode::Auto)]
        fs: FsMode,

        /// Volume label (Windows default: WIN_INSTALL; Linux extract default: ISO volume label or file name)
        #[arg(long, default_value = "WIN_INSTALL")]
        label: String,

        /// Shortcut: enable Windows 11 TPM/SecureBoot/RAM/CPU bypass AND Microsoft Account bypass (BypassNRO)
        #[arg(long)]
        bypass_win11: bool,

        /// Bypass Windows 11 TPM 2.0, Secure Boot, 4GB RAM, CPU & Storage checks (LabConfig)
        #[arg(long)]
        bypass_hw: bool,

        /// Bypass Microsoft Account & internet requirement during OOBE (BypassNRO)
        #[arg(long)]
        bypass_nro: bool,

        /// Disable automatic BitLocker device encryption
        #[arg(long)]
        disable_bitlocker: bool,

        /// Skip OOBE privacy/telemetry questions & EULA
        #[arg(long)]
        disable_telemetry: bool,

        /// Automatically create a local administrator account with the given username
        #[arg(long)]
        local_user: Option<String>,

        /// Directory of drivers to copy into $WinPEDriver$ (useful for ARM64 laptops / NVMe / Wi-Fi)
        #[arg(long)]
        drivers: Option<PathBuf>,

        /// Install Legacy BIOS bootloader on MBR x64 drives (requires ms-sys or grub-pc-bin)
        #[arg(long)]
        legacy_bios: bool,

        /// Force raw/DD mode (byte-for-byte write). Auto-detected for hybrid Linux ISOs and .img/.raw/.dd/.bin files
        #[arg(long)]
        raw: bool,

        /// Force Linux extract mode: copy ISO files to FAT32/ext4 and install syslinux/extlinux/GRUB/EFI boot
        #[arg(long)]
        extract: bool,

        /// Allow flashing non-removable / loop devices (system disks are ALWAYS blocked)
        #[arg(long)]
        allow_non_removable: bool,

        /// Validate ISO & device and display flash plan without modifying anything
        #[arg(long)]
        dry_run: bool,

        /// Skip interactive wipe confirmation prompt
        #[arg(short, long)]
        yes: bool,
    },

    /// Check required system tools, kernel filesystem drivers, and host architecture
    Doctor,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        None => run_tui(None),
        Some(Commands::Tui { iso }) => run_tui(iso),
        Some(Commands::List { all }) => cmd_list(all),
        Some(Commands::Inspect { iso }) => cmd_inspect(&iso),
        Some(Commands::Doctor) => cmd_doctor(),
        Some(Commands::Flash {
            iso,
            device,
            check_blocks,
            verify,
            windows_to_go,
            scheme,
            fs,
            label,
            bypass_win11,
            bypass_hw,
            bypass_nro,
            disable_bitlocker,
            disable_telemetry,
            local_user,
            drivers,
            legacy_bios,
            raw,
            extract,
            allow_non_removable,
            dry_run,
            yes,
        }) => {
            let tweaks = Win11Tweaks {
                bypass_hw_checks: bypass_win11 || bypass_hw,
                bypass_nro: bypass_win11 || bypass_nro,
                disable_bitlocker,
                disable_telemetry,
                local_user,
            };
            let cfg = FlashConfig {
                check_blocks,
                verify,
                windows_to_go,
                iso_path: iso,
                target_device: device,
                scheme,
                fs_mode: fs,
                label,
                tweaks,
                drivers_dir: drivers,
                legacy_bios,
                allow_non_removable,
                dry_run,
                raw,
                extract,
            };
            cmd_flash(cfg, yes)
        }
    }
}
