use crate::doctor::resolve_command;
use crate::iso::inspect_iso;
use anyhow::{Context, Result, ensure};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Instant;
use tempfile::{Builder, TempDir, TempPath};

pub struct Image {
    pub title: &'static str,
    pub language: &'static str,
    pub size: u64,
    pub url: &'static str,
}

// Static evaluation media only. Retail links issued by Microsoft expire.
pub const CATALOG: &[Image] = &[
    Image {
        title: "windows 11 enterprise 26h2",
        language: "en-us",
        size: 8_225_329_152,
        url: "https://software-static.download.prss.microsoft.com/dbazure/26300.9457.260913-1737.26h2_ge_release_svc_refresh_CLIENTENTERPRISEEVAL_OEMRET_x64FRE_en-us.iso",
    },
    Image {
        title: "windows 11 enterprise ltsc 2024",
        language: "en-us",
        size: 5_112_850_432,
        url: "https://software-static.download.prss.microsoft.com/dbazure/888969d5-f34g-4e03-ac9d-1f9786c66749/26100.1742.240906-0331.ge_release_svc_refresh_CLIENT_LTSC_EVAL_x64FRE_en-us.iso",
    },
    Image {
        title: "windows 10 enterprise 22h2",
        language: "en-us",
        size: 5_550_497_792,
        url: "https://software-static.download.prss.microsoft.com/dbazure/988969d5-f34g-4e03-ac9d-1f9786c66750/19045.2006.220908-0225.22h2_release_svc_refresh_CLIENTENTERPRISEEVAL_OEMRET_x64FRE_en-us.iso",
    },
    Image {
        title: "windows 10 enterprise ltsc 2021",
        language: "en-us",
        size: 4_898_582_528,
        url: "https://software-download.microsoft.com/download/pr/19044.1288.211006-0501.21h2_release_svc_refresh_CLIENT_LTSC_EVAL_x64FRE_en-us.iso",
    },
    Image {
        title: "windows server 2025",
        language: "ru-ru",
        size: 8_110_213_120,
        url: "https://software-static.download.prss.microsoft.com/dbazure/998969d5-f34g-4e03-ac9d-1f9786c66749/26100.32230.260111-0550.lt_release_svc_refresh_SERVER_EVAL_x64FRE_ru-ru.iso",
    },
    Image {
        title: "windows server 2025",
        language: "en-us",
        size: 8_152_356_864,
        url: "https://software-static.download.prss.microsoft.com/dbazure/998969d5-f34g-4e03-ac9d-1f9786c66749/26100.32230.260111-0550.lt_release_svc_refresh_SERVER_EVAL_x64FRE_en-us.iso",
    },
    Image {
        title: "windows server 2022",
        language: "ru-ru",
        size: 5_008_531_456,
        url: "https://software-static.download.prss.microsoft.com/sg/download/888969d5-f34g-4e03-ac9d-1f9786c66749/SERVER_EVAL_x64FRE_ru-ru.iso",
    },
    Image {
        title: "windows server 2022",
        language: "en-us",
        size: 5_044_094_976,
        url: "https://software-static.download.prss.microsoft.com/sg/download/888969d5-f34g-4e03-ac9d-1f9786c66749/SERVER_EVAL_x64FRE_en-us.iso",
    },
];

pub(crate) fn official(url: &str) -> bool {
    let Some((host, path)) = url.strip_prefix("https://").and_then(|s| s.split_once('/')) else {
        return false;
    };
    matches!(
        host,
        "software.download.prss.microsoft.com"
            | "software-static.download.prss.microsoft.com"
            | "software-download.microsoft.com"
            | "download.microsoft.com"
    ) && path
        .split('?')
        .next()
        .is_some_and(|p| p.to_ascii_lowercase().ends_with(".iso"))
        && !url.contains(['\\', '#', '"'])
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
}

pub struct Download {
    child: Child,
    staging: TempDir,
    destination: PathBuf,
    pub started: Instant,
    pub total: Option<u64>,
}

impl Download {
    pub fn start(url: &str, image: Option<&Image>) -> Result<Self> {
        ensure!(
            official(url),
            "Paste a direct Microsoft HTTPS .iso download link"
        );
        let cwd = std::env::current_dir()?;
        let staging = Builder::new()
            .prefix(".bootforge-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&cwd)?;
        let name = image.map_or_else(
            || {
                format!(
                    "windows-{}",
                    staging
                        .path()
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .trim_start_matches(".bootforge-")
                )
            },
            |i| format!("{}-{}-x64", i.title.replace(' ', "-"), i.language),
        );
        let destination = cwd.join(format!("{name}.iso"));
        ensure!(
            !destination.try_exists()?,
            "{} already exists",
            destination.display()
        );
        let child = Command::new(resolve_command("aria2c"))
            .args([
                "--no-conf",
                "--no-netrc",
                "--quiet",
                "--follow-metalink=false",
                "--follow-torrent=false",
                "--auto-file-renaming=false",
                "--allow-overwrite=false",
                "--file-allocation=none",
                "--check-certificate=true",
                "--split=8",
                "--max-connection-per-server=8",
                "--connect-timeout=30",
                "--timeout=60",
                "--max-tries=4",
                "--retry-wait=3",
                "--out=image.iso",
                url,
            ])
            .current_dir(staging.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("aria2c")?;
        Ok(Self {
            child,
            staging,
            destination,
            started: Instant::now(),
            total: image.map(|i| i.size),
        })
    }

    pub fn bytes(&self) -> u64 {
        // Segments are written out of order; logical length can jump to 100% immediately.
        self.staging
            .path()
            .join("image.iso")
            .metadata()
            .map_or(0, |m| (m.blocks() * 512).min(m.len()))
    }

    pub fn poll(&mut self) -> Result<Option<PathBuf>> {
        let Some(status) = self.child.try_wait()? else {
            return Ok(None);
        };
        ensure!(
            status.success(),
            "Download failed ({status}). Check free space and link expiry."
        );
        let path = self.staging.path().join("image.iso");
        let file = fs::File::open(&path)?;
        file.sync_all()?;
        if let Some(size) = self.total {
            ensure!(file.metadata()?.len() == size, "iso size mismatch");
        }
        ensure!(
            inspect_iso(&path)?.is_likely_windows_iso(),
            "Download is not a Windows ISO"
        );
        // Publish only a complete image, without replacing a file created during transfer.
        TempPath::try_from_path(path)?.persist_noclobber(&self.destination)?;
        Ok(Some(self.destination.clone()))
    }
}

impl Drop for Download {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_has_unique_direct_microsoft_images() {
        let mut names = std::collections::HashSet::new();
        for image in CATALOG {
            assert!(official(image.url));
            assert!(image.url.ends_with(&format!("_{}.iso", image.language)));
            assert!(names.insert((image.title, image.language)));
        }
    }

    #[test]
    fn only_direct_microsoft_iso_links() {
        assert!(official(
            "https://software-static.download.prss.microsoft.com/dbazure/Windows.iso"
        ));
        assert!(official(
            "https://software.download.prss.microsoft.com/db/Win.ISO?token=example"
        ));
        for url in [
            "http://download.microsoft.com/a.iso",
            "https://download.microsoft.com@other.org/a.iso",
            "https://download.microsoft.com.example.org/a.iso",
            "https://software-static.download.prss.microsoft.com.example.org/a.iso",
            "https://download.microsoft.com/a.html?x=.iso",
        ] {
            assert!(!official(url));
        }
    }
}
