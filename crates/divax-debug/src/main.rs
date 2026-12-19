//! `divax-debug`: saves in one file, stack profiles, trace reports, and full debug launches.
//!
//! ```text
//! divax-debug save export --game divax [--out FILE.divaxsave] [--backup-index N]
//! divax-debug save inspect FILE.divaxsave
//! divax-debug save import FILE.divaxsave [--game divax]
//! divax-debug save list --game divax
//! divax-debug profile [--samples N] [--interval-s S] [--boot-wait-s S] --out stacks.txt -- <game args...>
//! divax-debug trace [--seconds S] [--verbose] [--validation] [--dump-shaders DIR] [--dump-dir DIR] [--trace-words ADDRS] [--out game.log] -- <game args...>
//! divax-debug debug [--game ID] [--seconds S] [--validation] [--dump-shaders DIR] [--dump-dir DIR] [--trace-words ADDRS] [--out game-debug.log] [-- <game args...>]
//! divax-debug analyze <game.log>
//! ```

use divax_core::game::{self, GameId, Installed, Layout};
use divax_core::{Paths, Settings};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

fn value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn game_of(args: &[String], paths: &Paths) -> Result<GameId, String> {
    match value(args, "--game") {
        Some(raw) => GameId::parse(raw).ok_or_else(|| format!("unknown game '{raw}'")),
        None => {
            let settings = Settings::load(&paths.config).unwrap_or_default();
            Ok(settings.library.selected_game)
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("divax-debug: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let paths = Paths::resolve();
    match args.first().map(String::as_str) {
        Some("save") => save(&paths, &args[1..]),
        Some("profile") => profile(&args[1..]),
        Some("trace") => trace(&args[1..]),
        Some("debug") => debug(&paths, &args[1..]),
        Some("analyze") => analyze(&args[1..]),
        _ => Err(usage()),
    }
}

fn usage() -> String {
    "usage:\n  \
     divax-debug save export --game divax [--out FILE.divaxsave] [--backup-index N]\n  \
     divax-debug save inspect FILE.divaxsave\n  \
     divax-debug save import FILE.divaxsave [--game divax]\n  \
     divax-debug save list --game divax\n  \
     divax-debug profile [--samples N] [--interval-s S] [--boot-wait-s S] --out stacks.txt -- <game args...>\n  \
     divax-debug trace [--seconds S] [--quiet] [--validation] [--dump-shaders DIR] [--dump-dir DIR] [--trace-words ADDRS] [--out game.log] -- <game args...>\n  \
     divax-debug debug [--game ID] [--seconds S] [--quiet] [--validation] [--dump-shaders DIR] [--dump-dir DIR] [--trace-words ADDRS] [--out game-debug.log] [-- <game args...>]\n  \
     divax-debug analyze <game.log>"
        .to_string()
}

fn io_string(e: std::io::Error) -> String {
    e.to_string()
}

fn save(paths: &Paths, args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("export") => {
            let game = game_of(args, paths)?;
            let backup_index = value(args, "--backup-index").and_then(|v| v.parse::<usize>().ok());
            let dest = match value(args, "--out") {
                Some(p) => PathBuf::from(p),
                None => PathBuf::from(format!("{}.divaxsave", game.spec().title_id)),
            };
            let manifest = match backup_index {
                Some(i) => {
                    let backups = game::list_backups_for(paths, game);
                    let backup = backups
                        .get(i)
                        .ok_or_else(|| format!("no backup #{i} for {}", game.spec().title_id))?;
                    divax_debug::save::export_backup(paths, game, backup, &dest).map_err(io_string)?
                }
                None => divax_debug::save::export_saves(paths, game, &dest).map_err(io_string)?,
            };
            println!("{} -> {}", manifest.label(), dest.display());
            Ok(())
        }
        Some("inspect") => {
            let file = args.get(1).ok_or_else(usage)?;
            let manifest = divax_debug::save::inspect(std::path::Path::new(file)).map_err(io_string)?;
            println!("{}", manifest.label());
            for f in &manifest.files {
                println!("  {} ({} bytes)", f.path, f.size);
            }
            Ok(())
        }
        Some("import") => {
            let file = args.get(1).ok_or_else(usage)?;
            let game = match value(args, "--game") {
                Some(raw) => Some(GameId::parse(raw).ok_or("unknown game")?),
                None => None,
            };
            let manifest =
                divax_debug::save::import_into_saves(paths, game, std::path::Path::new(file))
                    .map_err(io_string)?;
            println!("imported {}", manifest.label());
            Ok(())
        }
        Some("list") => {
            let game = game_of(args, paths)?;
            let saves = game::save_dir_for(paths, game);
            println!(
                "{}: saves {} ({:.1} KiB)",
                game.spec().title_id,
                saves.display(),
                game::tree_size(&saves) as f64 / 1024.0
            );
            for (i, b) in game::list_backups_for(paths, game).iter().enumerate() {
                println!("  backup {i}: {}", b.label());
            }
            Ok(())
        }
        _ => Err(usage()),
    }
}

fn split_cmd(args: &[String]) -> Result<Vec<String>, String> {
    let at = args
        .iter()
        .position(|a| a == "--")
        .ok_or_else(|| format!("expected `-- <game args...>`\n{}", usage()))?;
    Ok(args[at + 1..].to_vec())
}

fn opt_split_cmd(args: &[String]) -> Option<Vec<String>> {
    args.iter()
        .position(|a| a == "--")
        .map(|at| args[at + 1..].to_vec())
}

fn profile(args: &[String]) -> Result<(), String> {
    let cmd = split_cmd(args)?;
    let out = value(args, "--out")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("stacks.txt"));
    let opts = divax_debug::profile::ProfileOptions {
        samples: value(args, "--samples").and_then(|v| v.parse().ok()).unwrap_or(200),
        interval: Duration::from_secs_f64(
            value(args, "--interval-s").and_then(|v| v.parse().ok()).unwrap_or(0.25),
        ),
        boot_wait: Duration::from_secs_f64(
            value(args, "--boot-wait-s").and_then(|v| v.parse().ok()).unwrap_or(12.0),
        ),
    };
    let stderr_path = out.with_extension("stderr.log");
    let (text, summary) =
        divax_debug::profile::profile_to_string(&cmd, &opts, Some(&stderr_path)).map_err(io_string)?;
    std::fs::write(&out, &text).map_err(io_string)?;
    println!(
        "{} samples (guest-main parked in {}): compute hotspots:\n{}",
        summary.samples,
        summary.guest_main_sleeping,
        summary
            .guest_main_compute
            .iter()
            .take(12)
            .map(|(f, n)| format!("  {n:4}  {f}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    println!("stacks -> {}", out.display());
    Ok(())
}

fn trace_opts(
    args: &[String],
    default_seconds: Option<u64>,
    default_dump_dir: Option<PathBuf>,
) -> divax_debug::trace::TraceOptions {
    let seconds = value(args, "--seconds")
        .and_then(|v| v.parse::<u64>().ok())
        .or(default_seconds);
    divax_debug::trace::TraceOptions {
        verbose: !has_flag(args, "--quiet"),
        validation: has_flag(args, "--validation"),
        dump_shaders: value(args, "--dump-shaders").map(PathBuf::from),
        dump_dir: value(args, "--dump-dir")
            .map(PathBuf::from)
            .or(default_dump_dir),
        trace_words: value(args, "--trace-words").map(str::to_string),
        seconds,
        cwd: None,
        extra_env: Vec::new(),
    }
}

fn trace(args: &[String]) -> Result<(), String> {
    let cmd = split_cmd(args)?;
    let out = value(args, "--out")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("game-trace.log"));
    let opts = trace_opts(args, Some(60), None);
    let report = divax_debug::trace::trace_with_options(&cmd, &opts, &out).map_err(io_string)?;
    println!("{report}");
    println!("log -> {}", out.display());
    Ok(())
}

fn debug(paths: &Paths, args: &[String]) -> Result<(), String> {
    let stamp = game::now();
    let default_dump = paths.logs.join(format!("dump-{stamp}"));
    let mut opts = trace_opts(args, None, Some(default_dump));
    let out = value(args, "--out")
        .map(PathBuf::from)
        .unwrap_or_else(|| paths.logs.join(format!("debug-{stamp}.log")));

    let cmd = if let Some(custom) = opt_split_cmd(args) {
        custom
    } else {
        let settings = Settings::load(&paths.config).unwrap_or_default();
        let game = match value(args, "--game") {
            Some(raw) => GameId::parse(raw).ok_or_else(|| format!("unknown game '{raw}'"))?,
            None => settings.library.selected_game,
        };
        let layout = if settings.library.install_dir.trim().is_empty() {
            Layout::for_game(paths, game)
        } else {
            Layout::for_game_in(paths, game, std::path::Path::new(&settings.library.install_dir))
        };
        if Installed::load(&layout).is_none() {
            return Err(format!(
                "{} ({}) is not installed at {}",
                game.spec().title,
                game.spec().title_id,
                layout.root.display()
            ));
        }
        opts.cwd = Some(layout.root.clone());
        opts.extra_env.push((
            "DIVAX_SHADER_CACHE_DIR".into(),
            layout.shaders.display().to_string(),
        ));
        vec![
            layout.program().display().to_string(),
            "run".into(),
            "--file".into(),
            layout.eboot().display().to_string(),
            "--app".into(),
            layout.app0.display().to_string(),
            "--modules".into(),
            layout.modules().display().to_string(),
            "--window".into(),
        ]
    };

    eprintln!("divax-debug: starting verbose debug session -> {}", out.display());
    let report = divax_debug::trace::trace_with_options(&cmd, &opts, &out).map_err(io_string)?;
    println!("{report}");
    println!("log -> {}", out.display());
    Ok(())
}

fn analyze(args: &[String]) -> Result<(), String> {
    let file = args.first().ok_or_else(usage)?;
    let report = divax_debug::trace::analyze_file(std::path::Path::new(file)).map_err(io_string)?;
    println!("{report}");
    Ok(())
}
