use crate::types::{TargetArch, Win11Tweaks};

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Generate a Windows Setup `autounattend.xml` supporting both x64 (`amd64`) and ARM64 (`arm64`)
/// images with Rufus-style Windows 11 bypasses and OOBE customizations.
pub fn generate_autounattend_xml(arch: &TargetArch, tweaks: &Win11Tweaks) -> Option<String> {
    if !tweaks.any_enabled() {
        return None;
    }

    let arches = arch.unattend_arches();
    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
    xml.push_str("<unattend xmlns=\"urn:schemas-microsoft-com:unattend\">\n");

    // 1. windowsPE pass: Hardware requirement bypasses (TPM 2.0, Secure Boot, RAM, CPU, Storage)
    if tweaks.bypass_hw_checks {
        xml.push_str("  <settings pass=\"windowsPE\">\n");
        for proc_arch in &arches {
            xml.push_str(&format!(
                "    <component name=\"Microsoft-Windows-Setup\" processorArchitecture=\"{proc_arch}\" publicKeyToken=\"31bf3856ad364e35\" language=\"neutral\" versionScope=\"nonSxS\" xmlns:wcm=\"http://schemas.microsoft.com/WMIConfig/2002/State\">\n"
            ));
            xml.push_str("      <RunSynchronous>\n");
            let cmds = [
                (
                    1,
                    "Bypass TPM 2.0 Check",
                    r"reg add HKLM\SYSTEM\Setup\LabConfig /v BypassTPMCheck /t REG_DWORD /d 1 /f",
                ),
                (
                    2,
                    "Bypass Secure Boot Check",
                    r"reg add HKLM\SYSTEM\Setup\LabConfig /v BypassSecureBootCheck /t REG_DWORD /d 1 /f",
                ),
                (
                    3,
                    "Bypass 4GB RAM Check",
                    r"reg add HKLM\SYSTEM\Setup\LabConfig /v BypassRAMCheck /t REG_DWORD /d 1 /f",
                ),
                (
                    4,
                    "Bypass CPU Check",
                    r"reg add HKLM\SYSTEM\Setup\LabConfig /v BypassCPUCheck /t REG_DWORD /d 1 /f",
                ),
                (
                    5,
                    "Bypass Storage Check",
                    r"reg add HKLM\SYSTEM\Setup\LabConfig /v BypassStorageCheck /t REG_DWORD /d 1 /f",
                ),
            ];
            for (order, desc, path) in cmds {
                xml.push_str("        <RunSynchronousCommand wcm:action=\"add\">\n");
                xml.push_str(&format!("          <Order>{order}</Order>\n"));
                xml.push_str(&format!("          <Description>{desc}</Description>\n"));
                xml.push_str(&format!("          <Path>{path}</Path>\n"));
                xml.push_str("        </RunSynchronousCommand>\n");
            }
            xml.push_str("      </RunSynchronous>\n");
            xml.push_str("    </component>\n");
        }
        xml.push_str("  </settings>\n");
    }

    // 2. specialize pass: BypassNRO & Disable BitLocker automatic encryption
    if tweaks.bypass_nro || tweaks.disable_bitlocker {
        xml.push_str("  <settings pass=\"specialize\">\n");
        for proc_arch in &arches {
            xml.push_str(&format!(
                "    <component name=\"Microsoft-Windows-Deployment\" processorArchitecture=\"{proc_arch}\" publicKeyToken=\"31bf3856ad364e35\" language=\"neutral\" versionScope=\"nonSxS\" xmlns:wcm=\"http://schemas.microsoft.com/WMIConfig/2002/State\">\n"
            ));
            xml.push_str("      <RunSynchronous>\n");
            let mut order = 1;
            if tweaks.bypass_nro {
                xml.push_str("        <RunSynchronousCommand wcm:action=\"add\">\n");
                xml.push_str(&format!("          <Order>{order}</Order>\n"));
                xml.push_str("          <Description>Bypass Microsoft Account Requirement (BypassNRO)</Description>\n");
                xml.push_str(
                    "          <Path>reg add HKLM\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\OOBE /v BypassNRO /t REG_DWORD /d 1 /f</Path>\n",
                );
                xml.push_str("        </RunSynchronousCommand>\n");
                order += 1;
            }
            if tweaks.disable_bitlocker {
                xml.push_str("        <RunSynchronousCommand wcm:action=\"add\">\n");
                xml.push_str(&format!("          <Order>{order}</Order>\n"));
                xml.push_str(
                    "          <Description>Disable BitLocker Automatic Device Encryption</Description>\n",
                );
                xml.push_str(
                    "          <Path>reg add HKLM\\SYSTEM\\CurrentControlSet\\Control\\BitLocker /v PreventDeviceEncryption /t REG_DWORD /d 1 /f</Path>\n",
                );
                xml.push_str("        </RunSynchronousCommand>\n");
            }
            xml.push_str("      </RunSynchronous>\n");
            xml.push_str("    </component>\n");
        }
        xml.push_str("  </settings>\n");
    }

    // 3. oobeSystem pass: Privacy/Telemetry & Local Account
    let clean_user = tweaks
        .local_user
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if tweaks.disable_telemetry || tweaks.bypass_nro || clean_user.is_some() {
        xml.push_str("  <settings pass=\"oobeSystem\">\n");
        for proc_arch in &arches {
            xml.push_str(&format!(
                "    <component name=\"Microsoft-Windows-Shell-Setup\" processorArchitecture=\"{proc_arch}\" publicKeyToken=\"31bf3856ad364e35\" language=\"neutral\" versionScope=\"nonSxS\" xmlns:wcm=\"http://schemas.microsoft.com/WMIConfig/2002/State\">\n"
            ));
            xml.push_str("      <OOBE>\n");
            if tweaks.bypass_nro || clean_user.is_some() {
                xml.push_str("        <HideOnlineAccountScreens>true</HideOnlineAccountScreens>\n");
            }
            if tweaks.disable_telemetry {
                xml.push_str("        <ProtectYourPC>3</ProtectYourPC>\n");
                xml.push_str("        <HideEULAPage>true</HideEULAPage>\n");
                xml.push_str(
                    "        <HideOEMRegistrationScreen>true</HideOEMRegistrationScreen>\n",
                );
            }
            xml.push_str("      </OOBE>\n");

            if let Some(username) = clean_user {
                let escaped = xml_escape(username);
                xml.push_str("      <UserAccounts>\n");
                xml.push_str("        <LocalAccounts>\n");
                xml.push_str("          <LocalAccount wcm:action=\"add\">\n");
                xml.push_str(&format!("            <Name>{escaped}</Name>\n"));
                xml.push_str(&format!(
                    "            <DisplayName>{escaped}</DisplayName>\n"
                ));
                xml.push_str("            <Group>Administrators</Group>\n");
                xml.push_str("            <Password>\n");
                xml.push_str("              <Value></Value>\n");
                xml.push_str("              <PlainText>true</PlainText>\n");
                xml.push_str("            </Password>\n");
                xml.push_str("          </LocalAccount>\n");
                xml.push_str("        </LocalAccounts>\n");
                xml.push_str("      </UserAccounts>\n");
            }

            xml.push_str("    </component>\n");
        }
        xml.push_str("  </settings>\n");
    }

    xml.push_str("</unattend>\n");
    Some(xml)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_arm64_unattend_generation() {
        let tweaks = Win11Tweaks {
            bypass_hw_checks: true,
            bypass_nro: true,
            disable_bitlocker: true,
            disable_telemetry: true,
            local_user: Some("Alex & <Admin>".to_string()),
        };
        let xml = generate_autounattend_xml(&TargetArch::Arm64, &tweaks).unwrap();
        assert!(xml.contains("processorArchitecture=\"arm64\""));
        assert!(!xml.contains("processorArchitecture=\"amd64\""));
        assert!(xml.contains("BypassTPMCheck"));
        assert!(xml.contains("BypassNRO"));
        assert!(xml.contains("PreventDeviceEncryption"));
        assert!(xml.contains("<ProtectYourPC>3</ProtectYourPC>"));
        assert!(xml.contains("<Name>Alex &amp; &lt;Admin&gt;</Name>"));
    }

    #[test]
    fn test_multiarch_unattend_generation() {
        let tweaks = Win11Tweaks {
            bypass_hw_checks: true,
            ..Default::default()
        };
        let arch = TargetArch::MultiArch(vec![TargetArch::X64, TargetArch::Arm64]);
        let xml = generate_autounattend_xml(&arch, &tweaks).unwrap();
        assert!(xml.contains("processorArchitecture=\"amd64\""));
        assert!(xml.contains("processorArchitecture=\"arm64\""));
    }

    #[test]
    fn test_empty_tweaks_returns_none() {
        assert!(generate_autounattend_xml(&TargetArch::X64, &Win11Tweaks::default()).is_none());
    }
}
