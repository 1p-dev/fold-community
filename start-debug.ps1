$env:RUST_BACKTRACE = "1"
$env:RUST_LOG = "fold=debug,tower_http=debug"
$proc = Start-Process `
    -FilePath "d:\hh\git\g1\fold\srv\target\debug\fold-core.exe" `
    -WorkingDirectory "d:\hh\git\g1\fold\srv" `
    -RedirectStandardOutput "d:\hh\git\g1\fold\srv\data\logs\server.log" `
    -RedirectStandardError "d:\hh\git\g1\fold\srv\data\logs\server-err.log" `
    -WindowStyle Hidden `
    -PassThru
Write-Output "Started PID: $($proc.Id)"
