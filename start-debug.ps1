$env:RUST_BACKTRACE = "1"
$env:RUST_LOG = "fold=debug,tower_http=debug"

# Resolve binary path: honour CARGO_TARGET_DIR if set, otherwise use ./target
$targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { "d:\hh\git\g1\fold\srv\target" }
$binary = Join-Path $targetDir "debug\fold-core.exe"

if (-not (Test-Path $binary)) {
    Write-Error "Binary not found at $binary"
    exit 1
}

$proc = Start-Process `
    -FilePath $binary `
    -WorkingDirectory "d:\hh\git\g1\fold\srv" `
    -RedirectStandardOutput "d:\hh\git\g1\fold\srv\data\logs\server.log" `
    -RedirectStandardError "d:\hh\git\g1\fold\srv\data\logs\server-err.log" `
    -WindowStyle Hidden `
    -PassThru
Write-Output "Started PID: $($proc.Id) (binary: $binary)"
