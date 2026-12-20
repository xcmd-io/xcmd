param(
    [string]$Channel,
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA 'Programs\xcmd'),
    # Plugin packages to install: ids such as 'sftp,archives', all, or none.
    [string]$Plugins = 'archives'
)

$ErrorActionPreference = 'Stop'
if (($Channel -or ($PSBoundParameters -and $PSBoundParameters.ContainsKey('Channel'))) -and
    $Channel -notin @('release', 'prerelease')) { throw 'Channel must be release or prerelease' }
if (-not $Channel) {
    $marker = Join-Path $InstallDir '.xcmd-release'
    if (Test-Path -LiteralPath $marker -PathType Leaf) {
        $savedChannel = Get-Content -LiteralPath $marker -TotalCount 1
        if ($savedChannel -eq 'stable') { $savedChannel = 'release' }
        if ($savedChannel -notin @('release', 'prerelease')) { throw "Invalid installed release channel in $marker" }
        $Channel = $savedChannel
    } else { $Channel = 'prerelease' }
}
$architecture = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
if ($architecture -ne 'AMD64') { throw "No xcmd release is available for Windows $architecture" }
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
$api = 'https://api.github.com/repos/xcmd-io/xcmd/releases'
if ($Channel -eq 'prerelease') { $api += '/tags/prerelease' } else { $api += '/latest' }
$headers = @{ 'User-Agent' = 'xcmd-installer'; Accept = 'application/vnd.github+json' }
$release = Invoke-RestMethod -Uri $api -Headers $headers
# The app is xcmd-<target>-<version>.zip; xcmd-<version>-<target>.zip is the
# archive for the updaters of xcmd from before plugin packages.
$target = 'x86_64-pc-windows-msvc'
$appName = "^xcmd-$target-([A-Za-z0-9._+-]+)\.zip$"
$assets = @($release.assets | Where-Object { $_.name -match $appName })
if ($assets.Count -ne 1) { throw "No unique Windows x64 asset found in the $Channel release" }
$asset = $assets[0]
$null = $asset.name -match $appName
$version = $Matches[1]
if ($version.StartsWith('.')) { throw "Invalid release version $version" }

function Test-Asset($item) {
    if ($item.digest -notmatch '^sha256:([0-9a-f]{64})$') { throw "Missing or invalid SHA-256 digest of $($item.name)" }
    $sha = $Matches[1]
    if (-not $item.browser_download_url.StartsWith('https://github.com/xcmd-io/xcmd/releases/download/') -or
        -not $item.browser_download_url.EndsWith('/' + $item.name)) { throw "Invalid URL of $($item.name)" }
    return $sha
}
$digest = Test-Asset $asset

# Plugin packages of this version: xcmd-plugin-<id>-<target>-<version>.zip.
$packageName = "^xcmd-plugin-([a-z0-9_-]+)-$target-$([regex]::Escape($version))\.zip$"
$packages = @($release.assets | Where-Object { $_.name -match $packageName } | ForEach-Object {
    $null = $_.name -match $packageName
    [pscustomobject]@{ Id = $Matches[1]; Asset = $_; Digest = (Test-Asset $_); Expanded = $null }
})
if ($Plugins -eq 'none') {
    $packages = @()
} elseif ($Plugins -ne 'all') {
    $wanted = @($Plugins.Split(',') | ForEach-Object { $_.Trim() } | Where-Object { $_ })
    foreach ($id in $wanted) {
        if (-not ($packages | Where-Object { $_.Id -eq $id })) { throw "The $Channel release has no plugin $id for $target" }
    }
    $packages = @($packages | Where-Object { $wanted -contains $_.Id })
}

