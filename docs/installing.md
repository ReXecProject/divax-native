# Installing and the data folder

## What you need

- A supported host OS: **macOS** (Apple Silicon, 13+), **Windows** (10/11, x86-64), or **Linux / Steam Deck** (x86-64, Vulkan 1.3).
- Your own European v1.00 `.pkg`, matching `work.bin` licence, and your external `keys.txt` for any supported title:
  - *Hatsune Miku: Project DIVA X* (`PCSB01007`)
  - *Hatsune Miku: Project DIVA F 2nd* (`PCSB00554`)
  - *Hatsune Miku: Project DIVA f* (`PCSB00419`)
- First-time internet access for toolchain setup (`rustup` / Microsoft C++ Build Tools / Android NDK / `rust-src` as needed).
- For **Xbox One UWP (`xbone`)** packaging: a **Windows PC** with MSVC and the Windows 10/11 SDK (`makeappx.exe` and `signtool.exe`).

## Step 1: components (`divaxctl setup`)

When the launcher opens, it checks the local toolchain status (`divax_core::toolchain::Status`):

| Step | What happens |
| :--- | :--- |
| Native C/C++ build tools | Checks or installs Xcode Command Line Tools (macOS), Visual Studio C++ Build Tools (Windows), or uses bundled `rust-lld` + glibc stubs (Linux AppImage). |
| Rust toolchain | Uses system Rust `>= 1.88` or installs a local `rustup` toolchain under `Toolchain/`. |
| DivaX runtime | Stages the runtime source crates into `Toolchain/runtime` whenever `STAMP` changes. |
| Rust packages | Runs `cargo fetch` (or uses vendored crates on Linux AppImage) so builds run offline afterwards. |

## Step 2: install (`divaxctl install`)

`divaxctl install` runs eight stages and streams progress to the launcher:

| # | Stage | What it does |
| :--- | :--- | :--- |
| 0 | Checking package | Validates plaintext SFO identity (`PCSB01007`, `PCSB00554`, or `PCSB00419`, EU v1.00), matching `work.bin`, required keys, and free disk space |
| 1 | Extracting PKG | Decrypts the PKG container layer |
| 2 | Decrypting files | Decrypts the PFS layer with the licence `klicensee` and verifies every sector's integrity hash |
| 3 | Decrypting programs | Decrypts `eboot.bin` and bundled guest modules (`.suprx`) into ELF files |
| 4 | Recompiling | Statically translates ARMv7 Thumb-2 / VFP / NEON functions into Rust crates (`divax-analyze`, `divax-codegen`) |
| 5 | Building (Rust) | Compiles the generated workspace with `cargo build --release --offline` |
| 6 | Finishing | Installs the native binary, writes `install.toml`, and removes build temporaries |
| 7 | Shader cache | Pre-compiles known shader variants for smooth startup |

Use `divaxctl install --rebuild --game <divax|divaf2nd|divaf>` to rerun stages 4–7 after updating runtime crates without re-extracting the `.pkg`.

## Keys & clean-room policy

DivaX ships **zero** cryptographic keys. Sony PS Vita `.pkg` (`pkg_rev2`/`3`/`4`), `npdrm_rev0`/`1`, and `self.0x8.*` metadata decryption rely on Sony's hardware keys and **cannot** be derived algorithmically from `.pkg` or `work.bin` without embedding Sony's proprietary key material. To remain strictly clean-room, `keys.txt` is supplied solely by the user on their own machine.

The key lookup order is:

1. `--keys <file>` or `DIVAX_KEYS_FILE`
2. Saved **Choose keys.txt…** path in `settings.toml`
3. `keys.txt` inside the DivaX data folder
4. A `keys.txt` located beside `.pkg` or `work.bin` (merged into the user's data folder `keys.txt`)

Format (`#` starts a comment):

```text
pkg_rev2 = <32 hex digits>
npdrm_rev0 = <32 hex digits>
self.0x8.0.0x0.0xffffffffffffffff = <64 hex digits>:<32 hex digits>
```

Inspect key coverage safely without printing secrets using `divaxctl keys <keys.txt> [--save]`.

## The data folder

Default paths (override with `DIVAX_DATA_DIR`):

- **macOS:** `~/Library/Application Support/DivaX/`
- **Windows:** `%LOCALAPPDATA%\DivaX\`
- **Linux:** `$XDG_DATA_HOME/divax/` (`~/.local/share/divax/`)

```text
DivaX/
├── Saves/                  per-game save data (DivaX/, DivaF2nd/, DivaF/)
├── Backups/                rolling save snapshots per Title ID
├── Game/<TitleId>/
│   ├── app0/               decrypted game assets
│   ├── exec/               eboot.elf and decrypted PRX modules
│   ├── bin/                native game executable (.app on macOS, .exe / ELF elsewhere)
│   ├── shaders/            GXP shader cache and compiled backend caches (DXBC / SPIR-V)
│   └── install.toml        installation metadata
├── Toolchain/              Rust, SDK caches, and staged runtime crates
├── Logs/                   runtime and installer logs
├── keys.txt                user-supplied decryption keys
├── settings.toml           shared graphics, audio, and controller configuration
├── .build/                 generated per-game Rust workspaces (hidden)
└── .vita/ux0/              additional Vita virtual mounts
```

Exiting a game automatically creates a snapshot backup under `Backups/<TitleId>/` (keeping the 10 most recent by default).
