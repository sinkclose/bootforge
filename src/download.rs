use crate::doctor::resolve_command;
use crate::iso::inspect_iso;
use anyhow::{Context, Result, ensure};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use tempfile::{Builder, NamedTempFile};

fn official(url: &str) -> bool {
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
    file: Option<NamedTempFile>,
}

impl Download {
    pub fn start(url: &str) -> Result<Self> {
        ensure!(
            official(url),
            "Paste a direct Microsoft HTTPS .iso download link"
        );
        let file = Builder::new()
            .prefix("Windows-")
            .suffix(".iso")
            .tempfile_in(std::env::current_dir()?)?;
        let child = Command::new(resolve_command("curl"))
            .args([
                "--disable",
                "--globoff",
                "--proto",
                "=https",
                "--fail",
                "--silent",
                "--connect-timeout",
                "30",
                "--speed-limit",
                "1024",
                "--speed-time",
                "90",
                "--url",
                url,
            ])
            .stdin(Stdio::null())
            .stdout(file.as_file().try_clone()?)
            .stderr(Stdio::null())
            .spawn()
            .context("Could not start curl")?;
        Ok(Self {
            child,
            file: Some(file),
        })
    }

    pub fn bytes(&self) -> u64 {
        self.file
            .as_ref()
            .and_then(|f| f.as_file().metadata().ok())
            .map_or(0, |m| m.len())
    }

    pub fn poll(&mut self) -> Result<Option<PathBuf>> {
        let Some(status) = self.child.try_wait()? else {
            return Ok(None);
        };
        ensure!(
            status.success(),
            "Download failed ({status}). Check free space and link expiry."
        );
        let file = self.file.take().context("Download already completed")?;
        file.as_file().sync_all()?;
        ensure!(
            inspect_iso(file.path())?.is_likely_windows_iso(),
            "Download is not a Windows ISO"
        );
        Ok(Some(file.keep()?.1))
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
