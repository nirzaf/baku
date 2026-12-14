# package-smoke.ps1 <extracted-prefix>: bounded smoke test of a FINAL extracted
# release package, using only the shipped binaries/libraries (Windows twin of
# package-smoke.sh). Fresh home/runtime/state under a temp dir, developer
# library overrides removed, at most BAKU_SMOKE_TIMEOUT seconds per step
# (default 600), guaranteed cleanup on exit.
param(
    [Parameter(Mandatory = $true)][string]$Prefix,
    [int]$TimeoutSeconds = $(if ($env:BAKU_SMOKE_TIMEOUT) { [int]$env:BAKU_SMOKE_TIMEOUT } else { 600 })
)
$ErrorActionPreference = 'Stop'

$ba = Join-Path $Prefix 'bin\ba.exe'
if (-not (Test-Path $ba)) { throw "smoke: no executable ba at $ba" }

$tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("baku-smoke-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force $tmp | Out-Null
$env:HOME = Join-Path $tmp 'home'
$env:BAKU_RUNTIME_DIR = Join-Path $tmp 'runtime'
$env:BAKU_STATE_DIR = Join-Path $tmp 'state'
$env:BAKU_CONFIG = Join-Path $tmp 'config.json'
foreach ($name in 'BAKU_EDIT_LIB_DIR','BAKU_LIB_DIR','BAKU_GPU','BAKU_SESSION','BAKU_SOCKET') {
    Remove-Item "env:$name" -ErrorAction SilentlyContinue
}
$env:PATH = "$(Join-Path $Prefix 'bin');$env:SystemRoot\System32"
New-Item -ItemType Directory -Force $env:HOME, $env:BAKU_RUNTIME_DIR, $env:BAKU_STATE_DIR | Out-Null

function ConvertTo-ArgumentString([string[]]$ArgList) {
    ($ArgList | ForEach-Object {
        if ($_ -match '[\s"]') { '"' + ($_ -replace '"', '\"') + '"' } else { $_ }
    }) -join ' '
}

function Invoke-Bounded([string]$Name, [string[]]$ArgList, [int]$Secs = $TimeoutSeconds) {
    $psi = [System.Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = $ba
    $psi.Arguments = ConvertTo-ArgumentString $ArgList
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $proc = [System.Diagnostics.Process]::Start($psi)
    $stdoutTask = $proc.StandardOutput.ReadToEndAsync()
    $stderrTask = $proc.StandardError.ReadToEndAsync()
    if (-not $proc.WaitForExit($Secs * 1000)) {
        & taskkill.exe /PID $proc.Id /T /F 2>$null | Out-Null
        throw "smoke: step $Name timed out after ${Secs}s"
    }
    $stdout = $stdoutTask.Result
    if ($proc.ExitCode -ne 0) {
        throw "smoke: step $Name failed (exit $($proc.ExitCode))`n$stdout`n$($stderrTask.Result)"
    }
    Write-Host "smoke: $Name"
    return $stdout
}

try {
    Invoke-Bounded 'version' @('--version') | Out-Null
    $doctor = Invoke-Bounded 'doctor' @('doctor', '--json')
    if ($doctor -notmatch '"protocol_version"') { throw 'smoke: doctor report lacks protocol_version' }

    Invoke-Bounded 'reset' @('--session','smoke','session.reset','--json','{"width":64,"height":64,"samples":1}') | Out-Null
    Invoke-Bounded 'script' @('--session','smoke','script.run','--json','{"code":"const s = await ba.scene.inspect({}); return s.objects.length;"}') | Out-Null
    $scene = Join-Path $tmp 'scene.blend'
    Invoke-Bounded 'save' @('--session','smoke','session.save','--json',("{`"path`":`"$scene`"}")) | Out-Null
    if (-not (Test-Path $scene) -or (Get-Item $scene).Length -eq 0) { throw 'smoke: saved scene missing or empty' }

    $reopen = Invoke-Bounded 'reopen' @('--session','smoke','session.open','--json',("{`"path`":`"$scene`"}"))
    if ($reopen -notmatch 'object_count') { throw 'smoke: reopen did not report objects' }

    $png = Join-Path $tmp 'out.png'
    Invoke-Bounded 'render' @('--session','smoke','render.frame','--json',("{`"path`":`"$png`",`"preset`":`"eevee_fast`",`"width`":64,`"height`":64}")) | Out-Null
    if (-not (Test-Path $png) -or (Get-Item $png).Length -eq 0) { throw 'smoke: rendered PNG missing or empty' }
    $bytes = [System.IO.File]::ReadAllBytes($png)
    if ($bytes.Length -lt 24 -or $bytes[0] -ne 0x89) { throw 'smoke: render output is not a PNG' }
    $width = ($bytes[16] -shl 24) -bor ($bytes[17] -shl 16) -bor ($bytes[18] -shl 8) -bor $bytes[19]
    $height = ($bytes[20] -shl 24) -bor ($bytes[21] -shl 16) -bor ($bytes[22] -shl 8) -bor $bytes[23]
    if ($width -ne 64 -or $height -ne 64) { throw "smoke: unexpected PNG dimensions ${width}x${height}" }
    Write-Host "smoke: PNG ${width}x${height} verified"

    Write-Host 'smoke: mcp'
    $psi = [System.Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = $ba
    $psi.Arguments = ConvertTo-ArgumentString @('--session','smoke','--no-start','mcp')
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $mcpProc = [System.Diagnostics.Process]::Start($psi)
    $lines = @(
        '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"package-smoke","version":"0"}}}',
        '{"jsonrpc":"2.0","method":"notifications/initialized"}',
        '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}',
        '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"session_ping","arguments":{"session":"smoke"}}}'
    )
    $mcpProc.StandardInput.WriteLine(($lines -join "`n"))
    $mcpProc.StandardInput.Close()
    $mcpOutTask = $mcpProc.StandardOutput.ReadToEndAsync()
    if (-not $mcpProc.WaitForExit(60000)) {
        & taskkill.exe /PID $mcpProc.Id /T /F 2>$null | Out-Null
        throw 'smoke: MCP step timed out'
    }
    $mcpText = $mcpOutTask.Result
    if ($mcpText -notmatch 'protocolVersion') { throw "smoke: MCP initialize failed`n$mcpText" }
    if ($mcpText -notmatch 'pong') { throw "smoke: MCP session_ping did not answer`n$mcpText" }

    Invoke-Bounded 'shutdown' @('--session','smoke','session.shutdown','--json','{}') 60 | Out-Null
    Write-Host "SMOKE PASS ($Prefix)"
}
finally {
    try { Invoke-Bounded 'cleanup-shutdown' @('--session','smoke','session.shutdown','--json','{}') 15 | Out-Null } catch { }
    if (-not $env:BAKU_SMOKE_KEEP) {
        Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
    } else {
        Write-Host "smoke: kept $tmp"
    }
}
