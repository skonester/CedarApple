# Puts FFmpeg into a staged Windows release, for the GPU converter (src/convert.rs):
#   <Stage>\ffmpeg\bin\ffmpeg.exe and its DLLs, <Stage>\licenses\FFmpeg-LICENSE.txt
#
#   pwsh packaging/windows/fetch-ffmpeg.ps1 -Stage <staged release folder>
#
# The build is FFmpeg-Builds' GPL "shared" one (the same one the Convert dialog
# downloads when no FFmpeg is found), checked against the SHA-256 GitHub
# publishes for it. It sits in its own folder so its DLLs never meet
# libmpv-2.dll beside the exe. ffplay and ffprobe are left out: the converter
# runs only ffmpeg.exe.
param(
    [Parameter(Mandatory)] [string] $Stage,
    [string] $Asset = "ffmpeg-master-latest-win64-gpl-shared.zip"
)
$ErrorActionPreference = "Stop"
$repo = "FFmpeg-Builds/FFmpeg-Builds"

$headers = @{ "User-Agent" = "CedarApple-release" }
if ($env:GITHUB_TOKEN) { $headers["Authorization"] = "Bearer $env:GITHUB_TOKEN" }
$release = Invoke-RestMethod -Headers $headers "https://api.github.com/repos/$repo/releases/latest"
$info = $release.assets | Where-Object name -eq $Asset | Select-Object -First 1
if (-not $info) { throw "No $Asset in the latest $repo release" }
if ($info.digest -notmatch '^sha256:([0-9a-fA-F]{64})$') { throw "No SHA-256 for $Asset" }
$digest = $Matches[1]
$url = $info.browser_download_url
if (-not $url.StartsWith("https://github.com/$repo/releases/download/")) { throw "Unexpected download address: $url" }

$work = Join-Path ([IO.Path]::GetTempPath()) ("cedar-ffmpeg-" + [guid]::NewGuid())
New-Item -ItemType Directory -Force $work | Out-Null
try {
    $zip = Join-Path $work $Asset
    Write-Host "Downloading $url"
    $ProgressPreference = "SilentlyContinue"
    Invoke-WebRequest -Headers $headers -Uri $url -OutFile $zip
    $actual = (Get-FileHash $zip -Algorithm SHA256).Hash
    if ($actual -ne $digest.ToUpper()) { throw "$Asset failed SHA-256 verification ($actual)" }

    Expand-Archive $zip -DestinationPath $work
    $top = Get-ChildItem $work -Directory | Select-Object -First 1
    $bin = Join-Path $Stage "ffmpeg\bin"
    Remove-Item -Recurse -Force (Join-Path $Stage "ffmpeg") -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Force $bin | Out-Null
    Get-ChildItem (Join-Path $top.FullName "bin") -File |
        Where-Object { $_.Name -notin "ffplay.exe", "ffprobe.exe" } |
        Copy-Item -Destination $bin

    $licenses = Join-Path $Stage "licenses"
    New-Item -ItemType Directory -Force $licenses | Out-Null
    $license = Join-Path $top.FullName "LICENSE.txt"
    if (Test-Path $license) { Copy-Item $license (Join-Path $licenses "FFmpeg-LICENSE.txt") }
    $version = (& (Join-Path $bin "ffmpeg.exe") -hide_banner -version | Select-Object -First 1)
    @(
        "FFmpeg ($version)"
        "Built by FFmpeg-Builds (https://github.com/$repo), file $Asset, sha256 $digest."
        "FFmpeg is licensed under the GPL (this build includes GPL components such as x264 and x265);"
        "see FFmpeg-LICENSE.txt. Source: https://github.com/FFmpeg/FFmpeg at the commit in the version above,"
        "and the build scripts at https://github.com/$repo."
    ) | Set-Content (Join-Path $licenses "FFmpeg-README.txt")

    if (-not (Test-Path (Join-Path $bin "ffmpeg.exe"))) { throw "ffmpeg.exe missing after unpacking" }
    Write-Host "FFmpeg: $version"
    Get-ChildItem $bin | Format-Table Name, Length
}
finally {
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
