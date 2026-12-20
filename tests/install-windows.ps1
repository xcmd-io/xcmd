$ErrorActionPreference = 'Stop'
$script:installer = Join-Path (Split-Path $PSScriptRoot -Parent) 'docs\install.ps1'
$script:assetName = 'xcmd-x86_64-pc-windows-msvc-9.9.9.zip'
$script:pluginAssetName = 'xcmd-plugin-archives-x86_64-pc-windows-msvc-9.9.9.zip'
# Released beside the app: a plugin package, the catalog, and the archive
# for the updaters of xcmd from before packages (which the installer skips).
$script:otherAssets = @($script:pluginAssetName, 'plugins-9.9.9.json', 'xcmd-9.9.9-x86_64-pc-windows-msvc.zip')
$temporary = Join-Path ([IO.Path]::GetTempPath()) ('xcmd-installer-test-' + [Guid]::NewGuid().ToString('N'))
$originalLocalAppData = $env:LOCALAPPDATA

function Invoke-RestMethod {
    param($Uri, $Headers)
    if ($Uri -eq 'https://xcmd.io/install.ps1') {
        return [IO.File]::ReadAllText($script:installer)
    }
    if ($Uri -ne $script:expectedApi) { throw "Unexpected API request: $Uri" }
    $names = @($script:otherAssets[0], $script:assetName) + @($script:otherAssets[1..2])
    return @{
        assets = @($names | ForEach-Object { @{
            name = $_
            digest = "sha256:$($script:digests[$_])"
            browser_download_url = "https://github.com/xcmd-io/xcmd/releases/download/test/$_"
        } })
    }
}

function Invoke-WebRequest {
    param($Uri, $Headers, $OutFile, [switch]$UseBasicParsing)
    $name = $Uri.Substring($Uri.LastIndexOf('/') + 1)
    Copy-Item -LiteralPath (Join-Path $script:releaseDir $name) -Destination $OutFile
}

function New-TestZip {
    param($Path, [hashtable]$Files)
    $zip = [IO.Compression.ZipFile]::Open($Path, [IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($entryName in $Files.Keys) {
            $writer = [IO.StreamWriter]::new($zip.CreateEntry($entryName).Open())
            try { $writer.Write($Files[$entryName]) } finally { $writer.Dispose() }
        }
    } finally { $zip.Dispose() }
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
    $script:releaseDir = Join-Path $temporary 'release'
    New-Item -ItemType Directory -Path $script:releaseDir | Out-Null
    Add-Type -AssemblyName System.IO.Compression
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    New-TestZip (Join-Path $script:releaseDir $script:assetName) @{
        'xcmd-x86_64-pc-windows-msvc-9.9.9/xcmd.exe' = 'test executable'
    }
    New-TestZip (Join-Path $script:releaseDir $script:pluginAssetName) @{
        'xcmd-plugin-archives-x86_64-pc-windows-msvc-9.9.9/plugin.json' = '{"manifest":1,"id":"archives"}'
        'xcmd-plugin-archives-x86_64-pc-windows-msvc-9.9.9/bin/xcmd-plugin-zip.exe' = 'plugin executable'
    }
    New-TestZip (Join-Path $script:releaseDir 'xcmd-9.9.9-x86_64-pc-windows-msvc.zip') @{
        'xcmd-9.9.9-x86_64-pc-windows-msvc/xcmd.exe' = 'compatibility executable'
    }
    [IO.File]::WriteAllText((Join-Path $script:releaseDir 'plugins-9.9.9.json'), '{}')
    $script:digests = @{}
    foreach ($file in Get-ChildItem -LiteralPath $script:releaseDir) {
        $script:digests[$file.Name] = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    }
    $plugin = Join-Path $temporary 'xcmd\plugins\archives'
    $installDir = Join-Path $temporary 'Programs\xcmd'

    $script:expectedApi = 'https://api.github.com/repos/xcmd-io/xcmd/releases/tags/prerelease'
    & { irm https://xcmd.io/install.ps1 | iex }
    Assert-Installed $installDir 'prerelease'
    # The Archives plugin by default.
    if ((Get-Content -Raw -LiteralPath (Join-Path $plugin 'current.json') | ConvertFrom-Json).version -ne '9.9.9') {
        throw 'The plugin package is not current'
    }
    if ([IO.File]::ReadAllText((Join-Path $plugin '9.9.9\bin\xcmd-plugin-zip.exe')) -ne 'plugin executable') {
        throw 'The plugin package was not installed'
    }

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
    & ([scriptblock]::Create((irm https://xcmd.io/install.ps1))) -Channel prerelease -InstallDir $customDir -Plugins none
    Assert-Installed $customDir 'prerelease'
    $rejected = $false
    try {
        & ([scriptblock]::Create((irm https://xcmd.io/install.ps1))) -Channel prerelease -InstallDir $customDir -Plugins nope
    } catch {
        if (-not $_.Exception.Message.StartsWith('The prerelease release has no plugin nope')) { throw }
        $rejected = $true
    }
    if (-not $rejected) { throw 'An unknown plugin was accepted' }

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
