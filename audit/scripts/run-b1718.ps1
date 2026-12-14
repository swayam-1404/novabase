param(
    [int]$Documents = 1000000,
    [ValidateSet('indexed','unindexed')][string]$Mode = 'indexed'
)
$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
Push-Location -LiteralPath $repo
try {
    . ./audit/scripts/env.ps1
    $env:CARGO_TARGET_DIR = Join-Path $env:TEMP 'nova-b1718'
    cargo build --locked --release -p nova-server --bin nova-server
    if ($LASTEXITCODE) { throw 'Server release build failed' }
    cargo build --locked --release --manifest-path audit/harness/Cargo.toml --bin bench_server
    if ($LASTEXITCODE) { throw 'Audit harness build failed' }
    $output = Join-Path $repo 'audit/results/b1718'
    New-Item -ItemType Directory -Path $output -Force | Out-Null
    $temp = Join-Path $env:TEMP ('nova-b1718-run-' + [guid]::NewGuid())
    New-Item -ItemType Directory -Path $temp | Out-Null
    $env:NOVADB_ADMIN_TOKEN = [Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(32))
    $env:NOVADB_TOKEN = $env:NOVADB_ADMIN_TOKEN
    $server = Join-Path $env:CARGO_TARGET_DIR 'release/nova-server.exe'
    $harness = Join-Path $env:CARGO_TARGET_DIR 'release/bench_server.exe'
    $stdout = Join-Path $temp 'stdout.log'
    $stderr = Join-Path $temp 'stderr.log'
    $database = Join-Path $temp 'db'
    $p = Start-Process -FilePath $server -ArgumentList @('--listen', '127.0.0.1:0', '--data-dir', ('"' + $database + '"')) -WindowStyle Hidden -PassThru -RedirectStandardOutput $stdout -RedirectStandardError $stderr
    try {
        $address = $null
        for ($attempt = 0; $attempt -lt 120; $attempt++) {
            $line = Get-Content -LiteralPath $stdout -Tail 1
            if ($line -match 'listening on (127\.0\.0\.1:\d+)') { $address = $Matches[1]; break }
            if ($p.HasExited) { throw (Get-Content -LiteralPath $stderr -Raw) }
            Start-Sleep -Milliseconds 50
        }
        if (!$address) { throw 'Benchmark server did not become ready' }
        $arguments = @($address, $Documents, 16)
        if ($Mode -eq 'indexed') { $arguments += 'name,score,age' }
        $result = Join-Path $output "novadb-server-$Documents-$Mode.jsonl"
        $sampleJob = Start-Job -ArgumentList $p.Id -ScriptBlock {
            param($ProcessId)
            while ($process = Get-Process -Id $ProcessId -ErrorAction SilentlyContinue) {
                [pscustomobject]@{timestamp = [DateTimeOffset]::UtcNow.ToString('o'); working_set_bytes = $process.WorkingSet64; private_bytes = $process.PrivateMemorySize64}
                Start-Sleep -Seconds 2
            }
        }
        try {
            & $harness @arguments | Tee-Object -FilePath $result
            if ($LASTEXITCODE) { throw 'Benchmark failed' }
        } finally {
            if (!$p.HasExited) { Stop-Process -Id $p.Id; $p.WaitForExit() }
            $samples = Receive-Job -Job $sampleJob -Wait
            $samples | Select-Object timestamp, working_set_bytes, private_bytes | Export-Csv -NoTypeInformation -LiteralPath (Join-Path $output "novadb-server-$Documents-$Mode-memory.csv")
            if ($samples) {
                [pscustomobject]@{
                    samples = @($samples).Count
                    peak_working_set_mib = [math]::Round(($samples.working_set_bytes | Measure-Object -Maximum).Maximum / 1MB, 1)
                    peak_private_mib = [math]::Round(($samples.private_bytes | Measure-Object -Maximum).Maximum / 1MB, 1)
                } | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $output "novadb-server-$Documents-$Mode-memory.json")
            }
            Remove-Job -Job $sampleJob
        }
    } finally {
        if (!$p.HasExited) { Stop-Process -Id $p.Id }
    }
    Write-Output "Database fixture retained under $database"
} finally {
    Pop-Location
}
