<#
.SYNOPSIS
Run the local debug build of Wnk Harness with any CLI arguments.
.EXAMPLE
.\scripts\dev.ps1
.EXAMPLE
.\scripts\dev.ps1 --repo-map ThreadStore
.EXAMPLE
.\scripts\dev.ps1 -C C:\work\project "Explain the entry point"
#>
$repo = Split-Path -Parent $PSScriptRoot
$manifest = Join-Path $repo 'Cargo.toml'
$defaults = @()

# Keep development data in this checkout even when the caller selects another project with -C.
if (!$env:WNK_HARNESS_HOME -and $args -notcontains '--home') {
    $defaults += @('--home', (Join-Path $repo '.wnk-harness-dev'))
    # The optional path belongs to this checkout. Never copy credentials into the repo.
    if ($args -notcontains '--models' -and (Test-Path -LiteralPath (Join-Path $repo '.git')) -and
        (Get-Command git -ErrorAction SilentlyContinue)) {
        $models = git -C $repo config --local --get wnk-harness.models
        if ($LASTEXITCODE -eq 0 -and $models) {
            $defaults += @('--models', $models)
        }
    }
}

# Let Cargo rebuild changed sources and keep the caller's working directory and terminal.
cargo run --quiet --locked --manifest-path $manifest -- @defaults @args
exit $LASTEXITCODE
