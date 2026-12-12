//! Stack sampling through gdb's machine interface.
//!
//! The game runs as gdb's inferior (so the kernel's ptrace scope allows the
//! attach), and every interval the inferior is interrupted, every guest
//! thread's top frames are recorded, and it resumes. The output format is one
//! line per thread per sample:
//!
//! ```text
//! thread 5 guest-main: func@0xADDR <- caller@0xADDR <- ...
//! ```
//!
//! Frames whose top symbol is `??` are inside libc (a sleep or a futex wait):
//! those samples say the thread was parked, not computing. [`summarize`]
//! separates the two so the report lists where guest code actually runs.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How a profiling run is paced.
#[derive(Debug, Clone)]
pub struct ProfileOptions {
    /// Interrupt-and-record rounds after the boot wait.
    pub samples: u32,
    /// Time between samples.
    pub interval: Duration,
    /// Time to let the inferior reach its main loop before sampling.
    pub boot_wait: Duration,
}

impl Default for ProfileOptions {
    fn default() -> Self {
        Self {
            samples: 200,
            interval: Duration::from_millis(250),
            boot_wait: Duration::from_secs(12),
        }
    }
}

/// What a sampling run found.
#[derive(Debug, Default)]
pub struct Summary {
    /// Samples taken.
    pub samples: usize,
    /// `guest-main` samples whose top frame was a libc wait (sleeping).
    pub guest_main_sleeping: usize,
    /// Top-of-stack counts over computing `guest-main` samples, hottest first.
    pub guest_main_compute: Vec<(String, usize)>,
}

fn err(message: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Other, message.into())
}

/// One MI session with the inferior: token-tagged commands in, async records
/// consumed as they come.
struct Session {
    child: Child,
    stdin: std::process::ChildStdin,
    lines: mpsc::Receiver<String>,
    token: u64,
}

