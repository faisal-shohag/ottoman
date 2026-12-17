# Release: on a clean main with a "## <version>" section in CHANGELOG.md,
#   pwsh scripts/release.ps1 0.3.0      -> bumps Cargo.toml/Cargo.lock, commits "Release v0.3.0", tags v0.3.0
#   pwsh scripts/release.ps1 notes v0.3.0 -> prints that version's CHANGELOG section (used by the release workflow)
#   pwsh scripts/release.ps1 check v0.3.0 -> fails unless Cargo.toml has that version
# Then push with: git push --follow-tags
param([Parameter(Mandatory)][string]$cmd, [string]$arg)
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot -Parent)

function Get-Version { (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value }
function Get-Notes([string]$v) {
  $lines = Get-Content CHANGELOG.md
  $start = [array]::IndexOf($lines, "## $v")
  if ($start -lt 0) { throw "CHANGELOG.md has no '## $v' section" }
  $end = $start + 1
  while ($end -lt $lines.Count -and $lines[$end] -notmatch '^## ') { $end++ }
  ($lines[($start + 1)..($end - 1)] -join "`n").Trim()
}

switch ($cmd) {
  'notes' { Get-Notes $arg.TrimStart('v'); break }
  'check' {
    $v = Get-Version
    if ($arg -and $arg.TrimStart('v') -ne $v) { throw "Tag $arg does not match Cargo.toml version $v" }
    "Version $v"
    break
  }
  default {
    $v = $cmd
    if ($v -notmatch '^\d+\.\d+\.\d+$') { throw "Usage: release.ps1 <x.y.z> | notes <tag> | check [tag]" }
    if ((git rev-parse --abbrev-ref HEAD) -ne 'main') { throw 'Release from main' }
    if (git status --porcelain) { throw 'Working tree is not clean' }
    Get-Notes $v | Out-Null
    (Get-Content Cargo.toml -Raw) -replace '(?m)^version\s*=\s*"[^"]+"', "version = `"$v`"" | Set-Content Cargo.toml -NoNewline
    cargo update --workspace --offline
    if ($LASTEXITCODE) { throw 'cargo update failed' }
    git commit -am "Release v$v"
    git tag -a "v$v" -m "Ottoman v$v"
    "Tagged v$v. Push with: git push --follow-tags"
  }
}
