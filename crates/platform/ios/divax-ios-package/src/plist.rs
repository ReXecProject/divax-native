//! Minimal Apple `Info.plist` and entitlements XML for iOS 15 through iOS 27.

pub struct Info<'a> {
    pub bundle_id: &'a str,
    pub bundle_name: &'a str,
    pub display_name: &'a str,
    pub executable: &'a str,
    pub version: &'a str,
    pub min_ios: &'a str,
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn info_plist(info: &Info<'_>) -> Vec<u8> {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleDisplayName</key>
	<string>{display}</string>
	<key>CFBundleExecutable</key>
	<string>{exec}</string>
	<key>CFBundleIdentifier</key>
	<string>{id}</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>{name}</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>{ver}</string>
	<key>CFBundleVersion</key>
	<string>1</string>
	<key>CFBundleIconFiles</key>
	<array>
		<string>AppIcon60x60@2x.png</string>
		<string>AppIcon60x60@3x.png</string>
		<string>AppIcon76x76@2x~ipad.png</string>
	</array>
	<key>LSRequiresIPhoneOS</key>
	<true/>
	<key>MinimumOSVersion</key>
	<string>{min_ios}</string>
	<key>UIDeviceFamily</key>
	<array>
		<integer>1</integer>
		<integer>2</integer>
	</array>
	<key>UIRequiredDeviceCapabilities</key>
	<array>
		<string>arm64</string>
		<string>metal</string>
	</array>
	<key>UISupportedInterfaceOrientations</key>
	<array>
		<string>UIInterfaceOrientationLandscapeRight</string>
		<string>UIInterfaceOrientationLandscapeLeft</string>
	</array>
	<key>UISupportedInterfaceOrientations~ipad</key>
	<array>
		<string>UIInterfaceOrientationLandscapeRight</string>
		<string>UIInterfaceOrientationLandscapeLeft</string>
	</array>
	<key>UIRequiresFullScreen</key>
	<true/>
	<key>UIStatusBarHidden</key>
	<true/>
	<key>UILaunchScreen</key>
	<dict/>
	<key>CADisableMinimumFrameDurationOnPhone</key>
	<true/>
	<key>UIFileSharingEnabled</key>
	<true/>
	<key>LSSupportsOpeningDocumentsInPlace</key>
	<true/>
	<key>GCSupportedGameControllers</key>
	<array>
		<dict>
			<key>ProfileName</key>
			<string>ExtendedGamepad</string>
		</dict>
	</array>
	<key>GCSupportsControllerUserInteraction</key>
	<true/>
</dict>
</plist>
"#,
        display = xml_escape(info.display_name),
        exec = xml_escape(info.executable),
        id = xml_escape(info.bundle_id),
        name = xml_escape(info.bundle_name),
        ver = xml_escape(info.version),
        min_ios = xml_escape(info.min_ios),
    )
    .into_bytes()
}

pub fn entitlements_plist(bundle_id: &str) -> Vec<u8> {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>application-identifier</key>
	<string>*</string>
	<key>com.apple.developer.kernel.extended-virtual-addressing</key>
	<true/>
	<key>com.apple.developer.team-identifier</key>
	<string>{id}</string>
</dict>
</plist>
"#,
        id = xml_escape(bundle_id),
    )
    .into_bytes()
}
