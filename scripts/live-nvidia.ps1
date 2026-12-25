# Prueba EN VIVO de Kitsune contra NVIDIA NIM (OpenAI-compatible).
# Requiere NVIDIA_API_KEY (o OPENAI_API_KEY + OPENAI_BASE_URL) en el entorno.
# Ignorada por defecto en `cargo test`; este script ejecuta el test live_nvidia.
param(
    [string]$Model = ""
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
if (-not $env:NVIDIA_API_KEY -and -not $env:OPENAI_API_KEY) {
    throw "Define NVIDIA_API_KEY (o OPENAI_API_KEY + OPENAI_BASE_URL) para la prueba en vivo."
}

$savedOpenAiKey = $env:OPENAI_API_KEY
$savedOpenAiBase = $env:OPENAI_BASE_URL
$savedModel = $env:KITSUNE_MODEL
try {
    if ($env:NVIDIA_API_KEY) {
        # El proveedor prefiere OPENAI_API_KEY; para probar NVIDIA lo ocultamos un rato.
        Remove-Item Env:OPENAI_API_KEY -ErrorAction SilentlyContinue
        Remove-Item Env:OPENAI_BASE_URL -ErrorAction SilentlyContinue
    }
    if ($Model) { $env:KITSUNE_MODEL = $Model }
    elseif (-not $env:KITSUNE_MODEL) { $env:KITSUNE_MODEL = "nvidia/nemotron-3.5-lightning-30b-a3b" }

    Push-Location $root
    try {
        cargo test -p kitsune-core --test live_nvidia -- --ignored --nocapture
        if ($LASTEXITCODE -ne 0) { throw "el test en vivo live_nvidia falló" }
        Write-Host "LIVE NVIDIA OK"
    } finally {
        Pop-Location
    }
} finally {
    if ($null -eq $savedOpenAiKey) { Remove-Item Env:OPENAI_API_KEY -ErrorAction SilentlyContinue } else { $env:OPENAI_API_KEY = $savedOpenAiKey }
    if ($null -eq $savedOpenAiBase) { Remove-Item Env:OPENAI_BASE_URL -ErrorAction SilentlyContinue } else { $env:OPENAI_BASE_URL = $savedOpenAiBase }
    if ($null -eq $savedModel) { Remove-Item Env:KITSUNE_MODEL -ErrorAction SilentlyContinue } else { $env:KITSUNE_MODEL = $savedModel }
}
