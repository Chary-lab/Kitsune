# Servidor LSP de prueba (Content-Length + JSON-RPC 2.0 por stdio) para tests y smoke.
# Soporta initialize, didOpen (publica diagnosticos), hover, definition, shutdown y exit.
$ErrorActionPreference = "Stop"
$stdin = [Console]::OpenStandardInput()
$stdout = [Console]::OpenStandardOutput()

function Write-Lsp($message) {
    $json = $message | ConvertTo-Json -Compress -Depth 12
    $bytes = [System.Text.Encoding]::UTF8.GetBytes($json)
    $header = [System.Text.Encoding]::ASCII.GetBytes("Content-Length: $($bytes.Length)`r`n`r`n")
    $stdout.Write($header, 0, $header.Length)
    $stdout.Write($bytes, 0, $bytes.Length)
    $stdout.Flush()
}

function Read-Header($stream) {
    $list = New-Object System.Collections.Generic.List[byte]
    while ($true) {
        $b = $stream.ReadByte()
        if ($b -lt 0) { return $null }
        $list.Add([byte]$b)
        $n = $list.Count
        if ($n -ge 4 -and $list[$n - 4] -eq 13 -and $list[$n - 3] -eq 10 -and $list[$n - 2] -eq 13 -and $list[$n - 1] -eq 10) { break }
    }
    return ,$list.ToArray()
}

while ($true) {
    $length = 0
    # Read-Header devuelve todo el bloque de cabeceras (hasta la linea vacia).
    $raw = Read-Header $stdin
    if ($null -eq $raw) { exit 0 }
    $headerText = [System.Text.Encoding]::ASCII.GetString($raw)
    foreach ($headerLine in ($headerText -split "`r`n")) {
        if ($headerLine -match '^Content-Length:\s*(\d+)') { $length = [int]$Matches[1] }
    }
    if ($length -le 0) { continue }
    $body = New-Object byte[] $length
    $read = 0
    while ($read -lt $length) {
        $n = $stdin.Read($body, $read, $length - $read)
        if ($n -le 0) { exit 0 }
        $read += $n
    }
    $msg = [System.Text.Encoding]::UTF8.GetString($body) | ConvertFrom-Json

    if ($msg.method -eq "exit") { exit 0 }
    if ($msg.method -eq "shutdown") {
        Write-Lsp @{ jsonrpc = "2.0"; id = $msg.id; result = $null }
        continue
    }
    if ($null -eq $msg.id) {
        if ($msg.method -eq "textDocument/didOpen") {
            $uri = [string]$msg.params.textDocument.uri
            $diag = @{
                range = @{ start = @{ line = 0; character = 0 }; end = @{ line = 0; character = 1 } }
                severity = 2
                message = "mock-lsp: revisa este archivo"
            }
            Write-Lsp @{ jsonrpc = "2.0"; method = "textDocument/publishDiagnostics"; params = @{ uri = $uri; diagnostics = @($diag) } }
        }
        continue
    }
    if ($msg.method -eq "initialize") {
        Write-Lsp @{
            jsonrpc = "2.0"
            id = $msg.id
            result = @{
                capabilities = @{ textDocumentSync = 1; hoverProvider = $true; definitionProvider = $true }
                serverInfo = @{ name = "mock-lsp"; version = "0.1.0" }
            }
        }
        continue
    }
    if ($msg.method -eq "textDocument/hover") {
        $line = [int]$msg.params.position.line
        $char = [int]$msg.params.position.character
        Write-Lsp @{
            jsonrpc = "2.0"
            id = $msg.id
            result = @{ contents = @{ kind = "markdown"; value = "mock-lsp hover en linea $line columna $char" } }
        }
        continue
    }
    if ($msg.method -eq "textDocument/definition") {
        Write-Lsp @{
            jsonrpc = "2.0"
            id = $msg.id
            result = @{
                uri = [string]$msg.params.textDocument.uri
                range = @{ start = @{ line = 0; character = 0 }; end = @{ line = 0; character = 3 } }
            }
        }
        continue
    }
    Write-Lsp @{ jsonrpc = "2.0"; id = $msg.id; error = @{ code = -32601; message = "metodo desconocido: $($msg.method)" } }
}
