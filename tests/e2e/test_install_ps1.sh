#!/usr/bin/env bash
# test_install_ps1.sh - Targeted behavioral checks for install.ps1 helper logic

E2E_SUITE="install_ps1"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../../scripts/e2e_lib.sh
source "${SCRIPT_DIR}/../../scripts/e2e_lib.sh"

e2e_init_artifacts
e2e_banner "PowerShell Installer Helper Suite"

if ! command -v pwsh >/dev/null 2>&1; then
    if [ "${AM_E2E_INSTALL_PS1_REQUIRE_PWSH:-0}" = "1" ] || [ -n "${AM_E2E_INSTALL_PS1_PORTABLE_VERSION:-}" ]; then
        e2e_case_banner "0) PowerShell runtime is available"
        e2e_fail "pwsh is required for the strict install.ps1 lane"
        e2e_summary
        exit 1
    fi
    e2e_skip "pwsh not found; skipping install.ps1 helper checks"
    e2e_summary
    exit 0
fi

WORK="$(e2e_mktemp "e2e_install_ps1")"
INSTALL_PS1="${SCRIPT_DIR}/../../install.ps1"

run_pwsh_case() {
    local case_id="$1"
    local case_title="$2"
    local body="$3"
    local ps_file="${WORK}/${case_id}.ps1"
    local out_file="${WORK}/${case_id}.out"
    local out rc last_line

    cat > "${ps_file}" <<'PS_SCRIPT'
param([string]$InstallPath)
Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
PS_SCRIPT
    printf '%s\n' "$body" >> "${ps_file}"
    # pwsh -File can exit zero on Ctrl+C before the assertions finish.
    printf '%s\n' 'Write-Output "AM_INSTALL_PS1_CASE_COMPLETED"' >> "${ps_file}"

    set +e
    pwsh -NoLogo -NoProfile -File "${ps_file}" "${INSTALL_PS1}" >"${out_file}" 2>&1
    rc=$?
    set -e

    out="$(cat "${out_file}" 2>/dev/null || true)"
    e2e_save_artifact "${case_id}.out.txt" "${out}"

    last_line="${out##*$'\n'}"
    if [ "$rc" -ne 0 ]; then
        e2e_fail "${case_title}" "pwsh exit 0" "pwsh exit ${rc}"
        if [ -n "$out" ]; then
            printf '%s\n' "$out"
        fi
    elif [ "${last_line%$'\r'}" != AM_INSTALL_PS1_CASE_COMPLETED ]; then
        e2e_fail "${case_title}" "completed PowerShell case" "exit 0 without completion marker"
    else
        e2e_pass "${case_title}"
    fi
}

e2e_case_banner "1) install.ps1 parses cleanly"
run_pwsh_case \
    "case_01_parse" \
    "PowerShell parser has zero errors" \
'
$tokens = $null
$errors = $null
[void][System.Management.Automation.Language.Parser]::ParseFile(
    $InstallPath,
    [ref]$tokens,
    [ref]$errors
)
if ($errors.Count -gt 0) {
    $errors | ForEach-Object { Write-Error $_.Message }
    throw "parse errors detected"
}
'

e2e_case_banner "2) Release and Cosign version contracts are exact and fail closed"
run_pwsh_case \
    "case_02_version_contracts" \
    "Get-ReleaseContract and Assert-SafeCosignVersion reject ambiguous identities" \
'
$tokens = $null
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile(
    $InstallPath,
    [ref]$tokens,
    [ref]$errors
)
if ($errors.Count -gt 0) {
    throw "failed to parse install.ps1"
}
function Load-InstallFunction([string]$Name) {
    $fnAst = $ast.FindAll({
        param($node)
        $node -is [System.Management.Automation.Language.FunctionDefinitionAst]
    }, $true) | Where-Object { $_.Name -eq $Name } | Select-Object -First 1
    if ($null -eq $fnAst) {
        throw "function not found: $Name"
    }
    Invoke-Expression ("function global:{0} {1}" -f $Name, $fnAst.Body.Extent.Text)
}
Load-InstallFunction "Get-ReleaseContract"
Load-InstallFunction "Assert-SafeCosignVersion"
$boundary = $ast.Find({
    param($node)
    $node -is [System.Management.Automation.Language.AssignmentStatementAst] -and
        $node.Left -is [System.Management.Automation.Language.VariableExpressionAst] -and
        $node.Left.VariablePath.UserPath -ceq "MinisignTrustMinVersion"
}, $true)
if ($null -eq $boundary) { throw "installer minisign trust boundary is missing" }
$global:MinisignTrustMinVersion = Invoke-Expression $boundary.Right.Extent.Text

$release = Get-ReleaseContract -RawVersion "9.8.7-rc.1"
if ($release.Tag -cne "v9.8.7-rc.1" -or $release.Version -cne "9.8.7-rc.1") {
    throw "release contract did not normalize the exact tag"
}
$expectedIdentity = "https://github.com/Dicklesworthstone/mcp_agent_mail_rust/.github/workflows/dist.yml@refs/tags/v9.8.7-rc.1"
if ($release.CertificateIdentity -cne $expectedIdentity) {
    throw "release contract derived the wrong certificate identity"
}
foreach ($invalidRelease in @("v9.8.7+build", "release-v9.8.7", "v9.8.7/../../other")) {
    $threw = $false
    try { $null = Get-ReleaseContract -RawVersion $invalidRelease } catch { $threw = $true }
    if (-not $threw) {
        throw "invalid release identity was accepted: $invalidRelease"
    }
}

