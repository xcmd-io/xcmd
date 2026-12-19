$ErrorActionPreference = 'Stop'
$script:installer = Join-Path (Split-Path $PSScriptRoot -Parent) 'docs\install.ps1'
$script:assetName = 'xcmd-9.9.9-x86_64-pc-windows-msvc.zip'
$temporary = Join-Path ([IO.Path]::GetTempPath()) ('xcmd-installer-test-' + [Guid]::NewGuid().ToString('N'))
$originalLocalAppData = $env:LOCALAPPDATA

function Invoke-RestMethod {
    param($Uri, $Headers)
    if ($Uri -eq 'https://xcmd.io/install.ps1') {
        return [IO.File]::ReadAllText($script:installer)
    }
    if ($Uri -ne $script:expectedApi) { throw "Unexpected API request: $Uri" }
    # Plugin packages and the catalog are released beside the app.
    $names = @('xcmd-plugin-sftp-9.9.9-x86_64-pc-windows-msvc.zip', $script:assetName, 'plugins-9.9.9.json')
    return @{
        assets = @($names | ForEach-Object { @{
            name = $_
            digest = "sha256:$script:digest"
            browser_download_url = "https://github.com/xcmd-io/xcmd/releases/download/test/$_"
        } })
    }
}

function Invoke-WebRequest {
    param($Uri, $Headers, $OutFile, [switch]$UseBasicParsing)
    Copy-Item -LiteralPath $script:package -Destination $OutFile
}

function Assert-Installed {
    param($Directory, $ExpectedChannel)
    if ((Get-Content -LiteralPath (Join-Path $Directory '.xcmd-release') -TotalCount 1) -ne $ExpectedChannel) {
        throw "Expected $ExpectedChannel channel in $Directory"
    }
    if ([IO.File]::ReadAllText((Join-Path $Directory 'xcmd.exe')) -ne 'test executable') {
        throw "Incorrect executable in $Directory"
    }
}

try {
    New-Item -ItemType Directory -Path $temporary | Out-Null
    $env:LOCALAPPDATA = $temporary
    $script:package = Join-Path $temporary $script:assetName
    Add-Type -AssemblyName System.IO.Compression
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $archive = [IO.Compression.ZipFile]::Open($script:package, [IO.Compression.ZipArchiveMode]::Create)
    try {
        $entry = $archive.CreateEntry('xcmd-9.9.9-x86_64-pc-windows-msvc/xcmd.exe')
        $writer = [IO.StreamWriter]::new($entry.Open())
        try { $writer.Write('test executable') } finally { $writer.Dispose() }
    } finally { $archive.Dispose() }
    $script:digest = (Get-FileHash -LiteralPath $script:package -Algorithm SHA256).Hash.ToLowerInvariant()
    $installDir = Join-Path $temporary 'Programs\xcmd'

    $script:expectedApi = 'https://api.github.com/repos/xcmd-io/xcmd/releases/tags/prerelease'
    & { irm https://xcmd.io/install.ps1 | iex }
    Assert-Installed $installDir 'prerelease'

    # Plugins an earlier release put next to xcmd: unchanged ones go, changed ones stay.
    $bundled = Join-Path $installDir 'xcmd-plugin-zip.exe'
    $custom = Join-Path $installDir 'xcmd-plugin-s3.exe'
    [IO.File]::WriteAllText($bundled, 'bundled')
    [IO.File]::WriteAllText($custom, 'custom')
    $bundledHash = (Get-FileHash -LiteralPath $bundled -Algorithm SHA256).Hash.ToLowerInvariant()
    [IO.File]::WriteAllText((Join-Path $installDir '.xcmd-release'),
        "release`nxcmd-1.0-x86_64-pc-windows-msvc.zip`nxcmd-plugin-zip.exe sha256:$bundledHash`nxcmd-plugin-s3.exe sha256:$('0' * 64)`n")
    $script:expectedApi = 'https://api.github.com/repos/xcmd-io/xcmd/releases/latest'
    & { irm https://xcmd.io/install.ps1 | iex }
    Assert-Installed $installDir 'release'
    if (Test-Path -LiteralPath $bundled) { throw 'An unchanged bundled plugin was kept' }
    if (-not (Test-Path -LiteralPath $custom)) { throw 'A changed plugin was removed' }

    [IO.File]::WriteAllText((Join-Path $installDir '.xcmd-release'), "stable`n")
    & { irm https://xcmd.io/install.ps1 | iex }
    Assert-Installed $installDir 'release'

    $script:expectedApi = 'https://api.github.com/repos/xcmd-io/xcmd/releases/tags/prerelease'
    $customDir = Join-Path $temporary 'custom'
    & ([scriptblock]::Create((irm https://xcmd.io/install.ps1))) -Channel prerelease -InstallDir $customDir
    Assert-Installed $customDir 'prerelease'

    foreach ($invalidChannel in @('invalid', '')) {
        $rejected = $false
        try {
            & ([scriptblock]::Create((irm https://xcmd.io/install.ps1))) -Channel $invalidChannel -InstallDir $customDir
        } catch {
            if ($_.Exception.Message -ne 'Channel must be release or prerelease') { throw }
            $rejected = $true
        }
        if (-not $rejected) { throw "Invalid channel '$invalidChannel' was accepted" }
    }
    Write-Host 'Windows installer tests passed.'
} finally {
    $env:LOCALAPPDATA = $originalLocalAppData
    if (Test-Path -LiteralPath $temporary) { Remove-Item -LiteralPath $temporary -Recurse -Force }
}
