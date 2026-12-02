$ErrorActionPreference = 'Stop'

function Fail([string]$Message) {
    throw "fae install: $Message"
}

if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
    Fail 'unsupported system; use install.sh on Linux or macOS'
}
$architecture = if ($env:PROCESSOR_ARCHITEW6432) {
    $env:PROCESSOR_ARCHITEW6432
} else {
    $env:PROCESSOR_ARCHITECTURE
}
if ($architecture -ne 'AMD64') {
    Fail "unsupported system/architecture: Windows/$architecture; supported: Windows x64"
}

function Expand-Home([string]$Path) {
    if ($Path -eq '~') { return $HOME }
    if ($Path.StartsWith('~/') -or $Path.StartsWith('~\')) {
        return Join-Path $HOME $Path.Substring(2)
    }
    return $Path
}

$version = if ($env:FAE_VERSION) { $env:FAE_VERSION } else { 'latest' }
$repository = if ($env:FAE_RELEASE_REPOSITORY) {
    $env:FAE_RELEASE_REPOSITORY
} else { 'woshihaoren4/free-agent-engine' }
if ($version -eq 'latest') {
    $baseUrl = "https://github.com/$repository/releases/latest/download"
} else {
    if (-not $version.StartsWith('v')) { $version = "v$version" }
    $baseUrl = "https://github.com/$repository/releases/download/$version"
}
if ($env:FAE_INSTALL_BASE_URL) { $baseUrl = $env:FAE_INSTALL_BASE_URL.TrimEnd('/') }
$installDir = if ($env:FAE_INSTALL_DIR) {
    Expand-Home $env:FAE_INSTALL_DIR
} else { Join-Path $env:LOCALAPPDATA 'fae\bin' }
$faeHost = if ($env:FAE_HOST) { Expand-Home $env:FAE_HOST } else { Join-Path $HOME '.fae' }
$skillsDir = if ($env:FAE_SKILLS_DIR) {
    Expand-Home $env:FAE_SKILLS_DIR
} else { Join-Path $faeHost 'skills' }
$agentsDir = Join-Path $faeHost 'agents'
$archiveName = 'fae-x86_64-pc-windows-msvc.zip'
$tempDir = Join-Path ([IO.Path]::GetTempPath()) ("fae-install-" + [Guid]::NewGuid())
New-Item -ItemType Directory -Path $tempDir | Out-Null
try {
    $archive = Join-Path $tempDir $archiveName
    $checksum = "$archive.sha256"
    if ($env:FAE_INSTALL_PACKAGE_DIR) {
        Copy-Item (Join-Path $env:FAE_INSTALL_PACKAGE_DIR $archiveName) $archive
        Copy-Item (Join-Path $env:FAE_INSTALL_PACKAGE_DIR "$archiveName.sha256") $checksum
    } else {
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        Write-Host "Downloading $baseUrl/$archiveName"
        try {
            Invoke-WebRequest "$baseUrl/$archiveName" -OutFile $archive -UseBasicParsing
            Invoke-WebRequest "$baseUrl/$archiveName.sha256" -OutFile $checksum -UseBasicParsing
        } catch {
            Fail "release package or checksum unavailable for Windows/x64 ($version): $_"
        }
    }
    $checksumText = (Get-Content $checksum -Raw).Trim()
    $expectedHash = ($checksumText -split '\s+')[0]
    if ($expectedHash -notmatch '^[a-fA-F0-9]{64}$') { Fail 'invalid checksum' }
    if ((Get-FileHash $archive -Algorithm SHA256).Hash -ne $expectedHash) {
        Fail "checksum verification failed for $archiveName"
    }
    $packageDir = Join-Path $tempDir 'package'
    Expand-Archive $archive -DestinationPath $packageDir
    foreach ($relativePath in @(
        'fae.exe', 'agents\fae_prompt.txt',
        'skills\fae-agent\SKILL.md', 'skills\fae-workflow\SKILL.md',
        'skills\weather\SKILL.md', 'skills\drawio-skill\SKILL.md'
    )) {
        $path = Join-Path $packageDir $relativePath
        if (-not (Test-Path $path -PathType Leaf)) { Fail "release package does not contain $relativePath" }
        if ((Get-Item $path).Length -eq 0) { Fail "release package contains empty $relativePath" }
    }
    New-Item -ItemType Directory -Force -Path $installDir, $skillsDir, $agentsDir | Out-Null
    Copy-Item (Join-Path $packageDir 'fae.exe') (Join-Path $installDir 'fae.exe') -Force
    Copy-Item (Join-Path $packageDir 'skills\*') $skillsDir -Recurse -Force
    $promptTarget = Join-Path $agentsDir 'fae_prompt.txt'
    if (Test-Path $promptTarget) {
        Write-Host "Preserved existing agent prompt at $promptTarget"
    } else {
        Copy-Item (Join-Path $packageDir 'agents\fae_prompt.txt') $promptTarget
    }
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $pathEntries = @($userPath -split ';' | Where-Object { $_ })
    if ($pathEntries -notcontains $installDir) {
        [Environment]::SetEnvironmentVariable('Path', (($pathEntries + $installDir) -join ';'), 'User')
    }
    if (($env:Path -split ';') -notcontains $installDir) {
        $env:Path = "$installDir;$env:Path"
    }
    Write-Host "Installed fae.exe to $installDir (checksum verified)"
    Write-Host "Installed bundled skills to $skillsDir"
    Write-Host 'Set OPENAI_API_KEY, then run: fae init; fae'
} finally {
    Remove-Item $tempDir -Recurse -Force
}
