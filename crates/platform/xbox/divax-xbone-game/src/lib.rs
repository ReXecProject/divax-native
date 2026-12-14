//! Xbox One UWP (`xbone`) runtime host: runs the recompiled game inside a UWP
//! `CoreApplication` / `CoreWindow` with pure Direct3D 12 (no D3D11), WASAPI
//! (`ActivateAudioInterfaceAsync`), WinRT `Windows.Gaming.Input.Gamepad`, and
//! 1080p @ 60 FPS TV output. Only built for the UWP target; elsewhere the
//! entry point is a no-op so the workspace still builds.

#[cfg(target_vendor = "uwp")]
mod entry;
#[cfg(target_vendor = "uwp")]
pub use entry::main_with_game;

#[cfg(not(target_vendor = "uwp"))]
pub fn main_with_game(
    _game: divax_core::GameId,
    _functions: &'static [(u32, divax_rt::exec::GuestFn)],
) -> std::process::ExitCode {
    std::process::ExitCode::SUCCESS
}
