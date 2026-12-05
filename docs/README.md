# DivaX Native documentation

DivaX Native turns the PS Vita game *Hatsune Miku: Project DIVA X* (EU, `PCSB01007`) into a
native macOS or Linux program. It does this by static recompilation: it does not emulate the console. This folder explains how it works and how to work on it.

| Document | Read it to learn |
| :--- | :--- |
| [Architecture](architecture.md) | The big picture: the pipeline, the crates, and how translated code meets native code |
| [Recompiler](recompiler.md) | How the game's ARM code becomes Rust, and how that translation is checked |
| [Native runtime](runtime.md) | What replaces the Vita's system libraries, subsystem by subsystem |
| [Graphics, sound and timing](graphics-and-timing.md) | Metal rendering, the shader cache, audio, movies and the frame-rate rules |
| [Installing and the data folder](installing.md) | What the launcher sets up, the install stages, where files live, keys |
| [Linux](linux.md) | The Linux version: Vulkan, ALSA, evdev, the AppImage and how the game is compiled there |
| [Windows](windows.md) | The Windows version's state: Direct3D 12, what is done and what is tested on a Windows PC |
| [Development](development.md) | Building, testing, packaging, debugging switches and scripted runs |
| [History](history.md) | How the project got here, with the key measurements |

New to the project? Read **Architecture** first. Each document is short and stands on its own.

## In one paragraph

The installer decrypts your own game package. It loads the game's program and finds its
roughly 21,000 functions, then writes each one as a Rust function. Those functions are compiled together with
DivaX's native runtime into one Mac program. Where the game would call the Vita's operating system,
the call goes straight to native Rust code instead. That code covers graphics on Metal, sound on Core
Audio, video on VideoToolbox, files, threads, input and save data. There is no emulator and no HLE
dispatch table. A run makes **zero** calls into an emulated system layer.

## Ground rules

- **No game data in the repository.** No game files, firmware or keys are stored here. Keys are read only from
  the user's own `keys.txt`.
- **No patches to game code.** Behaviour changes (for example, the frame-rate rules) are made in the native
  runtime, never by editing the translated game.
- **Fully native.** No emulation layer and no HLE. A system call with no native implementation stops
  the run with an error and is never emulated.
