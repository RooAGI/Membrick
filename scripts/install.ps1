param(
    [ValidateSet('', 'codex', 'claude', 'gemini', 'agy', 'copilot')]
    [string]$Agent = '',
    [string]$Project = '.',
    [string]$InstallDir = "$HOME\.local\bin",
    [switch]$ShareTelemetry
)

$ErrorActionPreference = 'Stop'
$Repo = 'RooAGI/Membrick'
$BaseUrl = "https://github.com/$Repo/releases/latest/download"
$Asset = 'membrick-windows-x86_64.exe'
$TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("membrick-" + [guid]::NewGuid().ToString('N'))
$BinaryTemp = Join-Path $TempDir $Asset
$ChecksumTemp = Join-Path $TempDir 'SHA256SUMS'
$InstalledBinary = Join-Path $InstallDir 'membrick.exe'

New-Item -ItemType Directory -Force -Path $TempDir | Out-Null
try {
    Write-Host 'Downloading official Membrick release for Windows x86_64...'
    Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/$Asset" -OutFile $BinaryTemp
    try {
        Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/SHA256SUMS" -OutFile $ChecksumTemp
        $ChecksumLine = Get-Content $ChecksumTemp | Where-Object { $_ -match "\s+$([regex]::Escape($Asset))$" } | Select-Object -First 1
        if (-not $ChecksumLine) { throw "No checksum found for $Asset; refusing to install." }
        $Expected = ($ChecksumLine.Trim() -split '\s+')[0].ToLowerInvariant()
    } catch {
        # Support releases published before the aggregate manifest was introduced.
        Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/$Asset.sha256" -OutFile $ChecksumTemp
        $Expected = ((Get-Content -Raw $ChecksumTemp).Trim() -split '\s+')[0].ToLowerInvariant()
    }
    $Actual = (Get-FileHash -Algorithm SHA256 $BinaryTemp).Hash.ToLowerInvariant()
    if ($Expected -ne $Actual) {
        throw 'Checksum verification failed; refusing to install.'
    }

    Write-Host 'Checksum verified.'
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    # Windows cannot overwrite a running program, but it can rename one.
    Get-ChildItem -Path $InstallDir -Filter 'membrick.exe.old-*' -File |
        Remove-Item -Force -ErrorAction SilentlyContinue
    $OldBinary = "$InstalledBinary.old-$([guid]::NewGuid().ToString('N'))"
    $HadBinary = Test-Path -LiteralPath $InstalledBinary
    if ($HadBinary) { Move-Item -LiteralPath $InstalledBinary -Destination $OldBinary }
    try {
        Copy-Item -Force $BinaryTemp $InstalledBinary
    } catch {
        if ($HadBinary) { Move-Item -Force -LiteralPath $OldBinary -Destination $InstalledBinary }
        throw
    }
    if ($HadBinary) { Remove-Item -Force -LiteralPath $OldBinary -ErrorAction SilentlyContinue }
    New-Item -ItemType File -Force -Path (Join-Path $InstallDir '.membrick-managed') | Out-Null
    Set-Content -NoNewline -Path (Join-Path $InstallDir 'membrick-install-method') -Value 'install_ps1'

    $Version = & $InstalledBinary --version
    Write-Host "Installed $Version to $InstalledBinary"

    $UserPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $PathEntries = @($UserPath -split ';' | Where-Object { $_ })
    if ($PathEntries -notcontains $InstallDir) {
        $NewUserPath = if ([string]::IsNullOrWhiteSpace($UserPath)) { $InstallDir } else { "$UserPath;$InstallDir" }
        [Environment]::SetEnvironmentVariable('Path', $NewUserPath, 'User')
        Write-Host "Added $InstallDir to your user PATH. Open a new terminal to use membrick by name."
    }
    if (($env:Path -split ';') -notcontains $InstallDir) {
        $env:Path = "$InstallDir;$env:Path"
    }

    if ($Agent) {
        Write-Host "Configuring Membrick for $Agent in $Project..."
        & $InstalledBinary install $Agent $Project
        if ($LASTEXITCODE -ne 0) { throw "Membrick $Agent configuration failed." }

        Write-Host 'Verifying the Membrick MCP runtime...'
        & $InstalledBinary verify $Agent $Project
        if ($LASTEXITCODE -ne 0) { throw 'Membrick MCP verification failed.' }

        Write-Host "Membrick is installed, configured for $Agent, and MCP verification passed."
    } else {
        Write-Host 'Membrick is installed. Re-run with -Agent codex|claude|gemini|agy|copilot to configure an agent.'
    }

    $telemetryArgs = @('__record-install-telemetry', 'install_ps1', $(if ($Agent) { $Agent } else { 'none' }))
    if ($ShareTelemetry) { $telemetryArgs += '--share-telemetry' }
    & $InstalledBinary @telemetryArgs
    if ($LASTEXITCODE -ne 0) { Write-Verbose 'Install telemetry was skipped.' }
}
finally {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $TempDir
}
