# Acceptance script proving that terminating or restarting the thin desktop UI
# does not interrupt a running `duthubd` daemon or its active serial sessions.
param(
    [string]$WorkDir = ""
)

$ErrorActionPreference = "Stop"
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"

Write-Host "[accept-daemon-restart] building duthubd..."
cargo build -p duthubd
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "[accept-daemon-restart] running real process-boundary restart continuity test..."
cargo test -p duthubd --test client_process_restart -- --nocapture
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "[accept-daemon-restart] ACCEPTANCE OK"
