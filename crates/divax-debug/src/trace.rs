//! Trace runs: launch the game with the built-in diagnostics on, let it play
//! for a while, then read its log back into the few numbers that matter —
//! guest frame gaps (the game handing frames over late), host draw spikes
//! (the renderer itself taking long), swapchain waits, and slow file reads.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::Duration;

/// What one traced run looked like, in one place.
#[derive(Debug, Default, Clone)]
pub struct TraceReport {
    /// `[frames]` lines parsed.
    pub frames: usize,
    /// Guest handovers more than 25 ms apart, and the worst of them.
    pub guest_gaps_over_25ms: usize,
    pub guest_gap_max_ms: f64,
    /// Host draws over one frame budget (16.7 ms), and the worst.
    pub drawn_over_budget: usize,
    pub drawn_max_ms: f64,
    /// `[window] hitch:` lines.
    pub hitches: usize,
    /// `[io] slow read` lines (>8 ms), and the worst.
    pub slow_reads: usize,
    pub slow_read_max_ms: f64,
}

impl std::fmt::Display for TraceReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} frames · guest gaps >25ms: {} (max {:.1} ms) · host draws >16.7ms: {} (max {:.1} ms) \
             · hitches: {} · slow reads: {} (max {:.1} ms)",
            self.frames,
            self.guest_gaps_over_25ms,
            self.guest_gap_max_ms,
            self.drawn_over_budget,
            self.drawn_max_ms,
            self.hitches,
            self.slow_reads,
            self.slow_read_max_ms,
        )
    }
}

/// The float right after `marker` in `line` (`every 16.7 ms` → 16.7).
fn f64_after(line: &str, marker: &str) -> Option<f64> {
    let at = line.find(marker)? + marker.len();
    let text: String = line[at..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    text.parse().ok()
}

/// Parse one game log's trace lines into a report.
pub fn analyze_log(text: &str) -> TraceReport {
    let mut report = TraceReport::default();
    for line in text.lines() {
        if line.contains("[window] hitch:") {
            report.hitches += 1;
        } else if line.contains("[io] slow read") {
            report.slow_reads += 1;
            // Format: "[io] slow read <path> <KiB> KiB at <offset>: <ms> ms (<thread>)"
            if let Some(at) = line.rfind(": ") {
                if let Some(ms) = line[at + 2..].split_whitespace().next().and_then(|s| s.parse::<f64>().ok()) {
                    report.slow_read_max_ms = report.slow_read_max_ms.max(ms);
                }
            }
        } else if line.contains("[frames]") {
            report.frames += 1;
            if let Some(every) = f64_after(line, "every ") {
                if every > 25.0 {
                    report.guest_gaps_over_25ms += 1;
                }
                report.guest_gap_max_ms = report.guest_gap_max_ms.max(every);
            }
            if let Some(drawn) = f64_after(line, "drawn ") {
                if drawn > 16.7 {
                    report.drawn_over_budget += 1;
                }
                report.drawn_max_ms = report.drawn_max_ms.max(drawn);
            }
        }
    }
    report
}

/// Run `cmd` with the trace diagnostics on for `seconds`, writing its output
/// to `log_path`, then analyze the log. The game is killed at the deadline
/// (it runs until quit otherwise); a clean exit earlier is fine too.
pub fn trace(
    cmd: &[String],
    seconds: u64,
    log_path: &std::path::Path,
) -> std::io::Result<TraceReport> {
    if cmd.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "trace needs a command to run",
        ));
    }
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let log = std::fs::File::create(log_path)?;
    let mut child = Command::new(&cmd[0])
        .args(&cmd[1..])
        .env("DIVAX_TRACE_FRAMES", "1")
        .env("DIVAX_LOG_FPS", "1")
        .env("DIVAX_TRACE_IO", "1")
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .spawn()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(seconds.max(1));
    loop {
        match child.try_wait()? {
            Some(_) => break,
            None if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(250));
            }
            None => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }
    let mut text = String::new();
    std::fs::File::open(log_path)?.read_to_string(&mut text)?;
    Ok(analyze_log(&text))
}

/// Write `report`'s one-line summary (for callers holding the log text).
pub fn summarize_log(text: &str) -> String {
    analyze_log(text).to_string()
}