$tmp = Join-Path ([IO.Path]::GetTempPath()) ('xcmd-install-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
    $package = Join-Path $tmp 'package.zip'
    Invoke-WebRequest -Uri $asset.browser_download_url -Headers $headers -OutFile $package -UseBasicParsing
    if ((Get-FileHash -Algorithm SHA256 -LiteralPath $package).Hash.ToLowerInvariant() -ne $digest) {
        throw 'Downloaded package checksum does not match'
    }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $archive = [IO.Compression.ZipFile]::OpenRead($package)
    $root = $asset.name.Substring(0, $asset.name.Length - 4)
    $payload = Join-Path $tmp 'payload'
    [IO.Directory]::CreateDirectory($payload) | Out-Null
    $files = [Collections.Generic.List[string]]::new()
    $directories = [Collections.Generic.List[string]]::new()
    $seen = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    try {
        foreach ($entry in $archive.Entries) {
            $path = $entry.FullName
            if ($path -ceq "$root/" -or $path -ceq $root) { continue }
            if (-not $path.StartsWith("$root/", [StringComparison]::Ordinal)) { throw "Unsafe package path: $path" }
            $relative = $path.Substring($root.Length + 1).TrimEnd('/')
            $parts = $relative.Split('/')
            if (-not $relative -or $relative -match '[\\:]' -or
                @($parts | Where-Object { -not $_ -or $_ -eq '.' -or $_ -eq '..' }).Count -gt 0 -or
                $relative -ieq '.xcmd-release' -or -not $seen.Add($relative)) {
                throw "Unsafe or duplicate package path: $path"
            }
            $type = ($entry.ExternalAttributes -shr 16) -band 0xF000
            if ($type -notin @(0, 0x8000, 0x4000)) { throw "Package contains a link or special file: $path" }
            $destination = Join-Path $payload ($relative.Replace('/', [IO.Path]::DirectorySeparatorChar))
            if ($path.EndsWith('/')) {
                if ($type -eq 0x8000) { throw "Invalid package directory: $path" }
                [IO.Directory]::CreateDirectory($destination) | Out-Null
                $directories.Add($relative)
            } else {
                if ($entry.Length -gt 500MB -or $type -eq 0x4000) { throw "Invalid package file: $path" }
                [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($destination)) | Out-Null
                [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $destination)
                $files.Add($relative)
            }
        }
    } finally { $archive.Dispose() }
    # Each plugin package is downloaded and checked before anything is installed.
    foreach ($package in $packages) {
        $file = Join-Path $tmp "$($package.Id).zip"
        Invoke-WebRequest -Uri $package.Asset.browser_download_url -Headers $headers -OutFile $file -UseBasicParsing
        if ((Get-FileHash -Algorithm SHA256 -LiteralPath $file).Hash.ToLowerInvariant() -ne $package.Digest) {
            throw "Downloaded $($package.Asset.name) checksum does not match"
        }
        $packageRoot = $package.Asset.name.Substring(0, $package.Asset.name.Length - 4)
        $expanded = Join-Path (Join-Path $tmp 'plugins') $package.Id
        [IO.Directory]::CreateDirectory($expanded) | Out-Null
        $packageSeen = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
        $zip = [IO.Compression.ZipFile]::OpenRead($file)
        try {
            foreach ($entry in $zip.Entries) {
                $path = $entry.FullName
                if ($path -ceq "$packageRoot/" -or $path -ceq $packageRoot) { continue }
                if (-not $path.StartsWith("$packageRoot/", [StringComparison]::Ordinal)) { throw "Unsafe plugin package path: $path" }
                $relative = $path.Substring($packageRoot.Length + 1).TrimEnd('/')
                $parts = $relative.Split('/')
                if (-not $relative -or $relative -match '[\\:]' -or
                    @($parts | Where-Object { -not $_ -or $_ -eq '.' -or $_ -eq '..' }).Count -gt 0 -or
                    -not $packageSeen.Add($relative)) {
                    throw "Unsafe or duplicate plugin package path: $path"
                }
                $type = ($entry.ExternalAttributes -shr 16) -band 0xF000
                if ($type -notin @(0, 0x8000, 0x4000)) { throw "Plugin package contains a link or special file: $path" }
                $destination = Join-Path $expanded ($relative.Replace('/', [IO.Path]::DirectorySeparatorChar))
                if ($path.EndsWith('/')) {
                    [IO.Directory]::CreateDirectory($destination) | Out-Null
                } else {
                    if ($entry.Length -gt 500MB -or $type -eq 0x4000) { throw "Invalid plugin package file: $path" }
                    [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($destination)) | Out-Null
                    [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $destination)
                }
            }
        } finally { $zip.Dispose() }
        if (-not (Test-Path -LiteralPath (Join-Path $expanded 'plugin.json') -PathType Leaf)) {
            throw "$($package.Asset.name) has no plugin.json"
        }
        $package.Expanded = $expanded
    }
    $markerLines = [Collections.Generic.List[string]]::new()
    $markerLines.Add($Channel)
    $markerLines.Add($asset.name)
    foreach ($file in $files) {
        $relative = $file.Replace('/', [IO.Path]::DirectorySeparatorChar)
        $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $payload $relative)).Hash.ToLowerInvariant()
        $markerLines.Add("$file sha256:$hash")
    }
    [IO.File]::WriteAllLines((Join-Path $payload '.xcmd-release'), $markerLines)
    $files.Add('.xcmd-release')
    # Plugins that earlier releases put next to xcmd come as packages now
    # (and Local files is built in): copies the old marker lists as unchanged go.
    $removed = [Collections.Generic.List[string]]::new()
    $oldMarker = Join-Path $InstallDir '.xcmd-release'
    if (Test-Path -LiteralPath $oldMarker -PathType Leaf) {
        foreach ($line in @(Get-Content -LiteralPath $oldMarker | Select-Object -Skip 2)) {
            if ($line -notmatch '^(xcmd-plugin-[A-Za-z0-9._-]+) sha256:([0-9a-f]{64})$') { continue }
            $file, $hash = $Matches[1], $Matches[2]
            if ($seen.Contains($file)) { continue }
            $path = Join-Path $InstallDir $file
            if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { continue }
            if ((Get-Item -LiteralPath $path -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) { continue }
            if ((Get-FileHash -Algorithm SHA256 -LiteralPath $path).Hash.ToLowerInvariant() -eq $hash) { $removed.Add($file) }
        }
    }
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $stage = Join-Path $InstallDir ('.xcmd-install-' + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $stage | Out-Null
    Write-Host "Installing package contents to $InstallDir"
    Write-Host 'Existing files with the same names will be replaced. Close xcmd first.'
    $backedUp = @()
    $installed = @()
    $keepStage = $false
    try {
        foreach ($file in $files) {
            $relative = $file.Replace('/', [IO.Path]::DirectorySeparatorChar)
            $stagedFile = Join-Path (Join-Path $stage 'payload') $relative
            [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($stagedFile)) | Out-Null
            [IO.File]::Copy((Join-Path $payload $relative), $stagedFile, $false)
        }
        foreach ($relative in @($directories.ToArray()) + @($files.ToArray())) {
            $parts = $relative.Split('/')
            $parent = $InstallDir
            $count = if ($directories.Contains($relative)) { $parts.Length } else { $parts.Length - 1 }
            for ($i = 0; $i -lt $count; $i++) {
                $parent = Join-Path $parent $parts[$i]
                if (Test-Path -LiteralPath $parent) {
                    $item = Get-Item -LiteralPath $parent -Force
                    if (-not $item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
                        throw "Cannot install into $parent"
                    }
                } else { [IO.Directory]::CreateDirectory($parent) | Out-Null }
            }
        }
        foreach ($file in $files) {
            $relative = $file.Replace('/', [IO.Path]::DirectorySeparatorChar)
            $destination = Join-Path $InstallDir $relative
            $backup = Join-Path (Join-Path $stage 'backup') $relative
            [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($backup)) | Out-Null
            if (Test-Path -LiteralPath $destination -PathType Container) { throw "Cannot replace directory $destination" }
            if (Test-Path -LiteralPath $destination) {
                if ((Get-Item -LiteralPath $destination -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
                    throw "Cannot replace link $destination"
                }
                Move-Item -LiteralPath $destination -Destination $backup
                $backedUp += $relative
            }
            Move-Item -LiteralPath (Join-Path (Join-Path $stage 'payload') $relative) -Destination $destination
            $installed += $relative
        }
        foreach ($file in $removed) {
            Move-Item -LiteralPath (Join-Path $InstallDir $file) -Destination (Join-Path (Join-Path $stage 'backup') $file)
            $backedUp += $file
            Write-Host "Removed ${file}: plugins now install as packages."
        }
    } catch {
        $failure = $_
        foreach ($file in $installed) {
            try { Remove-Item -LiteralPath (Join-Path $InstallDir $file) -Force }
            catch { $keepStage = $true; Write-Warning "Could not remove $file during rollback: $_" }
        }
        foreach ($file in $backedUp) {
            try { Move-Item -LiteralPath (Join-Path (Join-Path $stage 'backup') $file) -Destination (Join-Path $InstallDir $file) }
            catch { $keepStage = $true; Write-Warning "Could not restore ${file}: $_" }
        }
        if ($keepStage) { Write-Warning "Backups remain in $stage" }
        throw $failure
    } finally {
        if (-not $keepStage) { Remove-Item -LiteralPath $stage -Recurse -Force }
    }
    Write-Host "Installed $($asset.name). Run $(Join-Path $InstallDir 'xcmd.exe')"
    # Each plugin package goes to <plugins>\<id>\<version>\, and current.json
    # names that version. xcmd removes the versions no longer current when it starts.
    $pluginRoot = Join-Path $env:LOCALAPPDATA 'xcmd\plugins'
    foreach ($package in $packages) {
        $dir = Join-Path $pluginRoot $package.Id
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        $currentFile = Join-Path $dir 'current.json'
        $versionDir = Join-Path $dir $version
        $current = $null
        if (Test-Path -LiteralPath $currentFile -PathType Leaf) {
            try { $current = (Get-Content -Raw -LiteralPath $currentFile | ConvertFrom-Json).version } catch { $current = $null }
        }
        if ($current -eq $version -and (Test-Path -LiteralPath $versionDir -PathType Container)) {
            Write-Host "Plugin $($package.Id) $version is installed already."
            continue
        }
        $staging = Join-Path $dir ('.xcmd-update-' + [Guid]::NewGuid().ToString('N'))
        Copy-Item -LiteralPath $package.Expanded -Destination $staging -Recurse
        # A folder of this version that isn't current was left by a failed install.
        if (Test-Path -LiteralPath $versionDir) { Remove-Item -LiteralPath $versionDir -Recurse -Force }
        Move-Item -LiteralPath $staging -Destination $versionDir
        $newCurrent = Join-Path $dir '.current.json.new'
        [IO.File]::WriteAllText($newCurrent, "{`"version`":`"$version`"}`n")
        [IO.File]::Copy($newCurrent, $currentFile, $true)
        Remove-Item -LiteralPath $newCurrent -Force
        Write-Host "Installed plugin $($package.Id) to $versionDir"
    }
} finally {
    Remove-Item -LiteralPath $tmp -Recurse -Force
}
