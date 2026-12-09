# Build DivaX Native for Windows (x86-64) as one program: target\windows\DivaX-Native-<version>-Windows.exe
#
# The launcher carries, packed inside its own .exe, everything installing the game needs that
# Microsoft allows to be carried (crates/divax-ui/src/bundle.rs unpacks it on first start):
#
#   divaxctl.exe              the installer
#   share/divax/runtime       the runtime's source, with every crate it uses in vendor/
#   share/divax/STAMP         which runtime this is, so setup knows when its copy is old
#
# Both programs link the C runtime in (no Visual C++ Redistributable needed). What is not
# carried is fetched by the launcher's setup the first time: Rust (rustup, checked against its
# published SHA-256) and Microsoft's C++ build tools (Microsoft's own installer, behind UAC).
# Nothing from the game is included: the app installs it from the user's own PKG.
#
# Needs: Rust (cargo on PATH or in ~/.cargo/bin), the MSVC build tools, network access the first
# time (the crates to vendor). Windows 10's own tar.exe packs the payload.
$ErrorActionPreference = 'Stop'
Set-Location (Join-Path $PSScriptRoot '..')
$root = (Get-Location).Path
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.*)"' | Select-Object -First 1).Matches[0].Groups[1].Value
$out = Join-Path $root 'target\windows'
$stage = Join-Path $out 'payload'
$targetDir = Join-Path $root 'target\windows-build'

function Say($text) { Write-Host "-> $text" -ForegroundColor Cyan }
function Check($what) { if ($LASTEXITCODE -ne 0) { throw "$what failed ($LASTEXITCODE)" } }

if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force (Join-Path $stage 'share\divax') | Out-Null

# The C runtime linked into both programs.
$env:RUSTFLAGS = '-C target-feature=+crt-static'
$env:CARGO_TARGET_DIR = $targetDir

# 1. The installer.
Say 'installer (divaxctl)'
cargo build --release -p divax-cli; Check 'building divaxctl'
Copy-Item (Join-Path $targetDir 'release\divaxctl.exe') $stage

# 2. The runtime source the installer compiles the game against (everything but the launcher),
#    with a lock file of its own and its crates.
Say 'runtime source and its crates'
$runtime = Join-Path $stage 'share\divax\runtime'
New-Item -ItemType Directory -Force (Join-Path $runtime 'crates') | Out-Null
Get-ChildItem crates -Directory | Where-Object Name -ne 'divax-ui' | ForEach-Object {
    $to = Join-Path $runtime "crates\$($_.Name)"
    robocopy $_.FullName $to /E /XD target tests /XF .DS_Store /NFL /NDL /NJH /NJS /NP | Out-Null
    if ($LASTEXITCODE -ge 8) { throw "copying $($_.Name) failed" }
}
robocopy assets (Join-Path $runtime 'assets') /E /NFL /NDL /NJH /NJS /NP | Out-Null
if ($LASTEXITCODE -ge 8) { throw 'copying assets failed' }
(Get-Content Cargo.toml) | Where-Object { $_ -notmatch '"crates/divax-ui",' } |
    Set-Content -Encoding utf8 (Join-Path $runtime 'Cargo.toml')
Copy-Item Cargo.lock $runtime
$manifest = Join-Path $runtime 'Cargo.toml'
cargo update --workspace --offline --quiet --manifest-path $manifest; Check 'cargo update'
cargo vendor --quiet --versioned-dirs --manifest-path $manifest (Join-Path $runtime 'vendor') | Out-Null
Check 'cargo vendor'

# A stamp from the runtime's own files (not the vendored crates): setup copies it again when it
# changes.
$files = Get-ChildItem -Recurse -File $runtime | Where-Object { $_.FullName -notlike "$runtime\vendor\*" } |
    Sort-Object FullName
$sha = [System.Security.Cryptography.SHA256]::Create()
$text = ($files | ForEach-Object { (Get-FileHash -Algorithm SHA256 $_.FullName).Hash + ' ' + $_.FullName.Substring($runtime.Length) }) -join "`n"
$hash = ([BitConverter]::ToString($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($text))) -replace '-', '').Substring(0, 12).ToLower()
$stamp = "DivaX runtime $version ($hash)"
# Without a byte-order mark: setup compares the text.
[IO.File]::WriteAllText((Join-Path $runtime 'STAMP'), "$stamp`n")
[IO.File]::WriteAllText((Join-Path $stage 'share\divax\STAMP'), "$stamp`n")

# 3. The payload, packed with Windows' own tar.
Say 'payload'
$payload = Join-Path $out 'payload.tar.gz'
if (Test-Path $payload) { Remove-Item -Force $payload }
# Windows' own tar (a tar from Git or MSYS earlier on PATH takes "C:" for a remote host).
& (Join-Path $env:SystemRoot 'System32\tar.exe') -czf $payload -C $stage .; Check 'tar'
Say ("payload: {0:N0} MB" -f ((Get-Item $payload).Length / 1MB))

# 4. The launcher, with the payload inside.
Say 'launcher'
$env:DIVAX_PAYLOAD = $payload
$env:DIVAX_PAYLOAD_STAMP = "$version-$hash"
cargo build --release -p divax-ui; Check 'building the launcher'
Remove-Item Env:DIVAX_PAYLOAD, Env:DIVAX_PAYLOAD_STAMP, Env:RUSTFLAGS, Env:CARGO_TARGET_DIR
$exe = Join-Path $out "DivaX-Native-v$version-Windows.exe"
Copy-Item -Force (Join-Path $targetDir 'release\divax.exe') $exe
Say ("{0} ({1:N0} MB)" -f $exe, ((Get-Item $exe).Length / 1MB))