# Exercise the normal selection path with independent API and redirect controls.
Load-InstallFunction "Write-Info"
Load-InstallFunction "Resolve-Version"
$Owner = "Dicklesworthstone"
$Repo = "mcp_agent_mail_rust"
$apiTag = "v1.2.3"
$releaseRoot = "https://github.com/$Owner/$Repo/releases"
$redirect = "$releaseRoot/tag/v1.2.4-rc.1"
$script:apiCalls = 0
$script:redirectCalls = 0
function Invoke-RestMethod($Method, $Uri, $Headers) {
    $script:apiCalls++
    if ($Uri -cne "https://api.github.com/repos/$Owner/$Repo/releases/latest") {
        throw "unexpected API endpoint"
    }
    if (-not $apiTag) { throw "rate limited" }
    return @{ tag_name = $apiTag }
}
function Get-LatestReleaseRedirect($Url) {
    $script:redirectCalls++
    if ($Url -cne "$releaseRoot/latest") { throw "unexpected release page" }
    return $redirect
}
if ((Resolve-Version -RequestedVersion "v1.2.2") -cne "v1.2.2" -or $apiCalls -ne 0 -or $redirectCalls -ne 0) {
    throw "explicit version should bypass discovery"
}
if ((Resolve-Version "") -cne $apiTag -or $apiCalls -ne 1 -or $redirectCalls -ne 0) {
    throw "normal API lookup failed or queried the fallback"
}
$apiTag = $null
foreach ($location in @($redirect, "/$Owner/$Repo/releases/tag/v1.2.4-rc.1")) {
    $redirect = $location
    if ((Resolve-Version "") -cne "v1.2.4-rc.1") { throw "release redirect lookup failed" }
}
foreach ($location in @("", "https://example.invalid/$Owner/$Repo/releases/tag/v1.2.4",
    "https://github.com/$Owner/other/releases/tag/v1.2.4", "$releaseRoot/tag/1.2.4",
    "$releaseRoot/tag/v1.2.4?latest", "$releaseRoot/tag/v1.2.4/extra")) {
    $redirect = $location
    $rejected = $false
    try { $null = Resolve-Version "" } catch { $rejected = $true }
    if (-not $rejected) { throw "invalid release redirect was accepted: $location" }
}

$safeCosignCases = @(
    @{ Output = @("GitVersion: v3.1.3"); Expected = "3.1.3" },
    @{ Output = @("GitVersion: v3.99.0"); Expected = "3.99.0" }
)
foreach ($case in $safeCosignCases) {
    $actual = Assert-SafeCosignVersion -VersionOutput $case.Output
    if ($actual.ToString() -cne $case.Expected) {
        throw "safe cosign version mismatch: expected $($case.Expected), got $actual"
    }
}
$unsafeCosignCases = @(
    @{ Output = @("GitVersion: v3.1.2") },
    @{ Output = @("GitVersion: v2.6.5") },
    @{ Output = @("GitVersion: v4.0.0") },
    @{ Output = @("GitVersion: v3.1.3-rc.1") },
    @{ Output = @("GitVersion: v3.1.3", "GitVersion: v3.2.0") },
    @{ Output = @("cosign version 3.1.3") }
)
foreach ($case in $unsafeCosignCases) {
    $threw = $false
    try { $null = Assert-SafeCosignVersion -VersionOutput $case.Output } catch { $threw = $true }
    if (-not $threw) {
        throw "unsafe or ambiguous cosign output was accepted: $($case.Output -join "; ")"
    }
}
'

e2e_case_banner "3) Checksum helpers validate good hash and reject bad hash"
run_pwsh_case \
    "case_03_checksum" \
    "Verify-ChecksumFile succeeds on matching hash and fails on mismatch" \
'
$tokens = $null
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile(
    $InstallPath,
    [ref]$tokens,
    [ref]$errors
)
if ($errors.Count -gt 0) {
    throw "failed to parse install.ps1"
}
function Load-InstallFunction([string]$Name) {
    $fnAst = $ast.FindAll({
        param($node)
        $node -is [System.Management.Automation.Language.FunctionDefinitionAst]
    }, $true) | Where-Object { $_.Name -eq $Name } | Select-Object -First 1
    if ($null -eq $fnAst) {
        throw "function not found: $Name"
    }
    Invoke-Expression ("function global:{0} {1}" -f $Name, $fnAst.Body.Extent.Text)
}
Load-InstallFunction "Write-Ok"
Load-InstallFunction "Get-Sha256Hex"
Load-InstallFunction "Parse-ChecksumHex"
Load-InstallFunction "Verify-ChecksumFile"

$tmp = [System.IO.Path]::GetTempFileName()
try {
    Set-Content -LiteralPath $tmp -Value "checksum-test" -NoNewline
    $good = Get-Sha256Hex -FilePath $tmp
    Verify-ChecksumFile -FilePath $tmp -ExpectedChecksum $good

    $threw = $false
    try {
        Verify-ChecksumFile -FilePath $tmp -ExpectedChecksum ("0" * 64)
    } catch {
        $threw = $true
    }
    if (-not $threw) {
        throw "expected checksum mismatch to throw"
    }
} finally {
    if ([Environment]::GetEnvironmentVariable("AM_E2E_KEEP_TMP") -ceq "1") {
        Write-Host "AM_E2E_KEEP_TMP=1 retaining checksum test artifact: $tmp"
    } elseif (Test-Path -LiteralPath $tmp) {
        Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
    }
}
'

