[CmdletBinding()]
param(
    [string]$Only = "",
    [string]$Platform = "windows-x64",
    [string]$ToolsDir = ""
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$manifestPath = Join-Path $root "blood-tools.lock.json"
if (-not $ToolsDir) { $ToolsDir = Join-Path $root "target\blood-tools\$Platform" }

if (-not (Test-Path $manifestPath)) { throw "No existe el manifiesto: $manifestPath" }
if (-not (Test-Path $ToolsDir)) { throw "No existe el directorio de binarios: $ToolsDir" }

$manifest = Get-Content -Raw -LiteralPath $manifestPath | ConvertFrom-Json
$target = $manifest.targets.$Platform
if (-not $target) { throw "El manifiesto no tiene la plataforma '$Platform'." }

$names = @()
if ($Only.Trim().Length -gt 0) {
    $names = $Only.Split(",") | ForEach-Object { $_.Trim() } | Where-Object { $_ }
} else {
    foreach ($prop in $target.binaries.PSObject.Properties) {
        $entry = $prop.Value
        $file = Join-Path $ToolsDir $entry.file
        if (($entry.sha256 -and $entry.sha256.Trim().Length -gt 0) -or (Test-Path $file)) {
            $names += $prop.Name
        }
    }
    if ($names.Count -eq 0) {
        throw "No hay binarios compilados en $ToolsDir. Ejecuta primero build-blood-tools.ps1."
    }
}

$failures = 0
$ok = 0
foreach ($name in $names) {
    $entry = $target.binaries.$name
    if (-not $entry) {
        Write-Host "FALLO  $name  no está en el manifiesto"
        $failures++
        continue
    }
    $file = Join-Path $ToolsDir $entry.file
    if (-not (Test-Path $file)) {
        Write-Host "FALLO  $name  falta $file"
        $failures++
        continue
    }
    $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $file).Hash.ToLowerInvariant()
    if (-not $entry.sha256 -or $entry.sha256.Trim().Length -eq 0) {
        Write-Host "FALLO  $name  el manifiesto no tiene sha256"
        $failures++
        continue
    }
    if ($actual -ne $entry.sha256.Trim().ToLowerInvariant()) {
        Write-Host "FALLO  $name  hash no coincide (esperado $($entry.sha256), actual $actual)"
        $failures++
        continue
    }
    & $file --version *> $null
    if ($LASTEXITCODE -ne 0) {
        Write-Host "FALLO  $name  '--version' devolvió $LASTEXITCODE"
        $failures++
        continue
    }
    Write-Host "OK     $name  sha256 y --version correctos"
    $ok++
}

Write-Host ""
Write-Host "Resultado: $ok correcto(s), $failures fallo(s)"
if ($failures -gt 0) { exit 1 }
