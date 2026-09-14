param([Parameter(ValueFromRemainingArguments = $true)][string[]]$CargoArguments)
$ErrorActionPreference = 'Stop'
$local = Join-Path $PSScriptRoot 'cargo.local.ps1'
if (Test-Path -LiteralPath $local) {
    & $local @CargoArguments
    exit $LASTEXITCODE
}
$cargo = Get-Command cargo -CommandType Application -ErrorAction SilentlyContinue
if (-not $cargo) { throw 'Rust toolchain not found. Install Rust and try again.' }
& $cargo.Source @CargoArguments
exit $LASTEXITCODE
