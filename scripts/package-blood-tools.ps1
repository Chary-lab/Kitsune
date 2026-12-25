[CmdletBinding()]
param(
    [string]$Platform = "windows-x64",
    [string]$SourceDir = ""
)

# Copia los binarios Blood verificados y el manifiesto a resources/ para el
# instalador y los releases. No modifica el manifiesto (se copia byte a byte).

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
if (-not $SourceDir) { $SourceDir = Join-Path $root "target\blood-tools\$Platform" }
$manifestPath = Join-Path $root "blood-tools.lock.json"
$dest = Join-Path $root "resources\blood-tools\$Platform"

if (-not (Test-Path $manifestPath)) { throw "No existe el manifiesto: $manifestPath" }
if (-not (Test-Path $SourceDir)) { throw "No existe el directorio de binarios: $SourceDir (ejecuta scripts\build-blood-tools.ps1)" }

$manifest = [System.IO.File]::ReadAllText($manifestPath) | ConvertFrom-Json
$target = $manifest.targets.$Platform
if (-not $target) { throw "El manifiesto no tiene la plataforma '$Platform'." }

New-Item -ItemType Directory -Force -Path $dest | Out-Null

$copied = 0
$skipped = @()
foreach ($prop in $target.binaries.PSObject.Properties) {
    $name = $prop.Name
    $entry = $prop.Value
    $src = Join-Path $SourceDir $entry.file
    if (-not (Test-Path $src)) {
        if ($entry.required) { throw "Falta el binario requerido '$name' en $SourceDir" }
        $skipped += $name
        continue
    }
    $expected = if ($entry.sha256) { $entry.sha256.Trim().ToLowerInvariant() } else { "" }
    $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $src).Hash.ToLowerInvariant()
    if ($expected -and $actual -ne $expected) {
        throw "SHA-256 no coincide para $name (esperado $expected, actual $actual)"
    }
    [System.IO.File]::Copy($src, (Join-Path $dest $entry.file), $true)
    $copied++
}
[System.IO.File]::Copy($manifestPath, (Join-Path $dest "blood-tools.lock.json"), $true)

Write-Host "Empaquetados $copied binarios Blood + manifiesto en $dest"
if ($skipped.Count -gt 0) { Write-Host ("Opcionales ausentes: " + ($skipped -join ", ")) }
