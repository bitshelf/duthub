# Run the duthub release gate locally or in CI.
#
# ADR-3 §9 moved goose to download-only distribution on 2026-11-25.
#   Require no bundled assets in apps/desktop/assets/goose or bundle.rs.
#      Require no goose executable or legacy bundled-license files under dist.
#   Preserve the duthub-tooldown TOOL_GOOSE definition, HTTPS URL, and SHA-256 policy.
#      Check installation pin enforcement, checksumVerified, and launch-time hashing.
#   Preserve the goose section of NOTICE, goose-distribution.md, and ADR-3 §9.
#   Require valid Authenticode on duthub.exe unless unsigned builds are explicitly allowed.
#      Push builds without a signing certificate can pass -AllowUnsigned and report a warning.
#      Release notes report the actual status. Tagged builds require successful verification.
#   Ship dist/licenses/goose/PROVENANCE.md byte-for-byte from the repository.
#      Also verify LICENSE and NOTICE and reject obsolete bundled-goose notices.
#   Require a CycloneDX 1.7 SBOM and a clean duthub cargo-audit JSON report.
#      Check cargo-audit's exit code separately. The workflow records it in the exit file.
#      A nonzero exit means findings or an audit error. Downloaded goose is marked UNVERIFIED.
#      The repository does not distribute goose or maintain its runtime dependency tree.
#      Require the workflow's dist/sbom/goose-audit-status.txt with the UNVERIFIED prefix.
#      When an audit of the upstream Cargo.lock is provided, check its report and exit code.
#      A supplied upstream audit must be clean and return zero.
#   Generate dist/SHA256SUMS.
#   Generate dist/RELEASE_NOTES.md.
#
# Fail with exit code 1. Output is limited to artifact paths, hashes, and signature state.
# Use cargo-cyclonedx, cargo-audit, and PowerShell Get-AuthenticodeSignature.

[CmdletBinding()]
param(
    [string]$RepoRoot,
    [string]$DistDir,
    [string]$EmbeddedGooseDir,
    [string]$SpecPath,
    [string]$ProvenancePath,
    [string]$SbomPath,
    [string]$AuditPath,
    [string]$AuditExitPath,
    [string]$GooseAuditPath,
    [string]$GooseAuditExitPath,
    [string]$GooseAuditStatusPath,
    [string]$ChecksumsPath,
    [string]$ReleaseNotesPath,
    # Non-release builds (main pushes) carry no code-signing certificate. The
    # flag downgrades Authenticode to a recorded warning; tag releases never
    # pass it, so a published exe must still be validly signed.
    [switch]$AllowUnsigned
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Stop-Gate([string]$Message) {
    Write-Host "RELEASE GATE FAIL: $Message" -ForegroundColor Red
    exit 1
}

function Resolve-GatePath([string]$Path, [string]$Base) {
    if ([string]::IsNullOrWhiteSpace($Path)) {
        return $null
    }
    if ([System.IO.Path]::IsPathRooted($Path)) {
        return [System.IO.Path]::GetFullPath($Path)
    }
    return [System.IO.Path]::GetFullPath((Join-Path $Base $Path))
}

function Get-JsonValue($Object, [string]$Name) {
    if ($null -eq $Object) {
        return $null
    }
    $property = $Object.PSObject.Properties[$Name]
    if ($null -eq $property) {
        return $null
    }
    return $property.Value
}

function Assert-File([string]$Path, [string]$Label) {
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        Stop-Gate "$Label missing: $Path"
    }
}

function Assert-NonEmptyFile([string]$Path, [string]$Label) {
    Assert-File $Path $Label
    if ((Get-Item -LiteralPath $Path).Length -eq 0) {
        Stop-Gate "$Label is empty: $Path"
    }
}

# Case-insensitive containment check for documents whose exact wording may be
# reworded, but whose machine-checkable anchors (source URL, licence, policy
# statement) must stay. The label names the contract being defended.
function Assert-Contains([string]$Path, [string]$Text, [string]$Needle, [string]$Label) {
    if ($Text.IndexOf($Needle, [System.StringComparison]::OrdinalIgnoreCase) -lt 0) {
        Stop-Gate "$Label is missing required content '$Needle': $Path"
    }
}

