//! Plays a one-second 440 Hz tone on the sound device: `cargo run -p divax-audio --example tone`.
fn main() {
    let Some(out) = divax_audio::Output::open(48_000, 2) else {
        eprintln!("no sound device");
        std::process::exit(1);
    };
    let mut t = 0f32;
    let start = std::time::Instant::now();
    while start.elapsed().as_secs_f32() < 1.0 {
        let chunk: Vec<i16> = (0..480)
            .flat_map(|_| {
                t += 440.0 / 48_000.0;
                let v = ((t * std::f32::consts::TAU).sin() * 6000.0) as i16;
                [v, v]
            })
            .collect();
        out.push(&chunk);
        out.wait_until_queued(2400, std::time::Duration::from_millis(50));
    }
    println!("cycle {} frames, latency {:.1} ms", out.cycle(), out.latency() * 1000.0);
}
