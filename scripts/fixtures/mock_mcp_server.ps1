# Servidor MCP de prueba (JSON-RPC 2.0 por lineas sobre stdio) para tests y smoke.
# Herramientas: eco {texto} y suma {a,b}. Solo ASCII para evitar problemas de codepage.
$ErrorActionPreference = "Stop"
$stdin = [Console]::In
$stdout = [Console]::Out

while ($true) {
    $line = $stdin.ReadLine()
    if ($null -eq $line) { break }
    if (-not $line.Trim()) { continue }
    try { $msg = $line | ConvertFrom-Json } catch { continue }
    if ($null -eq $msg.id) { continue }

    if ($msg.method -eq "initialize") {
        $response = @{
            jsonrpc = "2.0"
            id = $msg.id
            result = @{
                protocolVersion = "2024-11-05"
                capabilities = @{ tools = @{ listChanged = $false } }
                serverInfo = @{ name = "mock-mcp"; version = "0.1.0" }
            }
        }
    } elseif ($msg.method -eq "tools/list") {
        $response = @{
            jsonrpc = "2.0"
            id = $msg.id
            result = @{
                tools = @(
                    @{
                        name = "eco"
                        description = "Devuelve el texto recibido"
                        inputSchema = @{ type = "object"; properties = @{ texto = @{ type = "string" } }; required = @("texto") }
                    },
                    @{
                        name = "suma"
                        description = "Suma dos enteros"
                        inputSchema = @{ type = "object"; properties = @{ a = @{ type = "integer" }; b = @{ type = "integer" } }; required = @("a", "b") }
                    }
                )
            }
        }
    } elseif ($msg.method -eq "tools/call") {
        $name = [string]$msg.params.name
        $arguments = $msg.params.arguments
        $text = $null
        if ($name -eq "eco") {
            $text = "eco-mcp: " + [string]$arguments.texto
        } elseif ($name -eq "suma") {
            $text = [string]([int]$arguments.a + [int]$arguments.b)
        }
        if ($null -eq $text) {
            $response = @{ jsonrpc = "2.0"; id = $msg.id; error = @{ code = -32601; message = "herramienta desconocida: $name" } }
        } else {
            $response = @{ jsonrpc = "2.0"; id = $msg.id; result = @{ content = @(@{ type = "text"; text = $text }); isError = $false } }
        }
    } else {
        $response = @{ jsonrpc = "2.0"; id = $msg.id; error = @{ code = -32601; message = "metodo desconocido: $($msg.method)" } }
    }
    $stdout.WriteLine(($response | ConvertTo-Json -Compress -Depth 12))
    $stdout.Flush()
}
