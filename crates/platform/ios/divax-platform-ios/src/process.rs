use std::process::{Child, Command};

pub fn new_process_group(_command: &mut Command) {}
pub fn hide_console(_command: &mut Command) {}
pub fn stop_tree(_child: &Child) {}