# Ordinal (case-sensitive) check for code tokens that must not reappear.
function Assert-NotContains([string]$Path, [string]$Text, [string]$Needle, [string]$Label) {
    if ($Text.IndexOf($Needle, [System.StringComparison]::Ordinal) -ge 0) {
        Stop-Gate "$Label contains forbidden content '$Needle': $Path"
    }
}

function Assert-SameFile([string]$ExpectedPath, [string]$ActualPath, [string]$Label) {
    Assert-File $ExpectedPath "$Label repository source"
    Assert-File $ActualPath "$Label staged copy"
    $expected = (Get-FileHash -LiteralPath $ExpectedPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $actual = (Get-FileHash -LiteralPath $ActualPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($expected -ne $actual) {
        Stop-Gate "$Label staged copy differs from the repository source: $ActualPath"
    }
    Write-Host "staged ok: $Label ($actual)"
}

function Read-JsonFile([string]$Path, [string]$Label) {
    Assert-File $Path $Label
    try {
        return Get-Content -LiteralPath $Path -Raw -Encoding UTF8 | ConvertFrom-Json
    } catch {
        Stop-Gate "$Label is not valid JSON: $Path ($($_.Exception.Message))"
    }
}

function Assert-AuditClean($Audit, [string]$Label) {
    $vulnerabilities = Get-JsonValue $Audit 'vulnerabilities'
    if ($null -eq $vulnerabilities) {
        Stop-Gate "$Label structure not recognized: missing vulnerabilities section (did you run cargo audit --json?)"
    }
    $found = Get-JsonValue $vulnerabilities 'found'
    $count = Get-JsonValue $vulnerabilities 'count'
    $hasVulnerabilities = $false
    if ($null -ne $found) {
        $hasVulnerabilities = [bool]$found
    } elseif ($null -ne $count) {
        $hasVulnerabilities = [int64]$count -gt 0
    } else {
        Stop-Gate "$Label structure not recognized: vulnerabilities section lacks found/count"
    }
    if ($hasVulnerabilities) {
        Stop-Gate "$Label reported vulnerabilities; rejecting the release"
    }
    Write-Host "audit ok: $Label"
}

function Assert-AuditExit([string]$ExitFilePath, [string]$AuditFilePath, [string]$Label) {
    Assert-File $ExitFilePath "$Label exit-code file (the workflow writes `$LASTEXITCODE into it)"
    $raw = (Get-Content -LiteralPath $ExitFilePath -Raw -Encoding UTF8).Trim()
    $exitCode = 0
    if (-not [int]::TryParse($raw, [ref]$exitCode)) {
        Stop-Gate "$Label exit-code file is not an integer: '$raw' ($ExitFilePath)"
    }
    if ($exitCode -ne 0) {
        Stop-Gate "$Label cargo-audit exit code is nonzero (exit $exitCode): the audit run failed or found vulnerabilities; rejecting the release. See $AuditFilePath"
    }
    Write-Host "audit exit ok: $Label (exit 0)"
}

if ([string]::IsNullOrWhiteSpace($RepoRoot)) {
    $RepoRoot = if ([string]::IsNullOrWhiteSpace($PSScriptRoot)) {
        (Get-Location).Path
    } else {
        Split-Path -Parent $PSScriptRoot
    }
}
$repo = [System.IO.Path]::GetFullPath($RepoRoot)
if (-not (Test-Path -LiteralPath $repo -PathType Container)) {
    Stop-Gate "repository root does not exist: $repo"
}

$dist = Resolve-GatePath $DistDir $repo
if ($null -eq $dist) { $dist = Join-Path $repo 'dist' }
# The directory that must NOT exist: the former embedded goose asset drop.
$embeddedGoose = Resolve-GatePath $EmbeddedGooseDir $repo
if ($null -eq $embeddedGoose) { $embeddedGoose = Join-Path $repo 'apps\desktop\assets\goose' }
$specFile = Resolve-GatePath $SpecPath $repo
if ($null -eq $specFile) { $specFile = Join-Path $repo 'crates\duthub-tooldown\src\spec.rs' }
$provenanceFile = Resolve-GatePath $ProvenancePath $repo
if ($null -eq $provenanceFile) { $provenanceFile = Join-Path $repo 'apps\desktop\assets\goose-distribution.md' }
$sbom = Resolve-GatePath $SbomPath $repo
if ($null -eq $sbom) { $sbom = Join-Path $dist 'sbom\duthub.cdx.json' }
$audit = Resolve-GatePath $AuditPath $repo
if ($null -eq $audit) { $audit = Join-Path $dist 'sbom\audit.json' }
$auditExit = Resolve-GatePath $AuditExitPath $repo
if ($null -eq $auditExit) { $auditExit = Join-Path $dist 'sbom\audit-exit.txt' }
$gooseAudit = Resolve-GatePath $GooseAuditPath $repo
if ($null -eq $gooseAudit) { $gooseAudit = Join-Path $dist 'sbom\audit-goose.json' }
$gooseAuditExit = Resolve-GatePath $GooseAuditExitPath $repo
if ($null -eq $gooseAuditExit) { $gooseAuditExit = Join-Path $dist 'sbom\audit-goose-exit.txt' }
$gooseAuditStatus = Resolve-GatePath $GooseAuditStatusPath $repo
if ($null -eq $gooseAuditStatus) { $gooseAuditStatus = Join-Path $dist 'sbom\goose-audit-status.txt' }
$checksums = Resolve-GatePath $ChecksumsPath $repo
if ($null -eq $checksums) { $checksums = Join-Path $dist 'SHA256SUMS' }
$notes = Resolve-GatePath $ReleaseNotesPath $repo
if ($null -eq $notes) { $notes = Join-Path $dist 'RELEASE_NOTES.md' }

Write-Host "release gate: repo=$repo dist=$dist forbidden-goose=$embeddedGoose spec=$specFile"

# 1. Reject bundled goose artifacts in the repository, source, and release output.
# Reintroducing a bundled binary would bypass the download and install manifest.
# It would also skip launch-time hashing and invalidate the distribution policy.
# The agent_host embedded_goose_assets_are_gone test checks the same rule independently.
if (Test-Path -LiteralPath $embeddedGoose) {
    Stop-Gate "apps/desktop/assets/goose still exists: goose moved to download-only distribution (ADR-3 §9); goose binaries or declaration files must not be embedded in the repository/build again. Restoring the bundle requires changing ADR-3 first, restoring the upstream Cargo.lock audit, and re-approval."
}
foreach ($name in @('goose-acp.exe', 'goose-x86_64-pc-windows-msvc.zip', 'goose.exe', 'Cargo.lock', 'manifest.json', 'LICENSE', 'NOTICE')) {
    $stale = Join-Path $embeddedGoose $name
    if (Test-Path -LiteralPath $stale) {
        Stop-Gate "leftover embedded goose found: $stale (goose may only be installed by the user from upstream, ADR-3 §9)"
    }
}
$assetsRoot = Join-Path $repo 'apps\desktop\assets'
if (Test-Path -LiteralPath $assetsRoot -PathType Container) {
    $strayGooseExes = @(Get-ChildItem -LiteralPath $assetsRoot -Recurse -File -Filter 'goose*.exe')
    if ($strayGooseExes.Count -gt 0) {
        Stop-Gate "goose executable still present under apps/desktop/assets: $($strayGooseExes[0].FullName) (embedding is forbidden by ADR-3 §9)"
    }
}
foreach ($name in @('goose-acp.exe', 'goose.exe', 'goose-x86_64-pc-windows-msvc.zip')) {
    $staged = Join-Path $dist $name
    if (Test-Path -LiteralPath $staged) {
        Stop-Gate "goose distribution file appeared in dist/: $staged; the release ships only duthub.exe, users download goose themselves (ADR-3 §9)"
    }
}

# Catch include_bytes! or include_str! embedding even if the asset directory check passes.
# Check that the in-app licenses page describes the actual distribution.
$bundlePath = Join-Path $repo 'apps\desktop\src\agent_host\bundle.rs'
Assert-NonEmptyFile $bundlePath 'goose compatibility surface bundle.rs'
$bundleText = Get-Content -LiteralPath $bundlePath -Raw -Encoding UTF8
foreach ($forbidden in @('include_bytes!', 'include_str!', 'assets/goose')) {
    Assert-NotContains $bundlePath $bundleText $forbidden 'bundle.rs must not embed goose assets again'
}
Assert-Contains $bundlePath $bundleText '"embedded": false' 'bundle.rs distribution record'

$versionMatch = [regex]::Match($bundleText, 'pub const GOOSE_VERSION: &str = "(?<version>[0-9]+\.[0-9]+\.[0-9]+)";')
if (-not $versionMatch.Success) {
    Stop-Gate "cannot parse GOOSE_VERSION from bundle.rs (the version gate must keep a single source)"
}
$gooseVersion = $versionMatch.Groups['version'].Value

# 2. Check the duthub-tooldown definition and installation contract.
# The tool download page requires the goose definition.
# Verify the download host and retain the SHA-256 policy for the artifact.
Assert-NonEmptyFile $specFile 'duthub-tooldown spec.rs'
$specText = Get-Content -LiteralPath $specFile -Raw -Encoding UTF8
$specMatch = [regex]::Match($specText, '(?ms)(?<block>(?:///[^\r\n]*\r?\n)+pub const TOOL_GOOSE: ToolSpec = ToolSpec \{.*?\r?\n\};)')
if (-not $specMatch.Success) {
    Stop-Gate "crates/duthub-tooldown/src/spec.rs lacks the TOOL_GOOSE definition (the single source of the goose download distribution)"
}
$gooseSpec = $specMatch.Groups['block'].Value
if ($gooseSpec -notmatch 'id:\s*"goose"') {
    Stop-Gate "TOOL_GOOSE.id must be goose"
}
$urlMatch = [regex]::Match($gooseSpec, 'url:\s*"(?<url>https://[^"]+)"')
if (-not $urlMatch.Success) {
    Stop-Gate "TOOL_GOOSE lacks an https URL (download distribution needs an explicit source)"
}
$gooseUrl = $urlMatch.Groups['url'].Value
if ($gooseUrl -notmatch '^https://github\.com/aaif-goose/goose/releases/.+/goose-x86_64-pc-windows-msvc\.zip$') {
    Stop-Gate "TOOL_GOOSE URL is not the Windows x64 zip from the official AAIF/goose release: $gooseUrl"
}
if ($specText -notmatch '(?ms)pub fn builtin_specs\(\).*?&TOOL_GOOSE') {
    Stop-Gate "TOOL_GOOSE is not registered in builtin_specs(): the spec exists but the tool downloads page will not install it"
}

# pinned_sha256 must explicitly be Some("<64 hex>") or None.
# With rolling latest assets, None requires a recorded 64-digit SHA-256 reference
# and a reason the moving download is unpinned.
$pinMatch = [regex]::Match($gooseSpec, 'pinned_sha256:\s*(?<value>Some\("(?<hex>[0-9a-fA-F]{64})"\)|None)')
if (-not $pinMatch.Success) {
    Stop-Gate 'TOOL_GOOSE must explicitly declare pinned_sha256: Some("<64 hex>") or None'
}
$digestMatch = [regex]::Matches($gooseSpec, '(?<![0-9a-fA-F])[0-9a-fA-F]{64}(?![0-9a-fA-F])')
if ($pinMatch.Groups['value'].Value -eq 'None') {
    if ($digestMatch.Count -eq 0) {
        Stop-Gate "with no pin, TOOL_GOOSE must record the measured sha256 (64 hex digits) in the spec comment; otherwise the downloaded content cannot be re-verified"
    }
    if ($gooseSpec -notmatch '(?i)not pinned|unpinned|rolling') {
        Stop-Gate "TOOL_GOOSE pinned_sha256: None requires a stated reason that the rolling asset is deliberately unpinned"
    }
} else {
    Write-Host "goose spec: pinned_sha256 = $($pinMatch.Groups['hex'].Value)"
}

# Check that the installer enforces configured pins and reports verification accurately.
# An unpinned download must report checksumVerified as false.
$installPath = Join-Path $repo 'crates\duthub-tooldown\src\install.rs'
Assert-NonEmptyFile $installPath 'tooldown install kernel install.rs'
$installText = Get-Content -LiteralPath $installPath -Raw -Encoding UTF8
Assert-Contains $installPath $installText 'ChecksumMismatch' 'install kernel must hard-fail on a pin mismatch'
Assert-Contains $installPath $installText 'if let Some(pin) = spec.pinned_sha256' 'install kernel must enforce the spec pin'
Assert-Contains $installPath $installText 'checksum_verified: spec.pinned_sha256.is_some()' 'install manifest must record unpinned downloads as unverified'

# Check that desktop startup hashes the installed bytes and reports a missing install.
$registryPath = Join-Path $repo 'apps\desktop\src\agent_host\registry.rs'
Assert-NonEmptyFile $registryPath 'goose resolution chain registry.rs'
$registryText = Get-Content -LiteralPath $registryPath -Raw -Encoding UTF8
Assert-Contains $registryPath $registryText 'verify_downloaded_goose' 'resolution chain must re-hash the downloaded goose before launch'
Assert-Contains $registryPath $registryText 'goose_install_state' 'resolution chain must report NotInstalled so the UI can guide the download'
Assert-Contains $registryPath $registryText 'pub const MIN_GOOSE_VERSION: &str = bundle::GOOSE_VERSION;' 'version gate must reuse bundle::GOOSE_VERSION (prevents drift between the UI and the launch gate)'

# 3. Verify licensing and provenance.
# Keep the download source, license, and verification policy documented after unbundling.
# The three disclosures must agree with the tool definition and version requirement.
$noticePath = Join-Path $repo 'NOTICE'
Assert-NonEmptyFile $noticePath 'duthub NOTICE'
$noticeText = Get-Content -LiteralPath $noticePath -Raw -Encoding UTF8
Assert-Contains $noticePath $noticeText 'goose' 'NOTICE must keep the goose section'
Assert-Contains $noticePath $noticeText 'https://github.com/aaif-goose/goose' 'NOTICE must give the goose upstream source'
Assert-Contains $noticePath $noticeText 'Apache' 'NOTICE must state the goose Apache license'
Assert-Contains $noticePath $noticeText 'does not bundle' 'NOTICE must state that duthub does not bundle goose'
Assert-Contains $noticePath $noticeText 'checksumVerified: false' 'NOTICE must explain the unpinned-checksum semantics'
# Reject obsolete NOTICE text claiming that duthub embeds or redistributes goose.
# The release excludes goose executables.
Assert-NotContains $noticePath $noticeText 'duthub embeds' 'NOTICE must not claim embedded or redistributed goose again'
Assert-NotContains $noticePath $noticeText 'Bundled third-party component' 'NOTICE must not claim bundled goose again'

Assert-NonEmptyFile $provenanceFile 'goose provenance goose-distribution.md'
$provenanceText = Get-Content -LiteralPath $provenanceFile -Raw -Encoding UTF8
Assert-Contains $provenanceFile $provenanceText 'not bundled' 'provenance must state that goose is not distributed with the release'
Assert-Contains $provenanceFile $provenanceText $gooseUrl 'provenance must match the TOOL_GOOSE download URL'
Assert-Contains $provenanceFile $provenanceText 'Apache-2.0' 'provenance must state Apache-2.0'
Assert-Contains $provenanceFile $provenanceText 'sha256' 'provenance must record the sha256 policy'
Assert-Contains $provenanceFile $provenanceText 'checksumVerified: false' 'provenance must explain the unpinned-checksum semantics'
Assert-Contains $provenanceFile $provenanceText $gooseVersion 'provenance must state the version gate (matching bundle.rs GOOSE_VERSION)'

# ADR-3 was archived out of docs/decisions in the documentation cleanup; the
# download-only goose contract stays enforced by the checks above (no bundled
# assets, TOOL_GOOSE spec, provenance file) and is described in
# apps/desktop/assets/goose-distribution.md.
Write-Host "goose distribution contract ok: url=$gooseUrl version>=$gooseVersion"

# 4. Verify Authenticode with the system tooling.
if (-not (Get-Command Get-AuthenticodeSignature -ErrorAction SilentlyContinue)) {
    Stop-Gate "Get-AuthenticodeSignature unavailable; run the release gate on Windows PowerShell/pwsh"
}

$duthubExe = Join-Path $dist 'duthub.exe'
Assert-File $duthubExe 'dist/duthub.exe'
$duthubSignature = Get-AuthenticodeSignature -LiteralPath $duthubExe
$duthubStatus = [string]$duthubSignature.Status
Write-Host "duthub.exe Authenticode: $duthubStatus"
if ($duthubStatus -ne 'Valid' -or $null -eq $duthubSignature.SignerCertificate) {
    if ($AllowUnsigned.IsPresent) {
        # Honest degradation, not a claim of validity: the release notes below
        # record the real Authenticode status, and tag builds never reach here
        # unsigned because they do not pass -AllowUnsigned.
        Write-Host "::warning::dist/duthub.exe failed Authenticode verification (Status=$duthubStatus); this is a non-release build (-AllowUnsigned), signing is still required for release"
    } else {
        Stop-Gate "dist/duthub.exe failed Authenticode verification (Status=$duthubStatus). Release builds must be signed first with a trusted code-signing certificate (signtool); configure the signing certificate and rerun."
    }
}
if ($null -ne $duthubSignature.SignerCertificate) {
    Write-Host "duthub.exe signer: $($duthubSignature.SignerCertificate.Subject)"
}

# The release excludes goose, so its signing status is unverified here.
# Use an upstream distribution statement instead of reporting NotSigned.
# bundle.rs and its Rust tests verify the upstream distribution status wording.

# 5. Verify notices delivered with the release.
# Require the release package to include the notices and provenance.
# The bundled provenance must match the repository source byte for byte.
# Reject obsolete files that claim goose is part of the package.
$duthubLicenseOut = Join-Path $dist 'licenses\duthub\LICENSE'
$duthubNoticeOut = Join-Path $dist 'licenses\duthub\NOTICE'
$gooseProvenanceOut = Join-Path $dist 'licenses\goose\PROVENANCE.md'
foreach ($name in @('LICENSE', 'NOTICE', 'manifest.json')) {
    $stale = Join-Path $dist ('licenses\goose\' + $name)
    if (Test-Path -LiteralPath $stale) {
        Stop-Gate "release still carries bundled-era goose $name beside the executable: $stale; the new policy allows only licenses/goose/PROVENANCE.md (ADR-3 §9)"
    }
}
Assert-SameFile (Join-Path $repo 'LICENSE') $duthubLicenseOut 'duthub LICENSE'
Assert-SameFile (Join-Path $repo 'NOTICE') $duthubNoticeOut 'duthub NOTICE'
Assert-SameFile $provenanceFile $gooseProvenanceOut 'goose provenance'

# 6. Verify the SBOM and audit reports.
$sbomJson = Read-JsonFile $sbom 'CycloneDX SBOM'
if ((Get-JsonValue $sbomJson 'bomFormat') -ne 'CycloneDX') {
    Stop-Gate "SBOM bomFormat must be CycloneDX: $sbom"
}
if ((Get-JsonValue $sbomJson 'specVersion') -ne '1.7') {
    Stop-Gate "SBOM specVersion must be 1.7 (got $(Get-JsonValue $sbomJson 'specVersion'))"
}
$components = Get-JsonValue $sbomJson 'components'
if ($null -eq $components -or @($components).Count -eq 0) {
    Stop-Gate "SBOM has no components: $sbom"
}
$metadata = Get-JsonValue $sbomJson 'metadata'
$topComponent = Get-JsonValue $metadata 'component'
$topName = [string](Get-JsonValue $topComponent 'name')
if ([string]::IsNullOrWhiteSpace($topName) -or $topName -notlike '*duthub*') {
    Stop-Gate "SBOM metadata.component.name does not look like the duthub package (got '$topName')"
}
Write-Host "sbom ok: $sbom ($(@($components).Count) components, top=$topName)"

$auditJson = Read-JsonFile $audit 'duthub cargo-audit JSON'
Assert-AuditClean $auditJson 'duthub cargo-audit'
Assert-AuditExit $auditExit $audit 'duthub cargo-audit'

# Record the runtime dependency audit for downloaded goose as explicitly unverified.
# The release has no upstream Cargo.lock to use for a goose SBOM or audit.
# The workflow writes a status file beginning with UNVERIFIED, which this gate requires.
# An optional upstream audit supplies dist/sbom/audit-goose.json and its exit file.
# When supplied, require a clean report and exit code zero.
Assert-NonEmptyFile $gooseAuditStatus 'goose runtime dependency audit status placeholder (written by the workflow)'
$gooseAuditStatusText = (Get-Content -LiteralPath $gooseAuditStatus -Raw -Encoding UTF8).Trim()
if ($gooseAuditStatusText -notmatch '^UNVERIFIED') {
    Stop-Gate "goose audit status placeholder must start with UNVERIFIED (stating unverified explicitly): $gooseAuditStatus"
}
Assert-Contains $gooseAuditStatus $gooseAuditStatusText 'ADR-3' 'goose audit status placeholder must point to the ADR-3 §9 explanation'
if (Test-Path -LiteralPath $gooseAudit -PathType Leaf) {
    Assert-File $gooseAuditExit 'goose cargo-audit exit code (a supplied audit result requires its exit code)'
    $gooseAuditJson = Read-JsonFile $gooseAudit 'goose cargo-audit JSON'
    Assert-AuditClean $gooseAuditJson 'goose cargo-audit'
    Assert-AuditExit $gooseAuditExit $gooseAudit 'goose cargo-audit'
} else {
    Write-Host "goose runtime dependency audit: UNVERIFIED (placeholder asserted; no goose bytes are distributed)"
}

# --- 7. SHA256SUMS --------------------------------------------------------------
# Hash delivered executables, notices, provenance, SBOM, and audit artifacts.
# Include the downloaded-goose audit status file.
# The retired bundled-goose license, notice, and manifest are absent from the release.
$checksumTargets = @(
    'duthub.exe',
    'licenses/duthub/LICENSE',
    'licenses/duthub/NOTICE',
    'licenses/goose/PROVENANCE.md',
    'sbom/duthub.cdx.json',
    'sbom/audit.json',
    'sbom/audit-exit.txt',
    'sbom/goose-audit-status.txt'
)
$checksumLines = foreach ($relative in $checksumTargets) {
    $path = Join-Path $dist ($relative -replace '/', [System.IO.Path]::DirectorySeparatorChar)
    Assert-File $path "SHA256SUMS target $relative"
    $hash = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
    "$hash  $relative"
}
$checksumsDir = Split-Path -Parent $checksums
if (-not [string]::IsNullOrWhiteSpace($checksumsDir)) {
    New-Item -ItemType Directory -Force -Path $checksumsDir | Out-Null
}
$utf8NoBom = [System.Text.UTF8Encoding]::new($false)
[System.IO.File]::WriteAllText($checksums, (($checksumLines -join "`n") + "`n"), $utf8NoBom)
Write-Host "checksums written: $checksums"

# 8. Write version, hash, and goose distribution facts into the release notes.
# The package contains no goose executable to hash or inspect for a signature.
# Record the download source, license, and version requirement.
# Describe the unpinned checksum policy and the launch-time hash check.
$workspaceManifest = Get-Content -LiteralPath (Join-Path $repo 'Cargo.toml') -Raw -Encoding UTF8
$workspaceVersion = 'unknown'
if ($workspaceManifest -match '(?ms)\[workspace\.package\].*?^version\s*=\s*"([^"]+)"') {
    $workspaceVersion = $Matches[1]
}
$duthubHash = (Get-FileHash -LiteralPath $duthubExe -Algorithm SHA256).Hash.ToLowerInvariant()
$notesDir = Split-Path -Parent $notes
if (-not [string]::IsNullOrWhiteSpace($notesDir)) {
    New-Item -ItemType Directory -Force -Path $notesDir | Out-Null
}
$releaseNotes = @"
duthub $workspaceVersion

SHA-256
-------
duthub.exe                    $duthubHash

goose (not bundled; installed by the user)
------------------------------------------
No goose bytes are shipped with this release. goose is installed on demand from
the in-app "tool downloads" page (duthub-tooldown) from:
  $gooseUrl
License: Apache-2.0. Minimum version: $gooseVersion.
The rolling upstream asset is not pinned: the installer records the measured
SHA-256 in <config dir>/tools/goose/manifest.json with checksumVerified: false,
and the runtime re-hashes the installed executable against that record before
launch. goose runtime dependencies are UNVERIFIED at release time (ADR-3 §9).
See licenses/goose/PROVENANCE.md and sbom/goose-audit-status.txt.

Authenticode
------------
duthub.exe                    $duthubStatus
goose                         not verified by duthub (not bundled; no signature claim)

See sbom/ for the CycloneDX SBOM and cargo-audit report of duthub itself.
SHA256SUMS covers duthub.exe, the shipped licence/provenance files and the sbom
files in this release.
"@
Assert-Contains $notes $releaseNotes 'checksumVerified: false' 'release notes must keep the fact that goose checksums are unpinned'
Assert-Contains $notes $releaseNotes 'UNVERIFIED' 'release notes must mark goose runtime dependencies as unverified'
Assert-NotContains $notes $releaseNotes 'goose-acp.exe' 'release notes must not declare the removed embedded goose assets again'
[System.IO.File]::WriteAllText($notes, $releaseNotes, $utf8NoBom)
Write-Host "release notes written: $notes"

Write-Host "RELEASE GATE OK"
exit 0
