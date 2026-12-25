[CmdletBinding()]
param(
    [string]$Only = "",
    [string]$Platform = "windows-x64",
    [string]$BloodExe = "blood",
    [string]$BloodRepo = "https://github.com/anomalyco/blood.git",
    [string]$BloodCommit = "",
    [string]$SourceDir = "",
    [string]$OutDir = "",
    [switch]$AllowVersionMismatch
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$manifestPath = Join-Path $root "blood-tools.lock.json"

if (-not $SourceDir) { $SourceDir = Join-Path $root ".cache\blood-src" }
if (-not $OutDir) { $OutDir = Join-Path $root "target\blood-tools\$Platform" }

if (-not (Test-Path $manifestPath)) {
    throw "No existe el manifiesto: $manifestPath"
}

# Localiza Blood: primero en PATH y, si no, en el caché portable del repo.
$blood = Get-Command $BloodExe -ErrorAction SilentlyContinue
if (-not $blood) {
    $local = Get-ChildItem (Join-Path $root ".cache") -Directory -Filter "blood-*" -ErrorAction SilentlyContinue |
        ForEach-Object { Join-Path $_.FullName "bin\blood.exe" } |
        Where-Object { Test-Path $_ } |
        Select-Object -First 1
    if ($local) {
        $BloodExe = $local
        $blood = Get-Command $BloodExe -ErrorAction SilentlyContinue
    }
}
if (-not $blood) {
    Write-Error "No se encontró el compilador de Blood ('$BloodExe'). Instálalo desde https://github.com/anomalyco/blood/releases o pasa -BloodExe <ruta>."
    exit 1
}

# LLVM/Clang portable del repo (si existe) y std-store junto al compilador.
$llvmRoot = Join-Path $root ".cache\llvm"
if (Test-Path $llvmRoot) {
    Get-ChildItem $llvmRoot -Directory | ForEach-Object {
        $bin = Join-Path $_.FullName "bin"
        if (Test-Path $bin) { $env:PATH = "$bin;$env:PATH" }
    }
}
if (-not $env:BLOOD_STD_STORE) {
    $bloodDir = Split-Path -Parent $blood.Source
    $store = Join-Path (Split-Path -Parent $bloodDir) "share\blood\std-store"
    if (Test-Path $store) { $env:BLOOD_STD_STORE = $store }
}

$manifest = Get-Content -Raw -LiteralPath $manifestPath | ConvertFrom-Json
$target = $manifest.targets.$Platform
if (-not $target) {
    throw "El manifiesto no tiene la plataforma '$Platform'."
}

# El compilador debe coincidir con la versión fijada en el manifiesto.
$bloodVersion = (& $BloodExe --version 2>&1 | Out-String).Trim()
if ($bloodVersion -notmatch [regex]::Escape($manifest.blood_toolchain)) {
    $message = "Blood instalado ('$bloodVersion') no coincide con la versión fijada '$($manifest.blood_toolchain)'. Usa -AllowVersionMismatch para forzar."
    if ($AllowVersionMismatch) { Write-Warning $message } else { throw $message }
}

$names = @()
if ($Only.Trim().Length -gt 0) {
    $names = $Only.Split(",") | ForEach-Object { $_.Trim() } | Where-Object { $_ }
} else {
    $names = @($target.binaries.PSObject.Properties.Name)
}

# Checkout de Blood fijado.
if (-not (Test-Path (Join-Path $SourceDir ".git"))) {
    if (-not (Get-Command git -ErrorAction SilentlyContinue)) {
        throw "Se necesita git para obtener el checkout de Blood en $SourceDir"
    }
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $SourceDir) | Out-Null
    Write-Host "Clonando Blood en $SourceDir…"
    git clone --filter=blob:none $BloodRepo $SourceDir
    if ($LASTEXITCODE -ne 0) { throw "git clone falló" }
}
Push-Location $SourceDir
try {
    $commitToUse = if ($BloodCommit.Trim().Length -gt 0) { $BloodCommit } else { $manifest.blood_commit }
    if ($commitToUse -and $commitToUse.Trim().Length -gt 0) {
        $current = (git rev-parse --short HEAD 2>$null)
        $targetShort = (git rev-parse --short "$commitToUse^{commit}" 2>$null)
        if ($current -ne $targetShort) {
            Write-Host "Fijando Blood en $commitToUse…"
            $previousEap = $ErrorActionPreference
            $ErrorActionPreference = "Continue"
            git fetch origin $commitToUse
            git checkout --detach $commitToUse
            $checkoutExit = $LASTEXITCODE
            $ErrorActionPreference = $previousEap
            if ($checkoutExit -ne 0) { throw "No se pudo hacer checkout de $commitToUse" }
        }
    }
} finally {
    Pop-Location
}

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

$built = 0
foreach ($name in $names) {
    $entry = $target.binaries.$name
    if (-not $entry) {
        Write-Warning "Binario '$name' no está en el manifiesto de $Platform; se omite."
        continue
    }
    if (-not $entry.entry) {
        throw "El binario '$name' no tiene 'entry' en el manifiesto."
    }
    $outputFile = Join-Path $OutDir $entry.file
    Write-Host "Compilando $name ($($entry.entry)) → $outputFile"
    Push-Location $SourceDir
    try {
        & $BloodExe build $entry.entry --release -o $outputFile
        $buildExit = $LASTEXITCODE
    } finally {
        Pop-Location
    }
    if ($buildExit -ne 0) {
        throw "Falló la compilación de $name ($($entry.entry))"
    }
    if (-not (Test-Path $outputFile)) {
        throw "Blood no generó $outputFile"
    }
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $outputFile).Hash.ToLowerInvariant()
    $entry.sha256 = $hash
    $built++
    Write-Host "  sha256: $hash"
}

if ($BloodCommit.Trim().Length -gt 0) {
    $manifest.blood_commit = $BloodCommit
}
$target.generated_at = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
$json = ($manifest | ConvertTo-Json -Depth 12) + "`n"
[System.IO.File]::WriteAllText($manifestPath, $json, (New-Object System.Text.UTF8Encoding($false)))

Write-Host "Listo: $built binario(s) compilado(s) en $OutDir"
