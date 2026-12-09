//! `rexec-vpk`: pack an unencrypted Vita application folder into a `.vpk`.
//!
//! Desktop: `rexec-vpk <input_dir> <output.vpk>`.
//! Vita: with no arguments, `app0:` is packed into `ux0:data/rexec-export.vpk`.

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        usage();
        return ExitCode::SUCCESS;
    }
    let Some((src, dst)) = destination(&args) else {
        usage();
        return ExitCode::from(2);
    };
    eprintln!("packing {} into {}", src.display(), dst.display());
    match rexec_vpk::pack_directory_to_vpk(&src, &dst) {
        Ok(()) => {
            eprintln!("wrote {}", dst.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("rexec-vpk: {error}");
            ExitCode::FAILURE
        }
    }
}

fn usage() {
    eprintln!("usage: rexec-vpk <input_dir> <output.vpk>");
}

/// The argument pair, or the Vita defaults when there are no arguments there.
fn destination(args: &[String]) -> Option<(PathBuf, PathBuf)> {
    match args {
        [src, dst] => Some((PathBuf::from(src), PathBuf::from(dst))),
        [] => vita_defaults(),
        _ => None,
    }
}

#[cfg(target_os = "vita")]
fn vita_defaults() -> Option<(PathBuf, PathBuf)> {
    Some((PathBuf::from("app0:"), PathBuf::from("ux0:data/rexec-export.vpk")))
}

#[cfg(not(target_os = "vita"))]
fn vita_defaults() -> Option<(PathBuf, PathBuf)> {
    None
}
