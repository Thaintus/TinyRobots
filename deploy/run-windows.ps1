<#
.SYNOPSIS
    在 Windows 本机启动 TinyRobots（优先使用项目内 .venv）。
.EXAMPLE
    .\deploy\run-windows.ps1
    .\deploy\run-windows.ps1 -DryRun
#>
param(
    [switch]$DryRun,
    [string]$Config = "config.yaml"
)

$ErrorActionPreference = "Stop"
$ProjectRoot = Split-Path -Parent $PSScriptRoot
Set-Location $ProjectRoot

$VenvPython = Join-Path $ProjectRoot ".venv\Scripts\python.exe"
$PythonExe = if (Test-Path $VenvPython) { $VenvPython } else { "python" }

$ArgsList = @("-m", "tinyrobots", "-c", $Config, "run")
if ($DryRun) {
    $ArgsList += "--dry-run"
}

Write-Host "Starting TinyRobots using $PythonExe ..."
& $PythonExe @ArgsList
