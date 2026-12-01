Param(
  [string]$CrateDir = "livekit_ffi",
  [string]$OutDir = "artifacts/notices"
)

# Generates THIRD_PARTY_LICENSES_RUST.md for the crates compiled into the
# windows-msvc DLL, and fails when cargo-about cannot resolve a licence. A crate
# with a licence that is not listed under `accepted` in livekit_ffi/about.toml
# is an error on purpose: a person reviews it before it ships.
#
# Needs cargo-about (https://github.com/EmbarkStudios/cargo-about).

$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent (Split-Path -Parent $PSCommandPath)
if (-not (Test-Path $CrateDir)) { $CrateDir = Join-Path $RepoRoot $CrateDir }
if (-not (Test-Path $CrateDir)) { throw "[rust-licenses] Crate directory not found: $CrateDir" }
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$Out = Join-Path (Resolve-Path $OutDir) "THIRD_PARTY_LICENSES_RUST.md"

Push-Location $CrateDir
try {
  cargo about generate --locked --features with_livekit --fail about.hbs -o $Out
  if ($LASTEXITCODE -ne 0) { throw "[rust-licenses] cargo about failed (exit $LASTEXITCODE); see the licence error above." }

  # Apache-2.0 section 4(d): a dependency's NOTICE file travels with the
  # binary. cargo-about does not collect them, so append any NOTICE* file found
  # in the packages the windows-msvc build resolves (build dependencies
  # included, which over-includes rather than misses).
  $meta = cargo metadata --format-version 1 --locked --features with_livekit --filter-platform x86_64-pc-windows-msvc | ConvertFrom-Json
  if ($LASTEXITCODE -ne 0) { throw "[rust-licenses] cargo metadata failed (exit $LASTEXITCODE)" }
  $resolved = @{}
  foreach ($n in $meta.resolve.nodes) { $resolved[$n.id] = $true }

  $sections = @()
  foreach ($p in ($meta.packages | Where-Object { $resolved.ContainsKey($_.id) } | Sort-Object name, version)) {
    $dir = Split-Path -Parent $p.manifest_path
    foreach ($f in (Get-ChildItem -LiteralPath $dir -File -ErrorAction SilentlyContinue | Where-Object { $_.Name -match '^NOTICES?(\..+)?$' })) {
      $sections += "### $($p.name) $($p.version) ($($f.Name))`n`n``````text`n$([IO.File]::ReadAllText($f.FullName).TrimEnd())`n```````n"
    }
  }

  $tail = "`n---`n`n## NOTICE files shipped by dependencies`n`nReproduced as required by Apache-2.0 section 4(d).`n`n"
  if ($sections.Count -eq 0) { $tail += "None of the dependencies ship a NOTICE file.`n" } else { $tail += ($sections -join "`n") }
  [IO.File]::AppendAllText($Out, $tail)
  Write-Host "[rust-licenses] Wrote $Out ($($sections.Count) dependency NOTICE file(s))"
}
finally { Pop-Location }
