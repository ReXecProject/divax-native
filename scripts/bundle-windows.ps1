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
# One shot from a plain PowerShell (no Developer Command Prompt needed): the script finds the
# Visual Studio install itself, imports its environment (vcvars64: INCLUDE/LIB/PATH for cl.exe
# and lib.exe), checks the Rust version, sizes the build parallelism from the physical cores
# and RAM, and uses sccache when it is on PATH. Any step failing stops the build with the
# step's name and the fix.
#
# Needs: Rust (cargo on PATH or in ~/.cargo/bin), the MSVC build tools ("Desktop development
# with C++"), network access the first time (the crates to vendor). Windows 10's own tar.exe
# packs the payload. Optional: sccache on PATH (shared compile cache across rebuilds),
# DIVAX_BUILD_JOBS (override the job count).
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

# --- toolchain discovery -------------------------------------------------------------

# Parallelism: physical cores, capped so each job keeps ~2 GiB of RAM (the installer spawns
# cargo with the same rule). DIVAX_BUILD_JOBS wins outright.
function Get-BuildJobs {
    if ($env:DIVAX_BUILD_JOBS) { return [Math]::Max(1, [int]$env:DIVAX_BUILD_JOBS) }
    $cores = 0
    try { $cores = (Get-CimInstance Win32_Processor | Measure-Object -Property NumberOfCores -Sum).Sum } catch { }
    if (-not $cores) { $cores = [Environment]::ProcessorCount }
    $jobs = [int]$cores
    try {
        $ramGiB = (Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory / 1GB
        $byRam = [Math]::Max(1, [Math]::Floor($ramGiB / 2))
        if ($byRam -lt $jobs) { $jobs = [int]$byRam }
    } catch { }
    return [Math]::Max(1, $jobs)
}

function Find-VsInstall {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path $vswhere) {
        $found = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86_64 -property installationPath 2>$null
        if ($found -and (Test-Path (Join-Path $found 'VC\Auxiliary\Build\vcvars64.bat'))) { return $found.Trim() }
        $found = & $vswhere -latest -products * -property installationPath 2>$null
        if ($found -and (Test-Path (Join-Path $found 'VC\Auxiliary\Build\vcvars64.bat'))) { return $found.Trim() }
    }
    foreach ($candidate in @(
        (Join-Path $env:ProgramFiles 'Microsoft Visual Studio\2022\Community'),
        (Join-Path $env:ProgramFiles 'Microsoft Visual Studio\2022\Professional'),
        (Join-Path $env:ProgramFiles 'Microsoft Visual Studio\2022\Enterprise'),
        (Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\2022\BuildTools'))) {
        if (Test-Path (Join-Path $candidate 'VC\Auxiliary\Build\vcvars64.bat')) { return $candidate }
    }
    return $null
}

# Import the VS environment (INCLUDE/LIB/PATH/VCINSTALLDIR) into this process, so cl.exe and
# lib.exe work from a plain PowerShell. Without it cc-rs finds a bare cl.exe with no headers
# and the C build steps fail in ways that say nothing about the real cause. No-op when a
# Developer PowerShell already set the environment up.
function Enter-VsEnvironment {
    if ($env:INCLUDE -and (Get-Command cl -ErrorAction SilentlyContinue)) { return }
    $vs = Find-VsInstall
    if (-not $vs) {
        throw "Visual Studio C++ build tools not found. Install the free 'Build Tools for Visual Studio' with the 'Desktop development with C++' workload, then run this script again."
    }
    $vcvars = Join-Path $vs 'VC\Auxiliary\Build\vcvars64.bat'
    Say "VS environment ($vs)"
    $tmp = Join-Path $env:TEMP "divax-vcvars-$PID.cmd"
    "@echo off`r`n`"$vcvars`" >nul`r`nset" | Set-Content -Encoding Ascii $tmp
    try { $lines = & $env:ComSpec /c $tmp } finally { Remove-Item $tmp -ErrorAction SilentlyContinue }
    foreach ($line in $lines) {
        $i = $line.IndexOf('=')
        if ($i -gt 0) { [Environment]::SetEnvironmentVariable($line.Substring(0, $i), $line.Substring($i + 1), 'Process') }
    }
}

# Point cc-rs at clang-cl when one is around (VS ships one under VC\Tools\Llvm): its driver
# accepts the GNU-style assembly files some crates feed the C compiler, where cl.exe cannot.
function Find-ClangCl {
    $onPath = Get-Command clang-cl -ErrorAction SilentlyContinue
    if ($onPath) { return $onPath.Source }
    $vs = Find-VsInstall
    if ($vs) {
        $bundled = Join-Path $vs 'VC\Tools\Llvm\x64\bin\clang-cl.exe'
        if (Test-Path $bundled) { return $bundled }
    }
    return $null
}

function Test-RustToolchain {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        throw "cargo not found. Install Rust from https://rustup.rs (or put ~/.cargo/bin on PATH), then run this script again."
    }
    $line = & rustc --version 2>$null
    if ($line -match 'rustc (\d+)\.(\d+)') {
        $major = [int]$Matches[1]; $minor = [int]$Matches[2]
        if ($major -lt 1 -or ($major -eq 1 -and $minor -lt 88)) {
            throw "Rust $major.$minor is too old (1.88 or newer needed): run 'rustup update stable'."
        }
        Say "Rust $major.$minor"
    }
}

# --- build steps ---------------------------------------------------------------------

function Build-Installer {
    Say 'installer (divaxctl)'
    cargo build --release -j $script:Jobs -p divax-cli; Check 'building divaxctl'
    Copy-Item (Join-Path $targetDir 'release\divaxctl.exe') $stage
}

# The runtime source the installer compiles the game against (everything but the launcher),
# with a lock file of its own and its crates.
function Stage-Runtime {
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
    return $runtime
}

# A stamp from the runtime's own files (not the vendored crates): setup copies it again when it
# changes.
function Write-Stamp($runtime) {
    $files = Get-ChildItem -Recurse -File $runtime | Where-Object { $_.FullName -notlike "$runtime\vendor\*" } |
        Sort-Object FullName
    $sha = [System.Security.Cryptography.SHA256]::Create()
    $text = ($files | ForEach-Object { (Get-FileHash -Algorithm SHA256 $_.FullName).Hash + ' ' + $_.FullName.Substring($runtime.Length) }) -join "`n"
    $hash = ([BitConverter]::ToString($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($text))) -replace '-', '').Substring(0, 12).ToLower()
    $stamp = "DivaX runtime $version ($hash)"
    # Without a byte-order mark: setup compares the text.
    [IO.File]::WriteAllText((Join-Path $runtime 'STAMP'), "$stamp`n")
    [IO.File]::WriteAllText((Join-Path $stage 'share\divax\STAMP'), "$stamp`n")
    return $hash
}

# The payload, packed with Windows' own tar.
function Pack-Payload {
    Say 'payload'
    $payload = Join-Path $out 'payload.tar.gz'
    if (Test-Path $payload) { Remove-Item -Force $payload }
    # Windows' own tar (a tar from Git or MSYS earlier on PATH takes "C:" for a remote host).
    & (Join-Path $env:SystemRoot 'System32\tar.exe') -czf $payload -C $stage .; Check 'tar'
    Say ("payload: {0:N0} MB" -f ((Get-Item $payload).Length / 1MB))
    return $payload
}

# The launcher, with the payload inside.
function Build-Launcher($payload, $hash) {
    Say 'launcher'
    $env:DIVAX_PAYLOAD = $payload
    $env:DIVAX_PAYLOAD_STAMP = "$version-$hash"
    # With LTO an accessibility object is released twice, and the window hangs blank.
    $env:CARGO_PROFILE_RELEASE_LTO = 'off'
    try {
        cargo build --release -j $script:Jobs -p divax-ui; Check 'building the launcher'
    } finally {
        Remove-Item Env:DIVAX_PAYLOAD, Env:DIVAX_PAYLOAD_STAMP, Env:CARGO_PROFILE_RELEASE_LTO -ErrorAction SilentlyContinue
    }
    $exe = Join-Path $out "DivaX-Native-v$version-Windows.exe"
    Copy-Item -Force (Join-Path $targetDir 'release\divax.exe') $exe
    Say ("{0} ({1:N0} MB)" -f $exe, ((Get-Item $exe).Length / 1MB))
}

# --- main ------------------------------------------------------------------------------

Test-RustToolchain
Enter-VsEnvironment
$script:Jobs = Get-BuildJobs
$env:CARGO_BUILD_JOBS = $script:Jobs
Say "build jobs: $($script:Jobs)"
if ((Get-Command sccache -ErrorAction SilentlyContinue) -and -not $env:RUSTC_WRAPPER) {
    $env:RUSTC_WRAPPER = 'sccache'
    Say 'sccache on (shared compile cache)'
}
$clangCl = Find-ClangCl
if ($clangCl) {
    $env:CC_x86_64_pc_windows_msvc = $clangCl
    Say "clang-cl: $clangCl"
}

if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force (Join-Path $stage 'share\divax') | Out-Null

# The C runtime linked into both programs.
$env:RUSTFLAGS = '-C target-feature=+crt-static'
$env:CARGO_TARGET_DIR = $targetDir
try {
    Build-Installer
    $runtime = Stage-Runtime
    $hash = Write-Stamp $runtime
    $payload = Pack-Payload
    Build-Launcher $payload $hash
} finally {
    Remove-Item Env:RUSTFLAGS, Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
}
