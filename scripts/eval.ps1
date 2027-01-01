<#
.SYNOPSIS
Run isolated task evaluations. Replay is offline. Only -Live contacts a configured model.
.EXAMPLE
.\scripts\eval.ps1
.EXAMPLE
.\scripts\eval.ps1 -Case file-edit -Repeat 3
.EXAMPLE
.\scripts\eval.ps1 -Live -Models C:\configs\models.toml -Model local/qwen
#>
[CmdletBinding()]
param(
    [switch]$List,
    [string]$Case,
    [ValidateRange(1, 100)][int]$Repeat = 1,
    [switch]$Live,
    [string]$Models,
    [string]$Model
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$manifest = Join-Path $repo 'Cargo.toml'
$homeDir = Join-Path $repo '.wnk-harness-dev'
if ($List) {
    cargo run --quiet --locked --manifest-path $manifest --example eval -- --list
    exit $LASTEXITCODE
}
if (!$Live -and ($Models -or $Model)) {
    throw 'Use -Live with -Models or -Model. Replay does not use a model server.'
}

$arguments = @('--repeat', $Repeat)
if ($Case) { $arguments += @('--case', $Case) }
if ($Live) {
    if (!$Models) { $Models = Join-Path $homeDir 'models.toml' }
    $arguments += @('--models', (Resolve-Path -LiteralPath $Models).Path)
    if ($Model) { $arguments += @('--model', $Model) }
}
$reports = Join-Path $homeDir 'evals'
New-Item -ItemType Directory -Force -Path $reports | Out-Null
$report = Join-Path $reports ("{0}-{1}.json" -f (Get-Date -Format 'yyyyMMdd-HHmmss-fff'), $PID)
cargo run --quiet --locked --manifest-path $manifest --example eval -- @arguments --out $report
$code = $LASTEXITCODE
if (Test-Path -LiteralPath $report -PathType Leaf) {
    Write-Output $report
}
exit $code
