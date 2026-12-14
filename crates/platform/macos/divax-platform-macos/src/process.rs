//! macOS process group and child-process lifecycle helpers.

use std::process::{Child, Command};

/// Put `command` into its own process group so `stop_tree` can terminate the whole subtree.
pub fn new_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

/// No-op on Unix (GUI launch has no extra console window).
pub fn hide_console(_command: &mut Command) {}

/// Terminate `child` and its process group.
pub fn stop_tree(child: &Child) {
    let _ = Command::new("kill")
        .args(["-TERM", &format!("-{}", child.id())])
        .status();
}
