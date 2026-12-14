param(
    [Parameter(Mandatory = $true)][string]$Bin,
    [string[]]$Args = @()
)
. "$PSScriptRoot\env.ps1"
Push-Location "$PSScriptRoot\..\harness"
try {
    cargo +stable-x86_64-pc-windows-gnu run --release --bin $Bin -- @Args
} finally {
    Pop-Location
}
