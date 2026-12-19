//! Trace runs: launch the game with the built-in diagnostics on, let it play
//! for a while, then read its log back into the few numbers that matter —
//! guest frame gaps (the game handing frames over late), host draw spikes
//! (the renderer itself taking long), swapchain waits, slow file reads,
//! render pass timings, present gaps, audio/video/sound events, and Vulkan
//! errors/warnings.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Options controlling which diagnostics a trace or debug run turns on.
#[derive(Debug, Clone)]
pub struct TraceOptions {
    /// Enable the full suite of non-destructive built-in trace logs (default: `true`).
    pub verbose: bool,
    /// Enable Vulkan validation layers (`DIVAX_VULKAN_VALIDATION=1`).
    pub validation: bool,
    /// Directory to dump generated WGSL shaders (`DIVAX_DUMP_WGSL`).
    pub dump_shaders: Option<PathBuf>,
    /// Directory to dump captured programs/frames (`DIVAX_DUMP_DIR`).
    pub dump_dir: Option<PathBuf>,
    /// Comma-separated guest addresses to log with `DIVAX_TRACE_CLOCK` (`DIVAX_TRACE_WORDS`).
    pub trace_words: Option<String>,
    /// Stop the game after this many seconds; `None` or `Some(0)` waits until exit.
    pub seconds: Option<u64>,
    /// Working directory for the spawned game process.
    pub cwd: Option<PathBuf>,
    /// Extra environment variables (e.g. `DIVAX_SHADER_CACHE_DIR`).
    pub extra_env: Vec<(String, String)>,
}

impl Default for TraceOptions {
    fn default() -> Self {
        Self {
            verbose: true,
            validation: false,
            dump_shaders: None,
            dump_dir: None,
            trace_words: None,
            seconds: None,
            cwd: None,
            extra_env: Vec::new(),
        }
    }
}

impl TraceOptions {
    /// Preset for interactive full-detail debugging.
    pub fn debug_default() -> Self {
        Self::default()
    }

    /// Environment variables this configuration enables.
    pub fn env_vars(&self) -> Vec<(String, String)> {
        let mut vars: Vec<(String, String)> = vec![
            ("DIVAX_TRACE_FRAMES".into(), "1".into()),
            ("DIVAX_LOG_FPS".into(), "1".into()),
            ("DIVAX_TRACE_IO".into(), "1".into()),
        ];
        if self.verbose {
            for key in [
                "DIVAX_LOG_DRAWS",
                "DIVAX_TEXTURE_STATS",
                "DIVAX_TRACE_PRESENT",
                "DIVAX_TRACE_AUDIO",
                "DIVAX_TRACE_SOUND",
                "DIVAX_TRACE_VIDEO",
                "DIVAX_TRACE_CLOCK",
                "DIVAX_TRACE_TIME",
                "DIVAX_TRACE_REFRESH",
                "DIVAX_YUV_DEBUG",
            ] {
                vars.push((key.into(), "1".into()));
            }
            vars.push(("DIVAX_LOG_PASSES".into(), "all".into()));
        }
        if self.validation {
            vars.push(("DIVAX_VULKAN_VALIDATION".into(), "1".into()));
        }
        if let Some(dir) = &self.dump_shaders {
            vars.push(("DIVAX_DUMP_WGSL".into(), dir.display().to_string()));
        }
        if let Some(dir) = &self.dump_dir {
            vars.push(("DIVAX_DUMP_DIR".into(), dir.display().to_string()));
        }
        if let Some(words) = &self.trace_words {
            vars.push(("DIVAX_TRACE_WORDS".into(), words.clone()));
        }
        vars.extend(self.extra_env.iter().cloned());
        vars
    }
}

