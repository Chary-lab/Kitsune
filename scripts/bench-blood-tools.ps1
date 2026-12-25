[CmdletBinding()]
param(
    [string]$Platform = "windows-x64",
    [int]$Runs = 3,
    [string]$OutFile = ""
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
if (-not $OutFile) { $OutFile = Join-Path $root "benches\baseline.json" }
$toolsDir = Join-Path $root "target\blood-tools\$Platform"
if (-not (Test-Path $toolsDir)) { throw "No hay binarios en $toolsDir; ejecuta build-blood-tools.ps1" }

$cases = @(
    @{ name = "bgrep"; exe = "bgrep.exe"; args = @("-c", "fn", "crates") },
    @{ name = "bfd"; exe = "bfd.exe"; args = @("-e", "rs", "crates") },
    @{ name = "bjq"; exe = "bjq.exe"; args = @("-c", ".name", "blood-tools.lock.json") },
    @{ name = "bdu"; exe = "bdu.exe"; args = @("--json", "--top", "5", "crates") },
    @{ name = "blood-loc"; exe = "blood-loc.exe"; args = @("--json", "crates") },
    @{ name = "bwc"; exe = "bwc.exe"; args = @("-l", "crates\kitsune-core\src\tools.rs") }
)

$results = @()
foreach ($case in $cases) {
    $exe = Join-Path $toolsDir $case.exe
    if (-not (Test-Path $exe)) { continue }
    $times = @()
    for ($i = 0; $i -lt $Runs; $i++) {
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        & $exe @($case.args) *> $null
        $code = $LASTEXITCODE
        $sw.Stop()
        $times += [math]::Round($sw.Elapsed.TotalMilliseconds, 2)
    }
    $sorted = $times | Sort-Object
    $median = $sorted[[int][math]::Floor($sorted.Count / 2)]
    $results += [pscustomobject]@{ tool = $case.name; runs_ms = $times; median_ms = $median; runs = $Runs; exit_code_last = $code }
    Write-Host ("{0,-10} mediana {1,8} ms  ({2})" -f $case.name, $median, ($times -join ", "))
}

$report = [pscustomobject]@{
    schema = 1
    generated_at = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
    platform = $Platform
    notes = "Tiempos de pared de binarios Blood empaquetados; el banco comparativo contra binarios del sistema se añade cuando estén disponibles en PATH."
    results = $results
}
New-Item -ItemType Directory -Force -Path (Split-Path -Parent $OutFile) | Out-Null
$json = ($report | ConvertTo-Json -Depth 8)
[System.IO.File]::WriteAllText($OutFile, $json + "`n", (New-Object System.Text.UTF8Encoding($false)))
Write-Host "Baseline escrito en $OutFile"