e2e_case_banner "4) Pair transaction preserves bytes and rolls back every failure state"
run_pwsh_case \
    "case_04_atomic" \
    "Install-BinariesAtomically commits only after post-check and restores the old pair" \
'
$tokens = $null
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile(
    $InstallPath,
    [ref]$tokens,
    [ref]$errors
)
if ($errors.Count -gt 0) {
    throw "failed to parse install.ps1"
}
function Load-InstallFunction([string]$Name) {
    $fnAst = $ast.FindAll({
        param($node)
        $node -is [System.Management.Automation.Language.FunctionDefinitionAst]
    }, $true) | Where-Object { $_.Name -eq $Name } | Select-Object -First 1
    if ($null -eq $fnAst) {
        throw "function not found: $Name"
    }
    Invoke-Expression ("function global:{0} {1}" -f $Name, $fnAst.Body.Extent.Text)
}
foreach ($name in @(
    "Get-Sha256Hex",
    "Assert-SafeInstallDirectory",
    "Initialize-InstallerNativeMethods",
    "Test-InstallerEntryExists",
    "Get-InstallerLinkCount",
    "Assert-InstallerOwnedEntry",
    "New-InstallerDirectoryNoReplace",
    "Write-InstallerFileExclusive",
    "Copy-InstallerFileExclusive",
    "Move-InstallerEntryNoReplaceDurable",
    "Assert-BinaryTransactionHash",
    "Get-BinaryTransactionActivePath",
    "Write-BinaryTransactionPhase",
    "Read-BinaryTransactionMetadata",
    "Assert-BinaryTransactionPhaseMarker",
    "Get-BinaryTransactionPhaseState",
    "Get-BinaryTransactionForwardTargetState",
    "Assert-BinaryTransactionForwardWindow",
    "Restore-BinaryTransactionTarget",
    "Archive-BinaryTransaction",
    "Invoke-BinaryPairRecoveryCore",
    "Recover-BinaryPairTransaction",
    "New-BinaryPairTransaction",
    "Move-BinaryTransactionOriginal",
    "Move-BinaryTransactionNew",
    "Install-BinariesAtomically"
)) {
    Load-InstallFunction $name
}