impl Session {
    fn spawn(cmd: &[String], stderr_path: Option<&std::path::Path>) -> std::io::Result<Self> {
        let mut gdb = Command::new("gdb");
        gdb.args(["-i=mi2", "-q", "--args"]);
        gdb.args(cmd);
        gdb.env("DIVAX_LOG_FPS", "1");
        gdb.env("DIVAX_TRACE_FRAMES", "1");
        gdb.stdin(Stdio::piped()).stdout(Stdio::piped());
        if let Some(path) = stderr_path {
            let file = std::fs::File::create(path)?;
            gdb.stderr(Stdio::from(file.try_clone()?));
        } else {
            gdb.stderr(Stdio::null());
        }
        let mut child = gdb.spawn()?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let _ = tx.send(line.trim_end_matches(['\n', '\r']).to_string());
                    }
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            lines: rx,
            token: 0,
        })
    }

    fn send(&mut self, cmd: &str) -> u64 {
        self.token += 1;
        let _ = writeln!(self.stdin, "{}{}", self.token, cmd);
        let _ = self.stdin.flush();
        self.token
    }

    /// Lines until the result record for `tok` arrives (async records skipped).
    fn wait_result(&mut self, tok: u64, timeout: Duration) -> String {
        let want = format!("{tok}^");
        let deadline = Instant::now() + timeout;
        let mut all = String::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match self.lines.recv_timeout(left) {
                Ok(ln) => {
                    let hit = ln.starts_with(&want);
                    all.push_str(&ln);
                    all.push('\n');
                    if hit {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        all
    }

    fn wait_stopped(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            match self.lines.recv_timeout(left) {
                Ok(ln) => {
                    if ln.starts_with("*stopped") {
                        return true;
                    }
                }
                Err(_) => return false,
            }
        }
    }

    fn cmd(&mut self, cmd: &str, timeout: Duration) -> String {
        let tok = self.send(cmd);
        self.wait_result(tok, timeout)
    }

    fn shutdown(&mut self) {
        let _ = self.cmd("-exec-interrupt", Duration::from_secs(5));
        let _ = self.wait_stopped(Duration::from_secs(5));
        let _ = self.cmd("-gdb-exit", Duration::from_secs(5));
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Extract `{id, name}` pairs from a `-thread-info` result.
fn thread_names(info: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for block in info.split('{').skip(1) {
        let field = |key: &str| -> Option<String> {
            let at = block.find(key)?;
            let rest = &block[at + key.len()..];
            let end = rest.find('"')?;
            Some(rest[..end].to_string())
        };
        if let (Some(id), name) = (field("id=\""), field("name=\"")) {
            out.push((id, name.unwrap_or_default()));
        }
    }
    out
}

/// `(addr, func)` pairs in order from a `-stack-list-frames` result.
fn frames(resp: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for chunk in resp.split("frame={").skip(1) {
        let field = |key: &str| -> Option<String> {
            let at = chunk.find(key)?;
            let rest = &chunk[at + key.len()..];
            let end = rest.find('"')?;
            Some(rest[..end].to_string())
        };
        if let (Some(addr), Some(func)) = (field("addr=\""), field("func=\"")) {
            out.push((addr, func));
        }
    }
    out
}

/// Run `cmd` under gdb and sample guest-thread stacks into `out`.
pub fn profile(
    cmd: &[String],
    opts: &ProfileOptions,
    stderr_path: Option<&std::path::Path>,
    out: &mut dyn Write,
) -> std::io::Result<Summary> {
    let (text, summary) = run(cmd, opts, stderr_path)?;
    out.write_all(text.as_bytes())?;
    Ok(summary)
}

/// Sample like [`profile`] and return `(stacks text, summary)`.
pub fn profile_to_string(
    cmd: &[String],
    opts: &ProfileOptions,
    stderr_path: Option<&std::path::Path>,
) -> std::io::Result<(String, Summary)> {
    run(cmd, opts, stderr_path)
}

fn run(
    cmd: &[String],
    opts: &ProfileOptions,
    stderr_path: Option<&std::path::Path>,
) -> std::io::Result<(String, Summary)> {
    if cmd.is_empty() {
        return Err(err("profile needs a command to run"));
    }
    let mut session = Session::spawn(cmd, stderr_path)?;
    session.cmd("-gdb-set pagination off", Duration::from_secs(5));
    session.send("-exec-run");
    std::thread::sleep(opts.boot_wait);

    let mut text = String::new();
    for s in 0..opts.samples {
        std::thread::sleep(opts.interval);
        session.send("-exec-interrupt");
        if !session.wait_stopped(Duration::from_secs(15)) {
            text.push_str(&format!("=== sample {s}: interrupt timeout ===\n"));
            continue;
        }
        let info = session.cmd("-thread-info", Duration::from_secs(10));
        text.push_str(&format!("=== sample {s} ===\n"));
        for (tid, name) in thread_names(&info) {
            if !name.starts_with("guest") && name != "divax" {
                continue;
            }
            session.cmd(&format!("-thread-select {tid}"), Duration::from_secs(5));
            let resp = session.cmd("-stack-list-frames 0 7", Duration::from_secs(10));
            let rendered: Vec<String> =
                frames(&resp).into_iter().map(|(a, f)| format!("{f}@{a}")).collect();
            text.push_str(&format!("thread {tid} {name}: {}\n", rendered.join(" <- ")));
        }
        session.cmd("-exec-continue", Duration::from_secs(5));
    }
    session.shutdown();
    let summary = summarize_text(&text);
    Ok((text, summary))
}

/// Summarize sampled stacks: guest-main compute hotspots vs. parked samples.
pub fn summarize_text(text: &str) -> Summary {
    let mut summary = Summary::default();
    for line in text.lines() {
        if line.starts_with("=== sample") {
            summary.samples += 1;
            continue;
        }
        if !line.contains("guest-main") {
            continue;
        }
        let Some(rest) = line.split(": ").nth(1) else {
            continue;
        };
        let top = rest.split(" <- ").next().unwrap_or("");
        let func = top.rsplit('@').nth(1).unwrap_or(top);
        if func == "??" || func.is_empty() {
            summary.guest_main_sleeping += 1;
        } else if let Some(slot) = summary
            .guest_main_compute
            .iter_mut()
            .find(|(f, _)| f == func)
        {
            slot.1 += 1;
        } else {
            summary.guest_main_compute.push((func.to_string(), 1));
        }
    }
    summary
        .guest_main_compute
        .sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    summary
}
