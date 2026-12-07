fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/main.slint", config).expect("slint compilation failed");
    // Windows: the installer and the runtime carried inside the launcher (`src/bundle.rs`).
    println!("cargo::rustc-check-cfg=cfg(divax_payload)");
    println!("cargo::rerun-if-env-changed=DIVAX_PAYLOAD");
    println!("cargo::rerun-if-env-changed=DIVAX_PAYLOAD_STAMP");
    if let Ok(payload) = std::env::var("DIVAX_PAYLOAD")
        && std::path::Path::new(&payload).is_file()
    {
        println!("cargo::rustc-cfg=divax_payload");
        println!("cargo::rerun-if-changed={payload}");
    }
    // Windows: the icon Explorer and the taskbar show for the .exe.
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let icon = concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/icon.ico");
        println!("cargo::rerun-if-changed={icon}");
        winresource::WindowsResource::new()
            .set_icon(icon)
            .compile()
            .expect("cannot embed the icon");
    }
}