$root = Join-Path ([System.IO.Path]::GetTempPath()) ("am-atomic-test-" + [Guid]::NewGuid().ToString("N"))
$srcDir = Join-Path $root "src"
New-Item -ItemType Directory -Path $srcDir -Force | Out-Null
try {
    $script:ActiveBinaryTransactionInstallDir = $null
    $script:BinaryTransactionRecoveryActive = $false
    $script:BinaryTransactionExitRecoveryAttempted = $false
    $amSrc = Join-Path $srcDir "am.exe"
    $serverSrc = Join-Path $srcDir "mcp-agent-mail.exe"
    Set-Content -LiteralPath $amSrc -Value "new-am" -NoNewline
    Set-Content -LiteralPath $serverSrc -Value "new-server" -NoNewline

    $contentVerifier = {
        param([string]$VerifiedInstallDir)
        if ((Get-Content -LiteralPath (Join-Path $VerifiedInstallDir "am.exe") -Raw) -cne "new-am") {
            throw "post-install am.exe content mismatch"
        }
        if ((Get-Content -LiteralPath (Join-Path $VerifiedInstallDir "mcp-agent-mail.exe") -Raw) -cne "new-server") {
            throw "post-install server content mismatch"
        }
    }

    function New-TransactionCase([string]$Name, [bool]$Upgrade) {
        $caseDir = Join-Path $root $Name
        New-Item -ItemType Directory -Path $caseDir -Force | Out-Null
        if ($Upgrade) {
            Set-Content -LiteralPath (Join-Path $caseDir "am.exe") -Value "old-am" -NoNewline
            Set-Content -LiteralPath (Join-Path $caseDir "mcp-agent-mail.exe") -Value "old-server" -NoNewline
        }
        return $caseDir
    }

    function Assert-OldPair([string]$CaseDir) {
        if ((Get-Content -LiteralPath (Join-Path $CaseDir "am.exe") -Raw) -cne "old-am" -or
            (Get-Content -LiteralPath (Join-Path $CaseDir "mcp-agent-mail.exe") -Raw) -cne "old-server") {
            throw "case did not converge to old-old: $CaseDir"
        }
    }

    function Assert-NewPair([string]$CaseDir) {
        if ((Get-Content -LiteralPath (Join-Path $CaseDir "am.exe") -Raw) -cne "new-am" -or
            (Get-Content -LiteralPath (Join-Path $CaseDir "mcp-agent-mail.exe") -Raw) -cne "new-server") {
            throw "case did not converge to new-new: $CaseDir"
        }
    }

    $interruptions = @(
        "prepared",
        "preserve-server", "preserve-server-moved",
        "preserve-cli", "preserve-cli-moved",
        "publish-server", "publish-server-moved",
        "publish-cli", "publish-cli-moved",
        "commit-ready"
    )
    foreach ($kind in @("upgrade", "fresh")) {
        foreach ($phase in $interruptions) {
            $caseDir = New-TransactionCase -Name "$kind-$phase" -Upgrade ($kind -ceq "upgrade")
            $threw = $false
            try {
                Install-BinariesAtomically `
                    -AmSource $amSrc -ServerSource $serverSrc -InstallDir $caseDir `
                    -PostInstallVerifier $contentVerifier -InterruptAfterPhaseForTest $phase
            } catch { $threw = $true }
            if (-not $threw) { throw "$kind/$phase interruption did not throw" }
            $active = Get-BinaryTransactionActivePath -InstallDir $caseDir
            if (-not (Test-InstallerEntryExists -Path $active)) { throw "$kind/$phase did not retain active authority" }
            Recover-BinaryPairTransaction -InstallDir $caseDir
            if (Test-InstallerEntryExists -Path $active) { throw "$kind/$phase did not archive active authority" }
            if ($phase -ceq "commit-ready") {
                Assert-NewPair -CaseDir $caseDir
                $outcome = "committed"
            } else {
                if ($kind -ceq "upgrade") {
                    Assert-OldPair -CaseDir $caseDir
                } elseif ((Test-InstallerEntryExists -Path (Join-Path $caseDir "am.exe")) -or
                          (Test-InstallerEntryExists -Path (Join-Path $caseDir "mcp-agent-mail.exe"))) {
                    throw "fresh/$phase did not converge to absent-absent"
                }
                $outcome = "rolled-back"
            }
            $history = @(Get-ChildItem -LiteralPath $caseDir -Force |
                Where-Object { $_.Name -like ".mcp-agent-mail-install-transaction.$outcome.*" })
            if ($history.Count -ne 1) { throw "$kind/$phase did not retain exactly one $outcome journal" }
            Recover-BinaryPairTransaction -InstallDir $caseDir
        }
    }

    $normalDir = New-TransactionCase -Name "normal" -Upgrade $true
    Install-BinariesAtomically -AmSource $amSrc -ServerSource $serverSrc `
        -InstallDir $normalDir -PostInstallVerifier $contentVerifier
    Assert-NewPair -CaseDir $normalDir

    foreach ($fault in @("partial", "publish-boundary")) {
        $caseDir = New-TransactionCase -Name "marker-$fault" -Upgrade $true
        try {
            Install-BinariesAtomically -AmSource $amSrc -ServerSource $serverSrc `
                -InstallDir $caseDir -PostInstallVerifier $contentVerifier `
                -InterruptAfterPhaseForTest "prepared"
        } catch { }
        $active = Get-BinaryTransactionActivePath -InstallDir $caseDir
        $metadata = Read-BinaryTransactionMetadata -Journal $active
        $threw = $false
        try {
            if ($fault -ceq "partial") {
                Write-BinaryTransactionPhase -Journal $active -Phase "10-preserve-server" `
                    -MetadataHash $metadata.MetadataHash -PartialBeforePublishForTest
            } else {
                Write-BinaryTransactionPhase -Journal $active -Phase "10-preserve-server" `
                    -MetadataHash $metadata.MetadataHash -InterruptBeforePublishForTest
            }
        } catch { $threw = $true }
        if (-not $threw) { throw "$fault marker interruption did not throw" }
        if (Test-InstallerEntryExists -Path (Join-Path $active "phase.10-preserve-server")) {
            throw "$fault marker became authoritative before publication"
        }
        Recover-BinaryPairTransaction -InstallDir $caseDir
        Assert-OldPair -CaseDir $caseDir
    }

    $rollbackDir = New-TransactionCase -Name "rollback-interrupt" -Upgrade $true
    try {
        Install-BinariesAtomically -AmSource $amSrc -ServerSource $serverSrc `
            -InstallDir $rollbackDir -PostInstallVerifier $contentVerifier `
            -InterruptAfterPhaseForTest "publish-server-moved"
    } catch { }
    $threw = $false
    try {
        Recover-BinaryPairTransaction -InstallDir $rollbackDir -InterruptAfterPhaseForTest "rollback-ready"
    } catch { $threw = $true }
    if (-not $threw) { throw "rollback interruption did not throw" }
    Recover-BinaryPairTransaction -InstallDir $rollbackDir
    Assert-OldPair -CaseDir $rollbackDir
    Recover-BinaryPairTransaction -InstallDir $rollbackDir

    $verifyDir = New-TransactionCase -Name "verify-failure" -Upgrade $true
    $threw = $false
    try {
        Install-BinariesAtomically -AmSource $amSrc -ServerSource $serverSrc `
            -InstallDir $verifyDir -PostInstallVerifier { throw "injected verifier failure" }
    } catch { $threw = $true }
    if (-not $threw) { throw "post-install verifier failure did not throw" }
    Assert-OldPair -CaseDir $verifyDir

    $corruptDir = New-TransactionCase -Name "corrupt-journal" -Upgrade $true
    try {
        Install-BinariesAtomically -AmSource $amSrc -ServerSource $serverSrc `
            -InstallDir $corruptDir -PostInstallVerifier $contentVerifier `
            -InterruptAfterPhaseForTest "prepared"
    } catch { }
    $corruptActive = Get-BinaryTransactionActivePath -InstallDir $corruptDir
    Add-Content -LiteralPath (Join-Path $corruptActive "metadata") -Value "tampered"
    $threw = $false
    try { Recover-BinaryPairTransaction -InstallDir $corruptDir } catch { $threw = $true }
    if (-not $threw) { throw "corrupted journal did not fail closed" }
    Assert-OldPair -CaseDir $corruptDir
    if (-not (Test-InstallerEntryExists -Path $corruptActive)) { throw "corrupted active journal was not retained" }

    $unexpectedDir = New-TransactionCase -Name "unexpected-destination" -Upgrade $true
    try {
        Install-BinariesAtomically -AmSource $amSrc -ServerSource $serverSrc `
            -InstallDir $unexpectedDir -PostInstallVerifier $contentVerifier `
            -InterruptAfterPhaseForTest "publish-server"
    } catch { }
    Set-Content -LiteralPath (Join-Path $unexpectedDir "mcp-agent-mail.exe") `
        -Value "user-modified-server" -NoNewline
    $unexpectedActive = Get-BinaryTransactionActivePath -InstallDir $unexpectedDir
    $threw = $false
    try { Recover-BinaryPairTransaction -InstallDir $unexpectedDir } catch { $threw = $true }
    if (-not $threw) { throw "unexpected destination did not fail closed" }
    if ((Get-Content -LiteralPath (Join-Path $unexpectedDir "mcp-agent-mail.exe") -Raw) -cne "user-modified-server") {
        throw "recovery clobbered unexpected destination bytes"
    }
    if (-not (Test-InstallerEntryExists -Path $unexpectedActive)) { throw "ambiguous active journal was not retained" }

    $missingDir = New-TransactionCase -Name "missing-source" -Upgrade $true
    $before = Get-Content -LiteralPath (Join-Path $missingDir "am.exe") -Raw
    $missingSrc = Join-Path $srcDir "missing-server.exe"
    $threw = $false
    try {
        Install-BinariesAtomically -AmSource $amSrc -ServerSource $missingSrc -InstallDir $missingDir
    } catch { $threw = $true }
    if (-not $threw) { throw "missing source did not throw" }
    $after = Get-Content -LiteralPath (Join-Path $missingDir "am.exe") -Raw
    if ($before -cne $after) { throw "missing source failure mutated destination" }
    if (Test-InstallerEntryExists -Path (Get-BinaryTransactionActivePath -InstallDir $missingDir)) {
        throw "missing source failure left an active authority"
    }
} finally {
    if ([Environment]::GetEnvironmentVariable("AM_E2E_KEEP_TMP") -ceq "1") {
        Write-Host "AM_E2E_KEEP_TMP=1 retaining atomic transaction artifacts: $root"
    } elseif (Test-Path -LiteralPath $root) {
        Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
    }
}
'

e2e_log "NOTE: case 4 injects terminating function faults; it does not claim Windows host Ctrl+C coverage."

e2e_case_banner "Minisign binds authenticated manifests to the requested release"
if ! command -v minisign >/dev/null 2>&1; then
    if [ "${AM_E2E_INSTALL_PS1_REQUIRE_MINISIGN:-0}" = "1" ]; then
        e2e_fail "minisign is required for the strict install.ps1 signature lane"
    else
        e2e_skip "minisign not found; skipping real install.ps1 signature checks"
    fi
else
run_pwsh_case \
    "case_minisign_release_identity" \
    "Real minisign accepts published identities and rejects replay or tampering" \
'
$tokens = $null
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($InstallPath, [ref]$tokens, [ref]$errors)
if ($errors.Count -ne 0) { throw "installer parse errors" }
foreach ($name in @("Write-Info", "Write-Ok", "Get-Sha256Hex", "Parse-ChecksumHex", "Verify-ChecksumFile", "Get-MinisignPath", "Verify-MinisignSignedChecksum")) {
    $fn = $ast.FindAll({ param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] }, $true) |
        Where-Object Name -eq $name | Select-Object -First 1
    if ($null -eq $fn) { throw "installer function missing: $name" }
    Invoke-Expression ("function global:{0} {1}" -f $name, $fn.Body.Extent.Text)
}

$root = Join-Path $PSScriptRoot "minisign-release-identity"
$global:MinisignFixtureDir = Join-Path $root "fixtures"
$workDir = Join-Path $root "downloads"
[void][System.IO.Directory]::CreateDirectory($global:MinisignFixtureDir)
[void][System.IO.Directory]::CreateDirectory($workDir)
$utf8 = [System.Text.UTF8Encoding]::new($false)
$minisign = Get-MinisignPath
$secretKey = Join-Path $root "test.key"
$publicKey = Join-Path $root "test.pub"
& $minisign -G -W -p $publicKey -s $secretKey *> $null
if ($LASTEXITCODE -ne 0) { throw "real minisign key generation failed" }
$global:MinisignPublicKey = [string](Get-Content -LiteralPath $publicKey | Select-Object -Last 1)
$global:MinisignTrustMinVersion = [Version]"0.3.31"
$assetName = "mcp-agent-mail-x86_64-pc-windows-msvc.zip"
$artifact = Join-Path $root $assetName
[System.IO.File]::WriteAllText($artifact, "signed installer fixture", $utf8)
$manifest = Join-Path $global:MinisignFixtureDir "SHA256SUMS"
$signature = "$manifest.minisig"
$archiveDigest = Get-Sha256Hex -FilePath $artifact
$manifestText = "$archiveDigest  $assetName`n"
[System.IO.File]::WriteAllText($manifest, $manifestText, $utf8)
$requestedTag = "v9.8.7-rc.1"
$global:MinisignExpectedBase = "https://example.invalid/releases/download/$requestedTag"

