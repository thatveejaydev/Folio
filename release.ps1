<#
Builds and packages Folio with Velopack.

  .\release.ps1            Build and package into dist\releases (nothing is uploaded).
                           Install the result with dist\releases\FolioApp-win-Setup.exe.
  .\release.ps1 -Publish   Also publish a GitHub release (tagged v<version>) in the Folio
                           repo, so installed copies pick the update up.

Before -Publish: bump `version` in Cargo.toml, commit and push to master (GitHub creates
the tag on master). Never edit or delete a published release; publish a higher version.
Needs: vpk (dotnet tool install -g vpk) and, for -Publish, `gh auth login` or GITHUB_TOKEN.
#>
param([switch]$Publish)
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

$Repo = 'https://github.com/thatveejaydev/folio'
# Folio 0.1.0-0.1.2 look for updates here. Releases are mirrored to it until one built with
# $Repo above has gone out; then set this to $null and archive that repo.
$BridgeRepo = 'https://github.com/thatveejaydev/folio-releases'
# Velopack installs to %LOCALAPPDATA%\<PackId>. Not "Folio": that folder holds the search index.
$PackId = 'FolioApp'
$Out = 'dist\releases'

$env:Path += ";$env:USERPROFILE\.dotnet\tools"
if (-not (Get-Command vpk -ErrorAction SilentlyContinue)) { throw 'vpk not found. Install it with: dotnet tool install -g vpk' }

$meta = cargo metadata --format-version 1 --no-deps | ConvertFrom-Json
$version = $meta.packages[0].version
$targetDir = $meta.target_directory
$tag = "v$version"

if ($Publish) {
    if (git status --porcelain) { throw 'Commit your changes first: a release must match a commit.' }
    if (git tag --list $tag) { throw "$tag was already released. Bump the version in Cargo.toml and commit." }
    git fetch origin master --quiet
    if ($LASTEXITCODE) { exit $LASTEXITCODE }
    if ((git rev-parse HEAD) -ne (git rev-parse origin/master)) { throw 'Push master first: GitHub tags the release on master.' }
    $token = $env:GITHUB_TOKEN
    if (-not $token) { $token = gh auth token }
    if (-not $token) { throw 'No GitHub token. Run gh auth login or set GITHUB_TOKEN.' }
}

Write-Host "== Building Folio $version"
cargo build --release
if ($LASTEXITCODE) { exit $LASTEXITCODE }

# Exactly what gets installed: the exe plus any MinGW runtime DLLs it links to.
$stage = 'dist\stage'
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force $stage | Out-Null
Copy-Item (Join-Path $targetDir 'release\folio.exe') $stage
$mingw = Split-Path (Get-Command gcc).Source
$dlls = objdump -p "$stage\folio.exe" | Select-String 'DLL Name: (\S+)' | ForEach-Object { $_.Matches[0].Groups[1].Value }
foreach ($dll in $dlls) {
    if (Test-Path "$mingw\$dll") {
        Copy-Item "$mingw\$dll" $stage
        Write-Host "   bundling $dll"
    }
}

# Release notes: commit subjects since the previous release.
$previous = git tag --list 'v*' --sort=-v:refname | Select-Object -First 1
$range = if ($previous) { "$previous..HEAD" } else { 'HEAD' }
$notes = 'dist\notes.md'
$lines = @(git log $range --pretty=format:'- %s' --no-merges)
Set-Content -Encoding utf8 $notes ((@("## Folio $version", '') + $lines) -join "`n")

# Start clean: a test package of the same version left here would make vpk refuse.
if (Test-Path $Out) { Remove-Item -Recurse -Force $Out }
New-Item -ItemType Directory -Force $Out | Out-Null
if ($Publish) {
    # The previous release lets vpk build a small delta update.
    Write-Host '== Fetching the previous release'
    # Until the Folio repo has a release, the previous one is in the bridge repo.
    $hasReleases = gh release list -R ($Repo -replace '^https://github.com/', '') --limit 1
    $from = if ($hasReleases -or -not $BridgeRepo) { $Repo } else { $BridgeRepo }
    vpk download github --repoUrl $from --token $token -o $Out
    if ($LASTEXITCODE) { exit $LASTEXITCODE }
}

Write-Host '== Packaging'
vpk pack -u $PackId -v $version -r win-x64 -p $stage -e folio.exe -o $Out `
    --packTitle Folio --packAuthors Folio -i assets\ferrule-open-fit.ico `
    --shortcuts StartMenuRoot --releaseNotes $notes
if ($LASTEXITCODE) { exit $LASTEXITCODE }

if (-not $Publish) {
    Write-Host "Packaged Folio $version in $Out (not published). Installer: $Out\$PackId-win-Setup.exe"
    exit 0
}

Write-Host '== Publishing'
foreach ($target in @($Repo, $BridgeRepo) | Where-Object { $_ }) {
    vpk upload github --repoUrl $target --token $token -o $Out --publish --tag $tag --releaseName "Folio $version"
    if ($LASTEXITCODE) { exit $LASTEXITCODE }
}

# GitHub created the tag on master (which is HEAD).
git fetch origin tag $tag --no-tags
Write-Host "Published Folio $version. Installed copies update from Settings > About."
