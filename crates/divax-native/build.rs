fn main() {
    println!("cargo::rustc-check-cfg=cfg(snd_mixer)");
    println!("cargo:rerun-if-env-changed=DIVAX_SND_MIXER");
    // The mixer sound hooks export guest-address symbols (`#[no_mangle]`); the recompiled
    // guest bodies export the same symbols in direct-PCM mode, and the linker would pick
    // the hooks for the generated crates' direct calls. So the export (and with it the
    // whole mixer-vs-direct choice) is a build-time decision: set DIVAX_SND_MIXER=1 in the
    // environment of *both* the divaxctl build (codegen's replaced set) and the game build
    // to link the mixer instead. See `direct_pcm`.
    if std::env::var("DIVAX_SND_MIXER").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true")) {
        println!("cargo:rustc-cfg=snd_mixer");
    }
}