# Only transport is local. Signature verification, release binding and archive
# hashing execute the installer functions against a real throwaway signing key.
function global:Download-File {
    param([string]$Url, [string]$OutFile)
    if ($Url -ceq "$global:MinisignExpectedBase/SHA256SUMS") {
        $name = "SHA256SUMS"
    } elseif ($Url -ceq "$global:MinisignExpectedBase/SHA256SUMS.minisig") {
        $name = "SHA256SUMS.minisig"
    } else {
        throw "unexpected release download: $Url"
    }
    [System.IO.File]::Copy((Join-Path $global:MinisignFixtureDir $name), $OutFile, $true)
}
function Sign-Fixture([string]$Comment) {
    & $minisign -S -W -s $secretKey -m $manifest -x $signature -t $Comment *> $null
    if ($LASTEXITCODE -ne 0) { throw "real minisign signing failed for $Comment" }
}
function Verify-Fixture {
    Verify-MinisignSignedChecksum -FilePath $artifact `
        -AssetUrl "$global:MinisignExpectedBase/$assetName" `
        -AssetName $assetName -WorkDir $workDir -ExpectedReleaseTag $requestedTag
}
$script:rejected = 0
function Assert-Rejected([string]$Reason) {
    $failure = $null
    try { Verify-Fixture } catch { $failure = $_.Exception.Message }
    if ($null -eq $failure) { throw "verification unexpectedly accepted a negative case: $Reason" }
    if ($failure -notmatch [regex]::Escape($Reason)) {
        throw "verification rejected for the wrong reason: $failure (expected $Reason)"
    }
    $script:rejected += 1
}