/// What one traced run looked like, in one place.
#[derive(Debug, Default, Clone)]
pub struct TraceReport {
    /// Total log lines read.
    pub lines: usize,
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
    /// `[vulkan] passes` lines and the worst reported total pass time.
    pub pass_reports: usize,
    pub pass_total_max_ms: f64,
    /// `[present]` gap samples over 17.5 ms / 25 ms and the worst.
    pub presents: usize,
    pub present_over_17ms: usize,
    pub present_over_25ms: usize,
    pub present_max_ms: f64,
    /// Hitch breakdown by dominant cause.
    pub hitches_wait_image: usize,
    pub hitches_wait_gpu: usize,
    pub hitches_host_cpu: usize,
    pub hitches_guest_gap: usize,
    /// Missing non-patch/non-ext assets reported by `[io] stat ... = missing`.
    pub missing_assets: usize,
    /// Video decode lines reporting `decoded=false`.
    pub video_decode_fail: usize,
    /// `[vulkan]` lines containing error/warning/validation/VUID.
    pub vulkan_issues: usize,
    /// `[native]` lines reporting a thread waiting on a sync object.
    pub native_waits: usize,
    /// Counts for additional diagnostic subsystems.
    pub draw_reports: usize,
    pub texture_reports: usize,
    pub audio_lines: usize,
    pub sound_lines: usize,
    pub video_lines: usize,
    pub yuv_lines: usize,
    pub timing_lines: usize,
    pub gxm_lines: usize,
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
        )?;
        if self.presents > 0
            || self.pass_reports > 0
            || self.vulkan_issues > 0
            || self.native_waits > 0
        {
            write!(
                f,
                "\n  present: {} (>17.5ms: {}, >25ms: {}, max {:.1} ms) · pass reports: {} (max {:.1} ms) \
                 · vulkan issues: {} · native waits: {}",
                self.presents,
                self.present_over_17ms,
                self.present_over_25ms,
                self.present_max_ms,
                self.pass_reports,
                self.pass_total_max_ms,
                self.vulkan_issues,
                self.native_waits,
            )?;
        }
        if self.hitches > 0 {
            write!(
                f,
                "\n  hitches: wait_image={} · wait_gpu={} · host_cpu={} · guest_gap={}",
                self.hitches_wait_image,
                self.hitches_wait_gpu,
                self.hitches_host_cpu,
                self.hitches_guest_gap,
            )?;
        }
        if self.missing_assets > 0 || self.video_decode_fail > 0 {
            write!(
                f,
                "\n  assets/video: missing_assets={} · video_decode_fail={}",
                self.missing_assets,
                self.video_decode_fail,
            )?;
        }
        if self.audio_lines > 0
            || self.sound_lines > 0
            || self.video_lines > 0
            || self.texture_reports > 0
            || self.draw_reports > 0
            || self.timing_lines > 0
        {
            write!(
                f,
                "\n  logs: {} lines · draws: {} · textures: {} · audio: {} · sound: {} · video: {} · yuv: {} · timing: {} · gxm: {}",
                self.lines,
                self.draw_reports,
                self.texture_reports,
                self.audio_lines,
                self.sound_lines,
                self.video_lines,
                self.yuv_lines,
                self.timing_lines,
                self.gxm_lines,
            )?;
        }
        Ok(())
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
        report.lines += 1;
        if line.contains("[window] hitch:") {
            report.hitches += 1;
            let drawn = f64_after(line, "drawn in ").unwrap_or(0.0);
            let gpu = f64_after(line, "of which ").unwrap_or(0.0);
            let image = f64_after(line, "and ").unwrap_or(0.0);
            if image >= 10.0 {
                report.hitches_wait_image += 1;
            } else if gpu >= 10.0 {
                report.hitches_wait_gpu += 1;
            } else if drawn >= 10.0 {
                report.hitches_host_cpu += 1;
            } else {
                report.hitches_guest_gap += 1;
            }
        } else if line.contains("[io] slow read") {
            report.slow_reads += 1;
            // Format: "[io] slow read <path> <KiB> KiB at <offset>: <ms> ms (<thread>)"
            if let Some(at) = line.rfind(": ") {
                if let Some(ms) = line[at + 2..]
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<f64>().ok())
                {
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
        } else if line.contains("[present] ") {
            if let Some(ms) = f64_after(line, "[present] ") {
                // Skip bogus monotonic uptime delta on older logs where s.last was 0.
                if report.presents == 0 && ms > 100_000.0 {
                    continue;
                }
                report.presents += 1;
                if ms > 17.5 {
                    report.present_over_17ms += 1;
                }
                if ms > 25.0 {
                    report.present_over_25ms += 1;
                }
                report.present_max_ms = report.present_max_ms.max(ms);
            }
        } else if line.contains("[vulkan] passes ") {
            report.pass_reports += 1;
            if let Some(ms) = f64_after(line, "[vulkan] passes ") {
                report.pass_total_max_ms = report.pass_total_max_ms.max(ms);
            }
        } else if line.contains("[native]") && line.contains("has waited") {
            report.native_waits += 1;
        } else if line.contains("[texture]") {
            report.texture_reports += 1;
        } else if line.contains("[audio]") {
            report.audio_lines += 1;
        } else if line.contains("[sound]") {
            report.sound_lines += 1;
        } else if line.contains("[video]") {
            report.video_lines += 1;
            if line.contains("decoded=false") {
                report.video_decode_fail += 1;
            }
        } else if line.contains("[io] stat ")
            && line.ends_with("= missing")
            && !line.contains("/rom_patch/")
            && !line.contains("/ext/")
        {
            report.missing_assets += 1;
        } else if line.contains("[yuv]") {
            report.yuv_lines += 1;
        } else if line.contains("[timing]") {
            report.timing_lines += 1;
        } else if line.contains("[gxm]") {
            report.gxm_lines += 1;
        }
        if line.contains("slowest draw") || line.contains("[draw]") {
            report.draw_reports += 1;
        }
        if line.contains("VUID-")
            || line.contains("Validation Error")
            || line.contains("Validation Warning")
            || (line.contains("[vulkan]")
                && (line.contains("error")
                    || line.contains("Error")
                    || line.contains("WARN")
                    || line.contains("failed")))
        {
            report.vulkan_issues += 1;
        }
    }
    report
}

