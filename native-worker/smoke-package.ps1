param([string]$PackageRoot = (Join-Path $PSScriptRoot 'dist/windows-x64'))
$ErrorActionPreference = 'Stop'
$smokeRoot = Join-Path $PSScriptRoot ('dist/smoke-' + [Guid]::NewGuid().ToString())
New-Item -ItemType Directory -Path $smokeRoot | Out-Null
$start = New-Object System.Diagnostics.ProcessStartInfo
$start.FileName = Join-Path $PackageRoot 'pulse-talk-worker.exe'
$start.Arguments = '--data-dir "' + $smokeRoot + '"'
$start.UseShellExecute = $false
$start.CreateNoWindow = $true
$start.RedirectStandardInput = $true
$start.RedirectStandardOutput = $true
$start.RedirectStandardError = $true
$worker = New-Object System.Diagnostics.Process
$worker.StartInfo = $start
if (-not $worker.Start()) { throw 'Worker failed to start' }
$stdout = $worker.StandardOutput.ReadToEndAsync()
$stderr = $worker.StandardError.ReadToEndAsync()
foreach ($op in @('hello','status','recordings.list','shutdown')) {
    $requestBytes = [System.Text.Encoding]::UTF8.GetBytes((@{v=1;id=$op;op=$op;args=@{}} | ConvertTo-Json -Compress) + "`n")
    $worker.StandardInput.BaseStream.Write($requestBytes, 0, $requestBytes.Length)
}
$worker.StandardInput.BaseStream.Close()
if (-not $worker.WaitForExit(15000)) { $worker.Kill(); throw 'Worker smoke timed out' }
$outputText = $stdout.GetAwaiter().GetResult()
$errorText = $stderr.GetAwaiter().GetResult()
if ($worker.ExitCode -ne 0) { throw "Worker exited $($worker.ExitCode): $errorText" }
$responses = @($outputText -split '\r?\n' | Where-Object { $_.Trim() } | ForEach-Object { $_ | ConvertFrom-Json })
if ($responses.Count -ne 4 -or @($responses | Where-Object { -not $_.ok }).Count -ne 0) { throw "Unexpected protocol output: $outputText" }
if ($responses[0].result.recording -or $responses[0].result.modelLoaded) { throw 'Handshake must not capture/load a model' }
if ($responses[2].result.recordings.Count -ne 0) { throw 'Expected isolated empty history' }
$receipt = [ordered]@{ passed=$true; exitCode=$worker.ExitCode; capturedAudio=$false; loadedModel=$false; packageRoot=$PackageRoot; dataDir=$smokeRoot; responses=$responses }
$receipt | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath (Join-Path $PackageRoot 'smoke-receipt.json') -Encoding UTF8
Write-Output 'PASS: packaged worker hello/status/list/shutdown; no audio capture or model load.'
