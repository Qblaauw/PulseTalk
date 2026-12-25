param([switch]$SkipBuild)
$ErrorActionPreference = 'Stop'
$workerRoot = $PSScriptRoot
if (-not $SkipBuild) {
    & cargo build --release --locked --manifest-path (Join-Path $workerRoot 'Cargo.toml')
    if ($LASTEXITCODE -ne 0) { throw 'Worker release build failed' }
}
$releaseRoot = Join-Path $workerRoot 'target/release'
$packageRoot = Join-Path $workerRoot 'dist/windows-x64'
New-Item -ItemType Directory -Force -Path $packageRoot | Out-Null
# Newer Cargo layouts leave ort's DLL in release/build instead of beside the executable.
$directMl = @('DirectML.dll', 'build/DirectML.dll') | ForEach-Object { Join-Path $releaseRoot $_ } | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
if (-not $directMl) { throw 'DirectML.dll is missing from the release build' }
$artifacts = @((Get-Item -LiteralPath (Join-Path $releaseRoot 'pulse-talk-worker.exe'))) + @(Get-Item -LiteralPath $directMl)
foreach ($artifact in $artifacts) {
    # Cargo DLLs may link into a download cache; package real bytes.
    [System.IO.File]::WriteAllBytes((Join-Path $packageRoot $artifact.Name), [System.IO.File]::ReadAllBytes($artifact.FullName))
}
Copy-Item -LiteralPath (Join-Path $workerRoot 'README.md') -Destination $packageRoot -Force
Copy-Item -LiteralPath (Join-Path $workerRoot '../LICENSE.md') -Destination (Join-Path $packageRoot 'LICENSE.md') -Force
& (Join-Path $workerRoot 'generate-notices.ps1')
Copy-Item -LiteralPath (Join-Path $workerRoot 'THIRD_PARTY_NOTICES.txt') -Destination $packageRoot -Force
$artifacts += Get-Item -LiteralPath (Join-Path $packageRoot 'LICENSE.md'),(Join-Path $packageRoot 'THIRD_PARTY_NOTICES.txt')
$receipt = [ordered]@{
    schemaVersion = 1
    package = 'pulse-talk-worker'
    version = '0.1.0'
    target = 'x86_64-pc-windows-msvc'
    createdAt = [DateTime]::UtcNow.ToString('o')
    artifacts = @($artifacts | ForEach-Object {
        $packageFile = Join-Path $packageRoot $_.Name
        [ordered]@{name=$_.Name; bytes=(Get-Item -LiteralPath $packageFile).Length; sha256=(Get-FileHash -LiteralPath $packageFile -Algorithm SHA256).Hash.ToLowerInvariant()}
    })
}
$receipt | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath (Join-Path $packageRoot 'manifest.json') -Encoding UTF8
Write-Output $packageRoot