/// Analyze a log file on disk.
pub fn analyze_file(log_path: &Path) -> std::io::Result<TraceReport> {
    let mut text = String::new();
    std::fs::File::open(log_path)?.read_to_string(&mut text)?;
    Ok(analyze_log(&text))
}

/// Run `cmd` with the trace diagnostics on for `seconds`, writing its output
/// to `log_path`, then analyze the log. The game is killed at the deadline
/// (it runs until quit otherwise); a clean exit earlier is fine too.
pub fn trace(
    cmd: &[String],
    seconds: u64,
    log_path: &Path,
) -> std::io::Result<TraceReport> {
    let opts = TraceOptions {
        seconds: Some(seconds.max(1)),
        ..TraceOptions::default()
    };
    trace_with_options(cmd, &opts, log_path)
}

/// Run `cmd` with full control over diagnostic env vars, working directory, and
/// duration. When `opts.seconds` is `None` or `Some(0)`, waits until the game exits.
pub fn trace_with_options(
    cmd: &[String],
    opts: &TraceOptions,
    log_path: &Path,
) -> std::io::Result<TraceReport> {
    if cmd.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "trace needs a command to run",
        ));
    }
    if let Some(parent) = log_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    if let Some(dir) = &opts.dump_shaders {
        std::fs::create_dir_all(dir)?;
    }
    if let Some(dir) = &opts.dump_dir {
        std::fs::create_dir_all(dir)?;
    }
    let mut log = std::fs::File::create(log_path)?;
    let env_vars = opts.env_vars();
    let _ = writeln!(log, "=== divax-debug trace start ===");
    let _ = writeln!(log, "cmd: {}", cmd.join(" "));
    if let Some(cwd) = &opts.cwd {
        let _ = writeln!(log, "cwd: {}", cwd.display());
    }
    for (k, v) in &env_vars {
        let _ = writeln!(log, "env: {k}={v}");
    }
    let _ = writeln!(log, "===============================");
    let _ = log.flush();

    let mut command = Command::new(&cmd[0]);
    command.args(&cmd[1..]);
    if let Some(cwd) = &opts.cwd {
        command.current_dir(cwd);
    }
    for (k, v) in &env_vars {
        command.env(k, v);
    }
    let mut child = command
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .spawn()?;

    let deadline = opts
        .seconds
        .filter(|&s| s > 0)
        .map(|s| std::time::Instant::now() + Duration::from_secs(s));
    loop {
        match child.try_wait()? {
            Some(_) => break,
            None => match deadline {
                Some(dl) if std::time::Instant::now() >= dl => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                _ => std::thread::sleep(Duration::from_millis(250)),
            },
        }
    }
    analyze_file(log_path)
}

/// Write `report`'s one-line summary (for callers holding the log text).
pub fn summarize_log(text: &str) -> String {
    analyze_log(text).to_string()
}
