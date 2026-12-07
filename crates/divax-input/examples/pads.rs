//! Print the connected controllers and what is held on them, ten times a second, for a few
//! seconds (`cargo run -p divax-input --example pads [seconds]`).

fn main() {
    let seconds: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(5);
    let end = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    divax_input::monitor_background();
    while std::time::Instant::now() < end {
        for pad in divax_input::controllers(divax_core::GamepadLayout::Auto) {
            println!(
                "{} ({:?}): {:?} sticks {:?}",
                pad.name,
                pad.kind,
                divax_input::pressed_inputs(&pad.raw, pad.kind),
                divax_input::sticks(&pad.raw, 0.15)
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}
