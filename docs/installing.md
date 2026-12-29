# Installing and the Data Folder

## Requirements

- Supported host OS: **Linux / Steam Deck** (x86-64, Vulkan 1.3), **macOS** (Apple Silicon), or **Windows 10/11** (x86-64, Vulkan 1.3).
- Rust **1.88 or newer** and the host C/C++ build tools.
- **Legally owned decrypted game files** (DivaX does not decrypt packages or `eboot.bin`):

```text
<game folder>/
├── sce_sys/
│   └── param.sfo
├── exec/
│   ├── eboot.elf            (or eboot.elf at root)
│   └── modules/*.elf        (optional decrypted modules)
└── ...                      (remaining game assets)
```

## Installing a game

From the launcher UI, open **Install**, choose the decrypted folder, and click **Install**. Each OS installs natively for itself.

From the CLI:

```sh
divaxctl setup
divaxctl install --assets <decrypted-folder>
divaxctl install --assets <decrypted-folder> --install-dir "/path/to/external-disk/DivaX"
```

To rebuild an installed game after modifying runtime crates:

```sh
DIVAX_RUNTIME=/path/to/divax-native divaxctl install --rebuild --game <divax|divaf2nd|divaf>
```

### Install stages

| # | Stage | Description |
|---|---|---|
| 0 | Checking the files | Reads `param.sfo`, locates `eboot.elf`, checks free disk space |
| 1 | Recompiling | Translates ARMv7 Thumb-2 / VFP / NEON functions into sharded Rust crates (`g00` … `g47`) |
| 2 | Building (Rust) | Compiles the generated workspace with `cargo build --release` |
| 3 | Finishing | Places the native binary, writes `install.toml`, records metadata |
| 4 | Shader cache | Pre-warms known shader variants for smooth startup |

## Data folder layout

| Platform | Default Location |
|---|---|
| Linux | `$XDG_DATA_HOME/divax` (`~/.local/share/divax`) |
| macOS | `~/Library/Application Support/DivaX` |
| Windows | `%LOCALAPPDATA%\DivaX` |

Override with `DIVAX_DATA_DIR=<path>` (recommended when keeping builds, caches, and games on an external disk).

```text
<DIVAX_DATA_DIR>/
├── Game/<TitleId>/     app0/, exec/, bin/ (native executable), shaders/, install.toml
├── .build/<TitleId>/   generated Rust workspace (kept for fast rebuilds)
├── Saves/              per-game save data
├── Backups/            automatic save snapshots
├── Toolchain/          toolchain caches and runtime source
├── Logs/               runtime and install logs
└── settings.toml       graphics, controls, and audio settings
```
