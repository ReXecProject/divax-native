//! `divax-debug`: saves in one file, stack profiles and trace reports.
//!
//! ```text
//! divax-debug save export --game divax [--out FILE.divaxsave] [--backup-index N]
//! divax-debug save inspect FILE.divaxsave
//! divax-debug save import FILE.divaxsave [--game divax]
//! divax-debug save list --game divax
//! divax-debug profile [--samples N] [--interval-s S] [--boot-wait-s S] --out stacks.txt -- <game args...>
//! divax-debug trace [--seconds S] [--out game.log] -- <game args...>
//! ```

use divax_core::game::{self, GameId};
use divax_core::Paths;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

fn value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn game_of(args: &[String], paths: &Paths) -> Result<GameId, String> {
    match value(args, "--game") {
        Some(raw) => GameId::parse(raw).ok_or_else(|| format!("unknown game '{raw}'")),
        None => {
            let settings = divax_core::Settings::load(&paths.config).unwrap_or_default();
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
     divax-debug trace [--seconds S] [--out game.log] -- <game args...>"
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

fn trace(args: &[String]) -> Result<(), String> {
    let cmd = split_cmd(args)?;
    let out = value(args, "--out")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("game-trace.log"));
    let seconds: u64 = value(args, "--seconds").and_then(|v| v.parse().ok()).unwrap_or(60);
    let report = divax_debug::trace::trace(&cmd, seconds, &out).map_err(io_string)?;
    println!("{report}");
    println!("log -> {}", out.display());
    Ok(())
}
