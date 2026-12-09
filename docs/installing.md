# Installing and the data folder

## What you need

- A supported host OS: **macOS** (Apple Silicon, 13+), **Windows** (10/11, x86-64), or
  **Linux / Steam Deck** (x86-64, Vulkan 1.3).
- Your own **decrypted game folder** for any supported title (*Project DIVA X* `PCSB01007`,
  *F 2nd* `PCSB00554`, *f* `PCSB00419`), laid out like the application mount:
  `sce_sys/param.sfo`, `eboot.elf` (or `exec/eboot.elf`), and the asset folders.
- First-time internet access for toolchain setup (`rustup` / Microsoft C++ Build Tools /
  Android NDK / `rust-src` as needed).
- For **Xbox One UWP** packaging: a **Windows PC** with MSVC and the Windows 10/11 SDK
  (`makeappx.exe` and `signtool.exe`).

DivaX does not unpack, decrypt or verify packages, and ships no keys or cryptographic code:
prepare the folder with your own tools, then point the launcher (or `divaxctl`) at it.

## Step 1: components (`divaxctl setup`)

The launcher checks the local toolchain status (`divax_core::toolchain::Status`):

| Step | What happens |
| :--- | :--- |
| Native C/C++ build tools | Checks or installs Xcode Command Line Tools (macOS), Visual Studio C++ Build Tools (Windows), or uses bundled `rust-lld` + glibc stubs (Linux AppImage). |
| Rust toolchain | Uses system Rust `>= 1.88` or installs a local `rustup` toolchain under `Toolchain/`. |
| DivaX runtime | Stages the runtime source crates into `Toolchain/runtime` whenever `STAMP` changes. |
| Rust packages | Runs `cargo fetch` (or uses vendored crates on Linux AppImage) so builds run offline afterwards. |

## Step 2: install from a folder

`divaxctl install --assets <folder>` reads `sce_sys/param.sfo` for the title, copies the tree,
recompiles the game's code and builds the native program. The launcher streams the same stages:

| # | Stage | What it does |
| :--- | :--- | :--- |
| 0 | Checking the folder | Reads `param.sfo`, finds `eboot.elf`, checks free disk space |
| 4 | Recompiling | Statically translates ARMv7 Thumb-2 / VFP / NEON functions into Rust crates (`divax-analyze`, `divax-codegen`) |
| 5 | Building (Rust) | Compiles the generated workspace with `cargo build --release --offline` |
| 6 | Finishing | Installs the native binary, writes `install.toml`, and removes build temporaries |
| 7 | Shader cache | Pre-compiles known shader variants for smooth startup |

The folder may be the application itself or contain it under `app0/`, and the program may sit at
the root (`eboot.elf`) or under `exec/` (`exec/eboot.elf`, `exec/modules/`).

Use `divaxctl install --rebuild --game <divax|divaf2nd|divaf>` to rerun stages 4–7 after updating
runtime crates, without touching the source folder.

## Data folder layout

```text
DivaX/
├── Game/<TitleId>/     app0/, exec/, bin/ (native executable), shaders/, install.toml
├── Saves/              per-game save data
├── Backups/            automatic rolling save snapshots per Title ID
├── Toolchain/          Rust, SDK caches, runtime source
├── Logs/               runtime & install logs
└── settings.toml       shared graphics, controls, and audio settings
```
