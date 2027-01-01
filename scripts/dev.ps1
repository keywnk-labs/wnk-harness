<#
.SYNOPSIS
Run the local debug build of Wnk Harness with any CLI arguments.
.EXAMPLE
.\scripts\dev.ps1
.EXAMPLE
.\scripts\dev.ps1 --repo-map ThreadStore
.EXAMPLE
.\scripts\dev.ps1 --mcp-init
.EXAMPLE
.\scripts\dev.ps1 --mcp-test demo
.EXAMPLE
.\scripts\dev.ps1 -C C:\work\project "Explain the entry point"
#>
$repo = Split-Path -Parent $PSScriptRoot
$manifest = Join-Path $repo 'Cargo.toml'
$defaults = @()
$devHome = Join-Path $repo '.wnk-harness-dev'
$devKey = Join-Path $devHome 'model-key.dpapi'
$devModels = Join-Path $devHome 'models.toml'
$loadKey = $false

# Keep development data in this checkout even when the caller selects another project with -C.
if (!$env:WNK_HARNESS_HOME -and $args -notcontains '--home') {
    $defaults += @('--home', $devHome)
    # The optional path belongs to this checkout. Never copy credentials into the repo.
    if ($args -notcontains '--models' -and (Test-Path -LiteralPath (Join-Path $repo '.git')) -and
        (Get-Command git -ErrorAction SilentlyContinue)) {
        $models = git -C $repo config --local --get wnk-harness.models
        if ($LASTEXITCODE -eq 0 -and $models) {
            $defaults += @('--models', $models)
        }
    }
    # Only the default development models.toml can opt in to this Windows account's saved key.
    $diagnostic = $args -match '^--mcp-(init|list|tools|test)$'
    $loadKey = !$diagnostic -and $env:OS -eq 'Windows_NT' -and !$env:WNK_HARNESS_DEV_API_KEY -and
        $args -notcontains '--models' -and $defaults -notcontains '--models' -and
        (Test-Path -LiteralPath $devKey -PathType Leaf) -and (Test-Path -LiteralPath $devModels -PathType Leaf) -and
        (Select-String -LiteralPath $devModels -SimpleMatch '${WNK_HARNESS_DEV_API_KEY}' -Quiet)
}

try {
    if ($loadKey) {
        $encrypted = Get-Content -LiteralPath $devKey -Raw -ErrorAction Stop
        $secure = ConvertTo-SecureString -String $encrypted.Trim() -ErrorAction Stop
        $env:WNK_HARNESS_DEV_API_KEY = [Net.NetworkCredential]::new('', $secure).Password
    }
    cargo run --quiet --locked --manifest-path $manifest -- @defaults @args
    $code = $LASTEXITCODE
} finally {
    if ($loadKey) { $env:WNK_HARNESS_DEV_API_KEY = $null }
}
exit $code
