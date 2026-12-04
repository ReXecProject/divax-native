# Installing and the data folder

## What the user needs

- A Mac with Apple Silicon.
- Their own *Project DIVA X* EU v1.00 package (`.pkg`), its licence (`work.bin`), and a
  `keys.txt` with their decryption keys.
- An internet connection the first time. The build tools are downloaded once.

## Step 1: components (`divaxctl setup`)

The game is compiled on the user's Mac, so the Mac needs a compiler. When the launcher opens, it
checks four components (`divax_core::toolchain::Status`). If any is missing, it runs
`divaxctl setup` and shows each step's progress on its **Components** card:

| Step | What happens | Needs |
| :--- | :--- | :--- |
| Apple developer tools | Installs the Command Line Tools with `softwareupdate`, behind macOS's own administrator prompt; the password goes to macOS, never to DivaX. If no package is offered, Apple's installer window opens instead. | Admin password |
| Rust toolchain | Uses the Mac's own Rust if it is 1.88 or newer. Otherwise downloads `rustup-init`, checks it against its published SHA-256, and installs Rust into `DivaX/Toolchain`. | Internet |
| DivaX runtime | Copies the runtime source carried by the app (`Contents/Resources/runtime`) into `DivaX/Toolchain/runtime`, whenever its `STAMP` differs. | — |
| Rust packages | `cargo fetch` for the runtime's crates, so installs build offline. | Internet |

The **Install** button stays disabled until all four are ready. **Set up again** reruns the steps.

## Step 2: install (`divaxctl install`)

The user picks the `.pkg` and `work.bin` and presses Install. `divaxctl install` then runs eight
stages and reports progress for each one:

| # | Stage | What it does |
| :--- | :--- | :--- |
| 0 | Checking the package | Reads the package's identity and refuses anything but `PCSB01007` v1.00 |
| 1 | Extracting | Decrypts the PKG layer |
| 2 | Decrypting files | Decrypts the PFS layer and checks every sector's ICV |
| 3 | Decrypting the program | Turns `eboot.bin` and the bundled modules (SELF) into ELF files |
| 4 | Recompiling | Translates the code to Rust (see [Recompiler](recompiler.md)) |
| 5 | Building (Rust) | `cargo build --release --offline` of the generated workspace; the longest stage |
| 6 | Finishing | Writes `install.toml` and cleans up |
| 7 | Shader cache | Pre-compiles the game's Metal pipelines (see [Shader cache](graphics-and-timing.md#shader-cache)) |

The install needs about 11 GB of free space while it runs, and less than 3 GB afterwards.
`divaxctl install --rebuild` repeats stages 4–7 on an installed game. Use it after the runtime
changes.

### Keys

The install form asks only for the package and the licence. The key file is looked up in this
order:

1. `--keys <file or folder>` or `DIVAX_KEYS_FILE`;
2. the file chosen before in the launcher;
3. `keys.txt` in the data folder;
4. a `keys.txt` beside the package or the licence. Its keys are then copied into the data folder.

Keys are read in the layouts they are usually kept in, so a key file found elsewhere works as
it is:

| Layout | Example | Holds |
| :--- | :--- | :--- |
| DivaX `key = value` | `pkg_rev2 = …`, `npdrm_rev0 = …`, `self.0x8.0.0x0.0xffffffffffffffff = key:iv` | All |
| C arrays | Vita3K's `pkg.h`, pkg2zip's `pkg2zip.c`: `pkg_vita_2[] = { 0x.., … }` | Package keys |
| Vita3K key registrations | `sce_utils.cpp`: `register_keys(KeyType::METADATA, SceType::SELF, …)` (retail keys only) | SELF and NPDRM keys |
| sceutils `keys.py` | `SCE_KEYS.register(KeyType.METADATA, SceType.SELF, …)`, named arguments too | SELF and NPDRM keys |
| Key folder | wargio/vitakeys: one 16-byte file per key, `gpkg-key-2`… | Package keys only |

A file that does not hold every key is completed from its own folder, and a Vita3K source file
from the rest of its checkout. Keys from several sources add up: each file chosen in the launcher
(**Add keys…**) or given to `divaxctl keys <file or folder> --save` is added to the data folder's
`keys.txt`, which only its owner can read. `divaxctl keys <file or folder>` alone says which keys
a source holds and what is missing, never the keys themselves.

The install needs package keys for the package's revision, and SELF keys for applications with an
NPDRM key for the game's programs. A key folder such as vitakeys has only package keys, so it
needs a second source.

The keys stay in the user's files. They are never part of the program or the repository.

## The data folder

Everything lives in `~/Library/Application Support/DivaX/`. Set `DIVAX_DATA_DIR` to use another
location.

```
DivaX/
├── Saves/            the game's save data (mounted as savedata0:)
├── Backups/          save backups, one folder per snapshot
├── Game/PCSB01007/
│   ├── app0/         the decrypted game files
│   ├── exec/         eboot.elf and the decrypted modules
│   ├── bin/DivaX.app the native game, as a macOS app (Game Mode)
│   ├── shaders/      the shader cache
│   └── install.toml  what was installed, and when
├── Toolchain/        Rust (if DivaX installed it) and the runtime source
├── Logs/
├── settings.toml     the launcher's settings
├── keys.txt          the user's keys
├── .build/           the generated Rust workspace (hidden)
└── .vita/ux0/        other Vita mount points (hidden)
```

- **Backups.** When the game exits, the launcher copies `Saves/` to a new backup and keeps the
  10 most recent (`settings.toml`, `[saves] keep-recent`). Before a restore, the current saves are
  backed up first, so a restore can itself be undone.
- **Migration.** Older versions used a `DivaXNative/` folder. `Paths::resolve` moves it into
  `DivaX/` once, flattens the save folder (`savedata/app_psp2_r/…` → `Saves/…`), and rewrites the
  paths in the settings.
