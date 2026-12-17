# Builds target\release\ottoman.exe and packs it into target\wix\Ottoman-<version>.msi with WiX 5 (pinned in
# .config\dotnet-tools.json; needs the .NET SDK).   pwsh scripts/build-msi.ps1
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
Push-Location $root
try {
  $version = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
  cargo build --release --locked
  if ($LASTEXITCODE) { throw 'cargo build failed' }
  dotnet tool restore
  if ($LASTEXITCODE) { throw 'dotnet tool restore failed' }
  New-Item -ItemType Directory -Force target\wix | Out-Null
  $msi = "target\wix\Ottoman-$version.msi"
  dotnet wix build wix\Product.wxs -arch x64 -d "Version=$version" -d "Exe=$root\target\release\ottoman.exe" -d "Root=$root" -o $msi
  if ($LASTEXITCODE) { throw 'wix build failed' }
  Write-Output $msi
} finally {
  Pop-Location
}
