# build.ps1 - build sc4-capture (Windows, GNU toolchain)
#
# Why this script exists:
# 1. rustc's windows-gnu target needs `dlltool.exe` on PATH to generate import
#    libraries for `raw-dylib` imports (windows crate >= 0.61, windows-sys >=
#    0.61, btleplug). The toolchain's bundled rust-mingw dlltool fails (it
#    wants an assembler); an external GNU dlltool must be on PATH.
# 2. If an LLVM-MinGW distribution is on PATH, its `x86_64-w64-mingw32-gcc.exe`
#    hijacks rustc's linker lookup and linking fails on `-lgcc_eh` (hit this
#    2026-12-19 with llvm-mingw-20261215-msvcrt). Fix: pin the linker to the
#    toolchain's self-contained rust-mingw gcc via
#    CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER. LLVM-MinGW may stay on PATH:
#    its `gcc` is used by the `cc` crate for C deps (unsafe-libyaml via
#    serde_yaml).
#
# IMPORTANT: use GNU dlltool, NOT llvm-dlltool - llvm-dlltool-produced import
# libs crash the PE loader at process start for the WinRT/api-set import set.
# See AGENTS.md section 5 for the full story + how to rebuild sc4-build-bin.

$ErrorActionPreference = "Stop"
$bin = Join-Path $env:LOCALAPPDATA "sc4-build-bin"
if (-not (Test-Path (Join-Path $bin "dlltool.exe"))) {
    Write-Error "dlltool.exe not found in $bin - see AGENTS.md section 5 to set it up."
}
$env:Path = "$bin;$env:Path"

# Pin the GNU linker to the toolchain's self-contained rust-mingw gcc so an
# LLVM-MinGW on PATH cannot hijack it (see header note 2).
$sysroot = (rustup run stable-x86_64-pc-windows-gnu rustc --print sysroot) | Select-Object -Last 1
$gcc = Join-Path $sysroot "lib\rustlib\x86_64-pc-windows-gnu\bin\self-contained\x86_64-w64-mingw32-gcc.exe"
if (Test-Path $gcc) {
    $env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = $gcc
}

Set-Location $PSScriptRoot
rustup run stable-x86_64-pc-windows-gnu cargo build --release
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
Write-Host ""
Write-Host "OK: $($PSScriptRoot)\target\release\sc4-capture.exe"