$commit = "071e1c85d06b6247bbddab11cc8139b38cc885bf"
$accepted = 0
foreach ($suffix in @("SHA256SUMS", $commit, "source $commit SHA256SUMS")) {
    Sign-Fixture "mcp_agent_mail_rust $requestedTag $suffix"
    Verify-Fixture
    $accepted += 1
    # Transport line endings must not change the authenticated comment.
    $crlf = [System.IO.File]::ReadAllText($signature).Replace("`r`n", "`n").Replace("`n", "`r`n")
    [System.IO.File]::WriteAllText($signature, $crlf, $utf8)
    Verify-Fixture
    $accepted += 1
}

$differentDigest = "0" * 64
foreach ($additionalRow in @(
    "$archiveDigest  $assetName",
    "$differentDigest *./$assetName",
    "invalid  ./$assetName"
)) {
    [System.IO.File]::WriteAllText($manifest, "$archiveDigest  $assetName`r`n$additionalRow`r`n", $utf8)
    Sign-Fixture "mcp_agent_mail_rust $requestedTag SHA256SUMS"
    Assert-Rejected "multiple checksums for $assetName"
}
[System.IO.File]::WriteAllText($manifest, "$archiveDigest  $assetName.minisig`r`n$archiveDigest *./$assetName`r`n", $utf8)
Sign-Fixture "mcp_agent_mail_rust $requestedTag SHA256SUMS"
Verify-Fixture
$accepted += 1
[System.IO.File]::WriteAllText($manifest, "$archiveDigest`r`n$assetName`r`n", $utf8)
Sign-Fixture "mcp_agent_mail_rust $requestedTag SHA256SUMS"
Assert-Rejected "has no entry for $assetName"
[System.IO.File]::WriteAllText($manifest, $manifestText, $utf8)

foreach ($comment in @(
    "mcp_agent_mail_rust v9.8.6 SHA256SUMS",
    "mcp_agent_mail_rust v9.8.7-rc.10 SHA256SUMS",
    "mcp_agent_mail_rust v9.8.7-rcx1 SHA256SUMS",
    "mcp_agent_mail_rust v9.8.7-RC.1 SHA256SUMS",
    "MCP_agent_mail_rust $requestedTag SHA256SUMS",
    "another_product $requestedTag SHA256SUMS",
    "mcp_agent_mail_rust 9.8.7-rc.1 SHA256SUMS",
    "mcp_agent_mail_rust $requestedTag SHA256SUMS ",
    "mcp_agent_mail_rust $requestedTag source $($commit.Substring(1)) SHA256SUMS",
    "mcp_agent_mail_rust $requestedTag ${commit}0",
    "mcp_agent_mail_rust $requestedTag source $commit SHA256SUMS extra",
    "mcp_agent_mail_rust $requestedTag another_manifest",
    ""
)) {
    Sign-Fixture $comment
    Assert-Rejected "does not identify the requested release"
}

# Relabeling a real older signature must fail cryptography before identity.
Sign-Fixture "mcp_agent_mail_rust v9.8.6 SHA256SUMS"
$relabeled = [System.IO.File]::ReadAllText($signature).Replace("v9.8.6", $requestedTag)
[System.IO.File]::WriteAllText($signature, $relabeled, $utf8)
Assert-Rejected "Minisign verification FAILED"

Sign-Fixture "mcp_agent_mail_rust $requestedTag SHA256SUMS"
[System.IO.File]::WriteAllText($manifest, "$manifestText# tampered`n", $utf8)
Assert-Rejected "Minisign verification FAILED"
[System.IO.File]::WriteAllText($manifest, $manifestText, $utf8)
[System.IO.File]::WriteAllText($artifact, "tampered archive", $utf8)
Assert-Rejected "Checksum verification failed"
[System.IO.File]::WriteAllText($signature, "", $utf8)
Assert-Rejected "Verification input is missing or empty"
Write-Host "Real minisign verified $accepted positive and $script:rejected negative cases; retained $root"
'
fi

e2e_case_banner "5) Sigstore verification isolates trust and forces the modern parser"
run_pwsh_case \
    "case_05_sigstore_isolation" \
    "Verify-SigstoreBundle clears custom trust only for cosign and restores caller state" \
