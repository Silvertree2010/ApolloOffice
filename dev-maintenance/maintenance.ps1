# Windows entrypoint. Uses the existing Python 3 installation; no packages.
$ErrorActionPreference = 'Stop'
& py -3 -B (Join-Path $PSScriptRoot 'maintenance.py') --profile apollo @args
exit $LASTEXITCODE
