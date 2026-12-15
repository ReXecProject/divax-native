# Installing and the data folder

## What you need

- A supported host OS: **macOS** (Apple Silicon, 26+), **Windows** (10/11, x86-64), or
  **Linux / Steam Deck** (x86-64, Vulkan 1.3).
- **Your own game files, already decrypted.** DivaX does not decrypt anything and does not accept
  encrypted packages or an encrypted `eboot.bin`. Prepare the folder with the tools you normally
  use; the result must look like the decrypted application mount:

  ```text
  <game folder>/
  ├── sce_sys/
  │   └── param.sfo
  ├── eboot.elf            (or exec/eboot.elf)
  ├── exec/
  │   └── modules/*.elf    (optional decrypted modules)
  └── ...                  (the rest of the game's files)
  ```

  The folder may be the application itself, or contain it under `app0/`. If the launcher reports
  *invalid game files*, the folder is missing `sce_sys` or a decrypted `eboot.elf`.

- First-time internet access for toolchain setup (`rustup`, Microsoft C++ Build Tools, Android NDK,
  or `rust-src` as needed).
- For **Xbox One UWP** packaging: a **Windows PC** with MSVC and the Windows 10/11 SDK
  (`makeappx.exe` and `signtool.exe`).

## Step 1: set up the components

The launcher checks the local toolchain when it starts. You can also run `divaxctl setup`.

| Component | What happens |
| :--- | :--- |
| Native C/C++ build tools | Checks or installs Xcode Command Line Tools (macOS), Visual Studio C++ Build Tools (Windows), or uses the bundled linker and stubs (Linux AppImage). |
| Rust toolchain | Uses system Rust `>= 1.88` or installs a local `rustup` toolchain under `Toolchain/`. |
| DivaX runtime | Copies the runtime source crates into `Toolchain/runtime` when they change. |
| Rust packages | Runs `cargo fetch` (or uses vendored crates in the Linux AppImage) so builds work offline afterwards. |

## Step 2: install a decrypted folder

From the launcher, open **Install**, choose the folder, and press **Install**. On the same page,
**Install location** chooses where the game is stored: the default data folder, any custom folder
(including a folder on an external disk), or one click on a connected disk (**Install on this
disk**). From the command line:

```sh
divaxctl install --assets <decrypted-folder>
divaxctl install --assets <decrypted-folder> --install-dir "/media/your-disk/DivaX"
```

The installer reads `sce_sys/param.sfo` for the title, copies the tree into the chosen install
location (`<install-dir>/<TITLE_ID>`), recompiles the game's code, and builds the native program.
The chosen `--install-dir` is saved in `settings.toml` so the launcher installs there too.

When an external disk is connected, the launcher scans its folders (the conventional `DivaX/`
folder and bounded folders holding `install.toml`) and lists the disk and any games found on it
under **Connected disks** / **Games on connected disks**, each with a direct **Play** button.
Unplugging the disk removes those entries; plugging it back in brings them back without
reinstalling.

| # | Stage | What it does |
| :--- | :--- | :--- |
| 0 | Checking the files | Reads `param.sfo`, finds `eboot.elf`, checks free disk space |
| 1 | Recompiling | Translates ARMv7 Thumb-2 / VFP / NEON functions into Rust crates |
| 2 | Building (Rust) | Compiles the generated workspace with `cargo build --release --offline` |
| 3 | Finishing | Places the native program, writes `install.toml`, and removes build temporaries |
| 4 | Shader cache | Compiles known shader variants for a smooth first start |

Use `divaxctl install --rebuild --game <divax|divaf2nd|divaf>` to recompile and rebuild an
installed game after updating DivaX, without touching the original folder.

## Data folder layout

| Platform | Location |
| :--- | :--- |
| macOS | `~/Library/Application Support/DivaX` |
| Windows | `%LOCALAPPDATA%\DivaX` |
| Linux | `$XDG_DATA_HOME/divax` (`~/.local/share/divax`) |

```text
DivaX/
├── Game/<TitleId>/     app0/, exec/, bin/ (native executable), shaders/, install.toml
├── Saves/              per-game save data
├── Backups/            automatic save snapshots per title
├── Toolchain/          Rust and SDK caches, runtime source
├── Logs/               runtime and install logs
└── settings.toml       graphics, controls, and audio settings
```

## Common problems

| Message | Meaning |
| :--- | :--- |
| *Invalid game files* | The folder has no `sce_sys` or no decrypted `eboot.elf`. |
| *No Rust toolchain* | Run `divaxctl setup` or open the launcher so it can install one. |
| *Not enough disk space* | The installer needs a few GiB free for the generated workspace and build output. |
| The native build failed | Check the last lines of the log in `Logs/`; the Rust error is shown there. |
