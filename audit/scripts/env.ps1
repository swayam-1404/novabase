# Audit environment. Dot-source this from the repository root:
#   . .\audit\scripts\env.ps1
$env:CARGO_TARGET_DIR = 'D:\workspace\novabase\target-gnu-audit'
$env:PATH = 'C:\msys64\mingw64\bin;' + $env:PATH
$env:RUSTUP_TOOLCHAIN = 'stable-x86_64-pc-windows-gnu'
$env:NOVADB_AUDIT = 'D:\workspace\novabase\audit'