//! Prints the GPU the Vulkan renderer would use: `cargo run -p divax-vulkan --example device`.
#[cfg(target_os = "linux")]
fn main() {
    match divax_vulkan::Renderer::new() {
        Ok(r) => println!("Vulkan renderer ready on {}", r.device_name()),
        Err(e) => {
            eprintln!("no Vulkan renderer: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("the Vulkan renderer is for Linux");
    std::process::exit(1);
}
