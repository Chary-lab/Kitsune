# Smoke local de Kitsune (sin tocar ~/.kitsune real)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$env:KITSUNE_HOME = Join-Path $env:TEMP ("kitsune-smoke-" + [guid]::NewGuid().ToString("N"))
try {
    Push-Location $root
    cargo build --workspace
    if ($LASTEXITCODE -ne 0) { throw "cargo build falló" }
    $cli = Join-Path $root "target\debug\kitsune.exe"
    & $cli --version
    if ($LASTEXITCODE -ne 0) { throw "kitsune --version falló" }
    & $cli doctor | Out-Host
    & $cli tools | Out-Host
    & $cli tool grep '{\"pattern\":\"Kitsune\",\"path\":\"crates/kitsune-core/src\",\"ignore_case\":true,\"max_matches\":3}'
    if ($LASTEXITCODE -ne 0) { throw "kitsune tool grep falló" }
    "hola smoke`n/salir" | & $cli repl
    & $cli sessions | Out-Host
    & $cli memory-add "recuerdo de smoke" | Out-Host
    & $cli memory | Out-Host
    & $cli memory-edit 1 "recuerdo editado de smoke" | Out-Host
    & $cli learn | Out-Host
    & $cli learn --apply | Out-Host
    & $cli pod "revisa el readme" | Out-Host
    & $cli pod "revisa el readme" --run | Select-Object -Last 3
    if ($LASTEXITCODE -ne 0) { throw "kitsune pod --run falló" }
    & $cli diff README.md README.md | Out-Host
    & $cli preview README.md --range 1:2 | Select-Object -Last 3
    & $cli skills | Out-Host
    & $cli mcp | Out-Host
    & $cli lsp | Out-Host
    & $cli tool list_dir '{\"path\":\"crates\",\"depth\":1}' | Out-Host
    & $cli tool process '{\"action\":\"list\"}' | Out-Host
    $bloodBin = Join-Path $root ".cache\blood-0.0.22\bin\blood.exe"
    if (Test-Path $bloodBin) {
        & $cli tool blood_run '{\"file\":\"blood/harness.blood\"}' | Out-Host
        if ($LASTEXITCODE -ne 0) { throw "kitsune tool blood_run falló" }
        & $cli tool blood_test '{\"file\":\"blood/audit.blood\",\"engine\":\"vm\"}' | Out-Host
        if ($LASTEXITCODE -ne 0) { throw "kitsune tool blood_test falló" }
    }
    # MCP y LSP reales con los fixtures de scripts\fixtures (subprocesos PowerShell)
    $extWs = Join-Path $env:KITSUNE_HOME "ws-externo"
    New-Item -ItemType Directory -Force -Path (Join-Path $extWs ".kitsune") | Out-Null
    $fixtures = Join-Path $root "scripts\fixtures"
    $mcpCfg = @{ servers = @(@{ name = "mock"; command = "powershell.exe"; args = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", (Join-Path $fixtures "mock_mcp_server.ps1")) }) } | ConvertTo-Json -Depth 8
    $lspItem = @{ name = "mock"; language = "rust"; command = "powershell.exe"; args = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", (Join-Path $fixtures "mock_lsp_server.ps1")) } | ConvertTo-Json -Depth 8 -Compress
    $utf8 = [System.Text.UTF8Encoding]::new($false)
    [System.IO.File]::WriteAllText((Join-Path $extWs ".kitsune\mcp.json"), $mcpCfg, $utf8)
    [System.IO.File]::WriteAllText((Join-Path $extWs ".kitsune\lsp.json"), ("[" + $lspItem + "]"), $utf8)
    Push-Location $extWs
    try {
        $mcpList = (& $cli mcp list 2>&1 | Out-String)
        if ($LASTEXITCODE -ne 0 -or $mcpList -notmatch "suma") { throw "kitsune mcp list con fixture falló: $mcpList" }
        $suma = (& $cli mcp call mock suma '{\"a\":4,\"b\":6}' 2>&1 | Out-String)
        if ($LASTEXITCODE -ne 0 -or $suma -notmatch '"10"') { throw "kitsune mcp call falló: $suma" }
        $lspList = (& $cli lsp 2>&1 | Out-String)
        if ($LASTEXITCODE -ne 0 -or $lspList -notmatch "listo") { throw "kitsune lsp con fixture falló: $lspList" }
        Write-Host "MCP/LSP fixtures OK"
    } finally { Pop-Location }
    $sessionId = (& $cli sessions | Select-Object -Skip 1 | Select-Object -First 1).Split(" ", [System.StringSplitOptions]::RemoveEmptyEntries)[0]
    $exportPath = Join-Path $env:KITSUNE_HOME "export-smoke.html"
    & $cli export $sessionId --output $exportPath
    if ($LASTEXITCODE -ne 0 -or -not (Test-Path $exportPath)) { throw "kitsune export falló" }
    $handoffWs = Join-Path $env:KITSUNE_HOME "ws-handoff"
    New-Item -ItemType Directory -Force -Path (Join-Path $handoffWs ".kitsune") | Out-Null
    & $cli handoff --session $sessionId --workspace $handoffWs | Out-Host
    $handoffFiles = Get-ChildItem (Join-Path $handoffWs ".kitsune\handoffs") -Filter *.md -ErrorAction SilentlyContinue
    if ($LASTEXITCODE -ne 0 -or -not $handoffFiles) { throw "kitsune handoff falló" }
    Write-Host "SMOKE OK"
} finally {
    Pop-Location
    Remove-Item -Recurse -Force $env:KITSUNE_HOME -ErrorAction SilentlyContinue
    Remove-Item Env:KITSUNE_HOME -ErrorAction SilentlyContinue
}