'
$tokens = $null
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile(
    $InstallPath,
    [ref]$tokens,
    [ref]$errors
)
if ($errors.Count -gt 0) {
    throw "failed to parse install.ps1"
}
function Load-InstallFunction([string]$Name) {
    $fnAst = $ast.FindAll({
        param($node)
        $node -is [System.Management.Automation.Language.FunctionDefinitionAst]
    }, $true) | Where-Object { $_.Name -eq $Name } | Select-Object -First 1
    if ($null -eq $fnAst) {
        throw "function not found: $Name"
    }
    Invoke-Expression ("function global:{0} {1}" -f $Name, $fnAst.Body.Extent.Text)
}
foreach ($name in @(
    "Write-Info",
    "Write-Ok",
    "Verify-SigstoreBundle"
)) {
    Load-InstallFunction $name
}

$root = Join-Path ([System.IO.Path]::GetTempPath()) ("am-sigstore-test-" + [Guid]::NewGuid().ToString("N"))
$workDir = Join-Path $root "work"
New-Item -ItemType Directory -Path $workDir -Force | Out-Null
try {
    function global:Get-SafeCosignPath { return "Invoke-FakeCosign" }
    function global:Invoke-FakeCosign {
        $global:ObservedCosignArgs = @($args)
        foreach ($name in @("SIGSTORE_ROOT_FILE", "SIGSTORE_REKOR_PUBLIC_KEY", "SIGSTORE_CT_LOG_PUBLIC_KEY_FILE")) {
            if (-not [string]::IsNullOrEmpty([Environment]::GetEnvironmentVariable($name, "Process"))) {
                throw "custom trust environment leaked: $name"
            }
        }
        $global:LASTEXITCODE = 0
    }
    $trustValues = @{
        SIGSTORE_ROOT_FILE = "attacker-root"
        SIGSTORE_REKOR_PUBLIC_KEY = "attacker-rekor"
        SIGSTORE_CT_LOG_PUBLIC_KEY_FILE = "attacker-ctfe"
    }
    foreach ($entry in $trustValues.GetEnumerator()) {
        [Environment]::SetEnvironmentVariable($entry.Key, $entry.Value, "Process")
    }

    function global:Download-File {
        param([string]$Url, [string]$OutFile)
        Set-Content -LiteralPath $OutFile -Value "{`"mediaType`":`"application/vnd.dev.sigstore.bundle.v0.3+json`"}" -NoNewline
    }
    $artifact = Join-Path $root "release.zip"
    Set-Content -LiteralPath $artifact -Value "artifact" -NoNewline
    $global:CosignIdentity = "https://github.com/Dicklesworthstone/mcp_agent_mail_rust/.github/workflows/dist.yml@refs/tags/v9.9.9"
    $global:CosignOidcIssuer = "https://token.actions.githubusercontent.com"

    Verify-SigstoreBundle `
        -FilePath $artifact `
        -AssetUrl "https://example.invalid/release.zip" `
        -WorkDir $workDir

    foreach ($entry in $trustValues.GetEnumerator()) {
        $restored = [Environment]::GetEnvironmentVariable($entry.Key, "Process")
        if ($restored -cne $entry.Value) {
            throw "trust environment was not restored: $($entry.Key)"
        }
    }
    $cosignArgs = $global:ObservedCosignArgs
    if ($cosignArgs -cnotcontains "--new-bundle-format") {
        throw "cosign did not receive --new-bundle-format"
    }
    $bindings = @{
        "--certificate-identity" = $global:CosignIdentity
        "--certificate-oidc-issuer" = $global:CosignOidcIssuer
    }
    foreach ($binding in $bindings.GetEnumerator()) {
        $index = [Array]::IndexOf($cosignArgs, $binding.Key)
        if ($index -lt 0 -or $index + 1 -ge $cosignArgs.Count -or
            $cosignArgs[$index + 1] -cne $binding.Value) {
            throw "cosign did not receive the expected value for $($binding.Key)"
        }
    }
} finally {
    if ([Environment]::GetEnvironmentVariable("AM_E2E_KEEP_TMP") -ceq "1") {
        Write-Host "AM_E2E_KEEP_TMP=1 retaining Sigstore test artifacts: $root"
    } elseif (Test-Path -LiteralPath $root) {
        Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
    }
}
'

e2e_case_banner "Archive members permit release documentation without weakening safety"
run_pwsh_case \
    "case_archive_documentation" \
    "ZIP inventory permits optional docs and rejects unexpected, duplicate, nested, or linked members" \
'
$tokens = $null
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($InstallPath, [ref]$tokens, [ref]$errors)
if ($errors.Count -ne 0) { throw "installer parse errors" }
$fn = $ast.FindAll({ param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] }, $true) | Where-Object Name -eq "Assert-ExactArchiveMembers" | Select-Object -First 1
Invoke-Expression $fn.Extent.Text
Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem
$root = Join-Path ([System.IO.Path]::GetTempPath()) ("am-archive-docs-" + [guid]::NewGuid().ToString("N"))
[void][System.IO.Directory]::CreateDirectory($root)
$cases = @(
    @{ Name="exact"; Entries=@("am.exe", "mcp-agent-mail.exe"); Accept=$true },
    @{ Name="docs"; Entries=@("am.exe", "mcp-agent-mail.exe", "README.md", "LICENSE"); Accept=$true },
    @{ Name="readme"; Entries=@("am.exe", "mcp-agent-mail.exe", "README.md"); Accept=$true },
    @{ Name="duplicate"; Entries=@("am.exe", "mcp-agent-mail.exe", "README.md", "README.md"); Accept=$false },
    @{ Name="extra"; Entries=@("am.exe", "mcp-agent-mail.exe", "README.txt"); Accept=$false },
    @{ Name="nested"; Entries=@("am.exe", "mcp-agent-mail.exe", "../README.md"); Accept=$false },
    @{ Name="missing"; Entries=@("am.exe", "README.md", "LICENSE"); Accept=$false },
    @{ Name="link"; Entries=@("am.exe", "mcp-agent-mail.exe", "README.md"); Accept=$false }
)
foreach ($case in $cases) {
    $path = Join-Path $root ($case.Name + ".zip")
    $zip = [System.IO.Compression.ZipFile]::Open($path, [System.IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($name in $case.Entries) {
            $entry = $zip.CreateEntry($name)
            $writer = [System.IO.StreamWriter]::new($entry.Open())
            try { $writer.Write("release fixture") } finally { $writer.Dispose() }
            if ($case.Name -eq "link" -and $name -eq "README.md") { $entry.ExternalAttributes = -1577123840 }
        }
    } finally { $zip.Dispose() }
    $accepted = $true
    try { Assert-ExactArchiveMembers -ArchivePath $path } catch { $accepted = $false }
    if ($accepted -ne $case.Accept) { throw "wrong archive verdict for $($case.Name)" }
}
Write-Host "All eight archive cases passed; retained $root"
'

e2e_case_banner "8) PATH updates preserve shell-local tools and deduplicate the destination"
run_pwsh_case \
    "case_08_install_path" \
    "installer PATH prioritization preserves existing entries in order" \
'
$tokens = $null
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($InstallPath, [ref]$tokens, [ref]$errors)
$fn = $ast.Find({
    param($node)
    $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq "Get-PrioritizedInstallPath"
}, $false)
$prioritize = $fn.Body.GetScriptBlock()
$dest = "C:\Tools\Agent Mail"
$path = "C:\venv\Scripts;c:\tools\agent mail\;D:\utilities;C:\Tools\Agent Mail"
$expected = "C:\Tools\Agent Mail;C:\venv\Scripts;D:\utilities"
if ((& $prioritize $dest $path) -cne $expected) { throw "lost or reordered session PATH entries" }
if ((& $prioritize $dest $expected) -cne $expected) { throw "unstable repeated PATH update" }
if ((& $prioritize $dest "") -cne $dest) { throw "empty PATH contains a spurious entry" }
'

# Opt in on a Windows release worker with minisign and access to GitHub assets.
if [ -n "${AM_E2E_INSTALL_PS1_PORTABLE_VERSION:-}" ]; then
    e2e_case_banner "9) Signed portable install and reinstall"
    run_pwsh_case \
        "case_09_portable_install" \
        "portable install verifies both executables and preserves the user environment" \
'
$root = Join-Path $PSScriptRoot "portable"
$null = New-Item -ItemType Directory -Path $root
$dest = Join-Path $root "Agent Mail"
$scripts = New-Item -ItemType Directory -Path (Join-Path $root "other-env\Scripts") -Force
$launcher = Join-Path $scripts.FullName "am.exe"
[IO.File]::WriteAllText($launcher, "existing launcher")
$env:Path = "$($scripts.FullName);$env:Path"
if ((Get-Command am.exe -CommandType Application | Select-Object -First 1).Source -cne $launcher) {
    throw "The fixture launcher must be first on the session PATH"
}
$sessionPath = $env:Path
$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
$release = $env:AM_E2E_INSTALL_PS1_PORTABLE_VERSION
$expectedVersion = $release.TrimStart("v")
$firstHashes = @{}
foreach ($attempt in 1..2) {
    $global:downloadStarted = $false
    $global:earlyVersionProbes = 0
    $global:verifiedVersionProbes = 0
    $downloadBreakpoint = Set-PSBreakpoint -Script $InstallPath -Command Download-File -Action {
        $global:downloadStarted = $true
    }
    $probeBreakpoint = Set-PSBreakpoint -Script $InstallPath -Command Invoke-VersionProbeBounded -Action {
        if ($global:downloadStarted) { $global:verifiedVersionProbes++ }
        else { $global:earlyVersionProbes++ }
    }
    try {
        & $InstallPath -Version $release -Dest $dest -Portable
    } finally {
        Remove-PSBreakpoint -Breakpoint @($downloadBreakpoint, $probeBreakpoint)
    }
    if ($earlyVersionProbes -ne 0 -or $verifiedVersionProbes -lt 4) {
        throw "Expected staged and post-install probes only: early=$earlyVersionProbes later=$verifiedVersionProbes"
    }
    foreach ($name in @("am", "mcp-agent-mail")) {
        $exe = Join-Path $dest "$name.exe"
        $actualVersion = & $exe --version
        if ($LASTEXITCODE -ne 0 -or $actualVersion -cne "$name $expectedVersion") {
            throw "Unexpected installed version for $exe"
        }
        $hash = (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash
        if ($attempt -eq 1) {
            $firstHashes[$name] = $hash
        } elseif ($hash -cne $firstHashes[$name]) {
            throw "Reinstall changed authenticated bytes for $exe"
        }
    }
    if ($sessionPath -cne $env:Path -or $userPath -cne [Environment]::GetEnvironmentVariable("Path", "User")) {
        throw "Portable install modified PATH"
    }
    if ([IO.File]::ReadAllText($launcher) -cne "existing launcher" -or @(Get-ChildItem -LiteralPath $scripts.FullName -Force).Count -ne 1) {
        throw "Portable install disturbed the surrounding launcher"
    }
}
$serverHash = $firstHashes["mcp-agent-mail"]
Write-Host "Verified installed SHA-256 am=$($firstHashes.am) server=$serverHash; retained $dest"
'
fi

e2e_summary
