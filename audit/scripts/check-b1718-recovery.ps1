param([int]$Trials = 5)

$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
Push-Location -LiteralPath $repo
try {
    . ./audit/scripts/env.ps1
    $env:CARGO_TARGET_DIR = Join-Path $env:TEMP 'nova-b1718'
    cargo build --locked --release --manifest-path audit/harness/Cargo.toml --bin persist_probe
    if ($LASTEXITCODE) { throw 'Recovery probe build failed' }
    $probe = Join-Path $env:CARGO_TARGET_DIR 'release/persist_probe.exe'
    $results = for ($trial = 1; $trial -le $Trials; $trial++) {
        $fixture = Join-Path $env:TEMP ('nova-b1718-kill-' + [guid]::NewGuid())
        New-Item -ItemType Directory -Path $fixture | Out-Null
        $database = Join-Path $fixture 'db'
        $stdout = Join-Path $fixture 'commits.log'
        $stderr = Join-Path $fixture 'errors.log'
        & $probe load $database 1 | Out-Null
        if ($LASTEXITCODE) { throw 'Recovery fixture setup failed' }
        $writer = Start-Process -FilePath $probe -ArgumentList @('loop', ('"' + $database + '"')) -WindowStyle Hidden -PassThru -RedirectStandardOutput $stdout -RedirectStandardError $stderr
        try {
            $cutoff = [DateTime]::UtcNow.AddSeconds(15)
            $threshold = 20 + 10 * $trial
            do {
                if ($writer.HasExited) { throw (Get-Content -LiteralPath $stderr -Raw) }
                if ([DateTime]::UtcNow -gt $cutoff) { throw 'Writer failed to reach the kill point' }
                Start-Sleep -Milliseconds 5
                $line = Get-Content -LiteralPath $stdout -Tail 1
            } until ($line -and ($line | ConvertFrom-Json).committed -ge $threshold)
        } finally {
            if (!$writer.HasExited) { Stop-Process -Id $writer.Id }
            $writer.WaitForExit()
        }
        $reported = (Get-Content -LiteralPath $stdout -Tail 1 | ConvertFrom-Json).committed
        $recovered = & $probe open $database | ConvertFrom-Json
        if ($LASTEXITCODE) { throw 'Recovery probe failed to reopen' }
        $leftovers = @(Get-ChildItem -LiteralPath $database | Where-Object {
            $_.Name -notin @('database.lock', 'database.wal')
        }).Count
        if ($recovered.n -lt ($reported + 1) -or $leftovers) { throw 'Post-kill recovery check failed' }
        [pscustomobject]@{
            trial = $trial
            initial = 1
            last_reported_commit = $reported
            recovered = $recovered.n
            unreported = $recovered.n - 1 - $reported
            leftovers = $leftovers
        }
    }
    ConvertTo-Json -InputObject @($results) | Set-Content -LiteralPath audit/results/b1718/process-kill.json
    $results | Format-Table
} finally {
    Pop-Location
}
