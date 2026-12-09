# rexec-vpk

Pack an **unencrypted** PS Vita application folder (an `app0:` mount, or any local folder laid
out like one) into a standard `.vpk` — a plain ZIP with the application tree at its root.

```sh
rexec-vpk <input_dir> <output.vpk>
# on the Vita, with no arguments:
#   app0:  ->  ux0:data/rexec-export.vpk
```

```rust
rexec_vpk::pack_directory_to_vpk(Path::new("app0"), Path::new("ux0:data/game.vpk"))?;
```

## What it does

- Requires `eboot.bin` and `sce_sys/param.sfo`, and checks that `eboot.bin` starts with an
  unencrypted executable header (`\x7fELF` or the console's `SCE\0`); anything else is refused
  before an archive is created.
- Walks the tree recursively in a stable order, keeping `/.` out of names and writing forward
  slashes inside the ZIP, as the format asks.
- Deflates every file except `.cpk` and `.mp4` (already compressed: stored, faster on the Vita).
- Writes folder entries and skips symbolic links. The output may be inside the input folder.

## Dependencies and targets

Pure Rust only: the standard library and the `zip` crate with `default-features = false` and its
`deflate` feature (the `flate2` Rust backend). No Sony keys, no encryption or decryption code, no
external programs, and nothing that needs a C toolchain — it builds for
`armv7-sony-vita-newlibeabihf` as well as for desktop hosts:

```sh
cargo build -p rexec-vpk --release --target armv7-sony-vita-newlibeabihf
```
