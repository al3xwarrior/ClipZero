# Builds a release into dist\: tests, release build, installer, portable zip,
# checksums and (when CLIPZERO_UPDATE_KEY is set) the signed update manifest.
#
#   .\scripts\release.ps1 -Repo owner/clipzero [-Notes release-notes\v0.2.0.md]
#
# The version comes from Cargo.toml. Used locally and by .github\workflows\release.yml.
# Needs Inno Setup 6 (winget install JRSoftware.InnoSetup).
param(
    [string]$Repo = $env:GITHUB_REPOSITORY,
    [string]$Notes = '',
    [switch]$SkipTests
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
Set-Location $root
$version = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
if (-not $Repo) { throw 'Pass -Repo owner/name (or set GITHUB_REPOSITORY).' }
"ClipZero $version for $Repo"

function Invoke-Checked([string]$exe, [string[]]$arguments) {
    # Windows PowerShell turns a native tool's stderr (cargo's progress) into errors; print it instead.
    $ErrorActionPreference = 'Continue'
    & $exe @arguments 2>&1 | ForEach-Object { "$_" }
    if ($LASTEXITCODE -ne 0) { throw "$exe $($arguments -join ' ') failed ($LASTEXITCODE)" }
}

if (-not $SkipTests) { Invoke-Checked cargo @('test', '--release', '--quiet') }
if (-not $env:CLIPZERO_APTABASE_KEY) { 'CLIPZERO_APTABASE_KEY is not set: this build sends no usage statistics.' }
Invoke-Checked cargo @('build', '--release', '--bin', 'clipzero')
# After the build, so every crate's source (and its license file) has been downloaded.
& (Join-Path $PSScriptRoot 'third-party-licenses.ps1')

$dist = Join-Path $root 'dist'
Remove-Item -Recurse -Force $dist -ErrorAction SilentlyContinue
New-Item -ItemType Directory $dist | Out-Null

$iscc = @(
    (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source,
    "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe",
    "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
    "$env:ProgramFiles\Inno Setup 6\ISCC.exe"
) | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
if (-not $iscc) { throw 'Inno Setup 6 (ISCC.exe) not found.' }
Invoke-Checked $iscc @('/Q', "/DVersion=$version", 'installer\clipzero.iss')
$setup = Join-Path $dist "ClipZero-Setup-$version.exe"

# Portable copy: no installer, no auto-install of updates (ClipZero opens the release page instead).
$portable = Join-Path $dist "ClipZero-$version-portable.zip"
Compress-Archive -Path 'target\release\clipzero.exe', 'LICENSE', 'THIRD_PARTY_LICENSES.txt', 'README.md' -DestinationPath $portable

$notesText = if ($Notes -and (Test-Path $Notes)) { $Notes } else { $null }
if ($env:CLIPZERO_UPDATE_KEY) {
    $tag = "v$version"
    $url = "https://github.com/$Repo/releases/download/$tag/ClipZero-Setup-$version.exe"
    $page = "https://github.com/$Repo/releases/tag/$tag"
    $notesFile = if ($notesText) { $notesText } else { Join-Path $dist 'notes.tmp' }
    if (-not $notesText) { Set-Content $notesFile "See the release page for what's new." -Encoding ascii }
    Invoke-Checked cargo @('run', '--release', '--quiet', '--example', 'sign_update', '--', 'manifest', $setup, $version, $url, $page, $notesFile, (Join-Path $dist 'update.json'))
    Remove-Item (Join-Path $dist 'notes.tmp') -ErrorAction SilentlyContinue
} else {
    'CLIPZERO_UPDATE_KEY is not set: no update.json (installed copies will not be offered this release).'
}

Get-ChildItem $dist -File | Where-Object Name -ne 'SHA256SUMS.txt' | ForEach-Object {
    '{0}  {1}' -f (Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLower(), $_.Name
} | Set-Content (Join-Path $dist 'SHA256SUMS.txt') -Encoding ascii
Get-ChildItem $dist | Format-Table Name, Length -AutoSize
