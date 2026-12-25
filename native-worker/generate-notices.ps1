$ErrorActionPreference = 'Stop'
$workerRoot = $PSScriptRoot
$metadataText = & cargo metadata --locked --format-version 1 --filter-platform x86_64-pc-windows-msvc --manifest-path (Join-Path $workerRoot 'Cargo.toml')
if ($LASTEXITCODE -ne 0) { throw 'Cargo license metadata failed' }
$metadata = ($metadataText -join "`n") | ConvertFrom-Json
$notices = New-Object System.Text.StringBuilder
[void]$notices.AppendLine('Pulse Talk worker: third-party notices')
[void]$notices.AppendLine('Native ONNX Runtime 1.22.0: https://github.com/microsoft/onnxruntime/tree/v1.22.0')
[void]$notices.AppendLine('DirectML 1.15.4 binary license: https://www.nuget.org/packages/Microsoft.AI.DirectML/1.15.4/License')
foreach ($file in (Get-ChildItem -LiteralPath (Join-Path $workerRoot 'notices') -Filter '*.txt' | Sort-Object Name)) {
    [void]$notices.AppendLine("`n===== $($file.Name) =====")
    [void]$notices.AppendLine((Get-Content -LiteralPath $file.FullName -Raw -Encoding UTF8))
}
foreach ($package in ($metadata.packages | Where-Object { $_.name -ne 'pulse-talk-worker' } | Sort-Object name,version)) {
    [void]$notices.AppendLine("`n===== Rust crate $($package.name) $($package.version) =====")
    [void]$notices.AppendLine("License: $($package.license)")
    [void]$notices.AppendLine("Source: $($package.repository)")
    $packageRoot = Split-Path -Parent $package.manifest_path
    $licenseFiles = @(Get-ChildItem -LiteralPath $packageRoot -File | Where-Object { $_.Name -match '^(LICENSE|COPYING|NOTICE|UNLICENSE)' } | Sort-Object Name)
    $vendoredLicense = Join-Path $workerRoot ('notices/' + $package.name + '-LICENSE.txt')
    if ($licenseFiles.Count -eq 0 -and (Test-Path -LiteralPath $vendoredLicense)) { $licenseFiles += Get-Item -LiteralPath $vendoredLicense }
    if ($package.license_file) {
        $explicitLicense = Join-Path $packageRoot $package.license_file
        if (Test-Path -LiteralPath $explicitLicense) { $licenseFiles += Get-Item -LiteralPath $explicitLicense }
    }
    foreach ($file in ($licenseFiles | Sort-Object FullName -Unique)) {
        [void]$notices.AppendLine("--- $($file.Name) ---")
        [void]$notices.AppendLine((Get-Content -LiteralPath $file.FullName -Raw -Encoding UTF8))
    }
    if ($licenseFiles.Count -eq 0) { throw "No license text found for $($package.name) $($package.version)" }
}
[System.IO.File]::WriteAllText((Join-Path $workerRoot 'THIRD_PARTY_NOTICES.txt'), $notices.ToString(), (New-Object System.Text.UTF8Encoding($false)))
Write-Output 'Generated combined native runtime and Cargo license notices.'
