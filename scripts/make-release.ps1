# Local dry run of the release job: build, stage, hash, write banana-addon.json, sign when the key is set.
#   powershell -File scripts/make-release.ps1
# Set BANANA_ADDON_SIGNING_KEY to the Ed25519 seed (64 hex characters or base64) to also write banana-addon.json.sig.
# Without it the index is still written and signing is skipped with a note. Nothing is uploaded.
param(
    [string]$OutDir = 'dist',
    [string]$Tag = ''
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

cargo build --release --locked
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

if (Test-Path $OutDir) { Remove-Item -Recurse -Force $OutDir }
New-Item -ItemType Directory -Force -Path (Join-Path $OutDir 'bin') | Out-Null
Copy-Item target/release/banana-spotify.exe (Join-Path $OutDir 'bin/banana-spotify.exe')
Copy-Item addon.json (Join-Path $OutDir 'addon.json')

if ($Tag) {
    node tools/make-index.mjs $OutDir $Tag
} else {
    node tools/make-index.mjs $OutDir
}
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

if ($env:BANANA_ADDON_SIGNING_KEY) {
    node tools/sign-index.mjs (Join-Path $OutDir 'banana-addon.json') (Join-Path $OutDir 'banana-addon.json.sig')
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
} else {
    Write-Host 'BANANA_ADDON_SIGNING_KEY is not set: index written, signature skipped.'
}

Write-Host "Release files are ready in $OutDir (nothing was uploaded)."
