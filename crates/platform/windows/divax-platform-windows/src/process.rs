//! Windows child-process console hiding and process-tree termination.

use std::process::{Child, Command};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// No-op on Windows (`stop_tree` uses `taskkill /T`).
pub fn new_process_group(_command: &mut Command) {}

/// Suppress creating an extra console window when launching a child process from the GUI.
pub fn hide_console(command: &mut Command) {
    #[cfg(not(target_vendor = "uwp"))]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(target_vendor = "uwp")]
    {
        let _ = command;
    }
}

/// Terminate `child` and its entire process tree.
pub fn stop_tree(child: &Child) {
    #[cfg(not(target_vendor = "uwp"))]
    {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &child.id().to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    #[cfg(target_vendor = "uwp")]
    {
        let _ = child;
    }
}
