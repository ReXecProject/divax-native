//! Generates `AppxManifest.xml` for Xbox One UWP `.msix` packages.

use crate::{DEFAULT_PUBLISHER, DISPLAY_NAME, EXECUTABLE_NAME, THEME_BG_HEX};

/// Identity and display metadata written into `AppxManifest.xml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestSpec {
    /// Package Identity Name (alphanumeric, dots, hyphens; max 50 chars).
    pub identity_name: String,
    /// X.509 certificate subject, e.g. `CN=DivaX Native`.
    pub publisher: String,
    /// Four-part MSIX version (`Major.Minor.Build.Revision`).
    pub version: String,
    /// Display title shown in Xbox Dev Home / My Games & Apps.
    pub display_name: String,
    /// Description shown in package details.
    pub description: String,
    /// Entry-point executable in the package root.
    pub executable: String,
}

impl ManifestSpec {
    /// Default Xbox One UWP manifest for a supported DivaX title (e.g. `PCSB01007`, `"Project DIVA X"`).
    pub fn for_game(title_id: &str, game_title: &str, crate_version: &str) -> Self {
        Self {
            identity_name: format!("DivaX.Native.{}", sanitize_identity(title_id)),
            publisher: DEFAULT_PUBLISHER.to_string(),
            version: normalize_msix_version(crate_version),
            display_name: format!("{DISPLAY_NAME} - {game_title}"),
            description: format!(
                "{game_title} ({title_id}) native Xbox One UWP build (1080p 60 FPS, Direct3D 12)"
            ),
            executable: EXECUTABLE_NAME.to_string(),
        }
    }

    /// Render a valid UTF-8 `AppxManifest.xml` for `makeappx.exe`.
    pub fn render_xml(&self) -> String {
        let id = xml_escape(&self.identity_name);
        let pub_id = xml_escape(&self.publisher);
        let ver = xml_escape(&self.version);
        let display = xml_escape(&self.display_name);
        let desc = xml_escape(&self.description);
        let exe = xml_escape(&self.executable);
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<Package
  xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"
  xmlns:uap="http://schemas.microsoft.com/appx/manifest/uap/windows10"
  IgnorableNamespaces="uap">
  <Identity
    Name="{id}"
    Publisher="{pub_id}"
    Version="{ver}"
    ProcessorArchitecture="x64" />
  <Properties>
    <DisplayName>{display}</DisplayName>
    <PublisherDisplayName>{DISPLAY_NAME}</PublisherDisplayName>
    <Logo>Assets\StoreLogo.png</Logo>
  </Properties>
  <Dependencies>
    <TargetDeviceFamily Name="Windows.Universal" MinVersion="10.0.17763.0" MaxVersionTested="10.0.22621.0" />
  </Dependencies>
  <Resources>
    <Resource Language="en-US" />
  </Resources>
  <Applications>
    <Application
      Id="App"
      Executable="{exe}"
      EntryPoint="DivaX.XboxOne.App">
      <uap:VisualElements
        DisplayName="{display}"
        Description="{desc}"
        BackgroundColor="{THEME_BG_HEX}"
        Square150x150Logo="Assets\Square150x150Logo.png"
        Square44x44Logo="Assets\Square44x44Logo.png">
        <uap:DefaultTile Wide310x150Logo="Assets\Wide310x150Logo.png" />
        <uap:SplashScreen Image="Assets\SplashScreen.png" BackgroundColor="{THEME_BG_HEX}" />
      </uap:VisualElements>
    </Application>
  </Applications>
  <Capabilities />
</Package>
"#
        )
    }
}

fn sanitize_identity(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
        .collect();
    if clean.is_empty() {
        "Game".to_string()
    } else {
        clean
    }
}

/// Convert a semver string like `"0.3.0"` into a four-part MSIX version `"0.3.0.0"`.
pub fn normalize_msix_version(ver: &str) -> String {
    let mut parts: Vec<u16> = ver
        .split(['.', '-', '+'])
        .take(4)
        .filter_map(|p| p.parse::<u16>().ok())
        .collect();
    while parts.len() < 4 {
        parts.push(0);
    }
    format!("{}.{}.{}.{}", parts[0], parts[1], parts[2], parts[3])
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_valid_xbox_one_manifest() {
        let spec = ManifestSpec::for_game("PCSB01007", "Project DIVA X", "0.3.0");
        let xml = spec.render_xml();
        assert!(xml.contains("Name=\"DivaX.Native.PCSB01007\""));
        assert!(xml.contains("Publisher=\"CN=DivaX Native\""));
        assert!(xml.contains("Version=\"0.3.0.0\""));
        assert!(xml.contains("ProcessorArchitecture=\"x64\""));
        assert!(xml.contains("Executable=\"divax.exe\""));
        assert!(xml.contains("Windows.Universal"));
        assert!(xml.contains("Assets\\SplashScreen.png"));
    }

    #[test]
    fn normalizes_semver_to_four_parts() {
        assert_eq!(normalize_msix_version("0.3.0"), "0.3.0.0");
        assert_eq!(normalize_msix_version("1.2.3.4"), "1.2.3.4");
        assert_eq!(normalize_msix_version("0.3.1-beta"), "0.3.1.0");
    }
}
