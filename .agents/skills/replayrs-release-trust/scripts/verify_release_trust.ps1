$ErrorActionPreference = 'Stop'
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..\..\..')).Path
Set-Location $repoRoot

$failed = $false
function Check-Ok([string]$msg) { Write-Host "[PASS] $msg" -ForegroundColor Green }
function Check-Warn([string]$msg) { Write-Host "[WARN] $msg" -ForegroundColor Yellow }
function Check-Fail([string]$msg) { Write-Host "[FAIL] $msg" -ForegroundColor Red; $script:failed = $true }

# 1. Extract Cargo.toml version
$cargoText = Get-Content (Join-Path $repoRoot 'Cargo.toml') -Raw
if ($cargoText -match '(?m)^version\s*=\s*"([^"]+)"') {
    $ver = $matches[1]
    Check-Ok "Cargo.toml version = $ver"
} else {
    Check-Fail "Could not parse version from Cargo.toml"
    exit 1
}

# 2. Check WinGet manifest validation
if (Get-Command winget -ErrorAction SilentlyContinue) {
    $wgOut = & winget validate --manifest (Join-Path $repoRoot 'packaging\winget') 2>&1
    if ($LASTEXITCODE -eq 0) {
        Check-Ok "WinGet manifest validation passed (packaging\winget)"
    } else {
        Check-Fail "WinGet manifest validation failed: $($wgOut -join ' ')"
    }
} else {
    Check-Warn "winget CLI not found; skipping manifest validation"
}

# 3. Verify Scoop & WinGet SHA-256 match published GitHub Release SHA256SUMS.txt
$tag = "v$ver"
if (Get-Command gh -ErrorAction SilentlyContinue) {
    try {
        $rel = gh release view $tag --json assets | ConvertFrom-Json
        $assetMap = @{}
        foreach ($a in $rel.assets) {
            if ($a.digest -match '^sha256:([0-9a-fA-F]{64})$') {
                $assetMap[$a.name] = $matches[1].ToLower()
            }
        }
        $scoop = Get-Content (Join-Path $repoRoot 'packaging\scoop\replayrs.json') -Raw | ConvertFrom-Json
        $wingetInst = Get-Content (Join-Path $repoRoot 'packaging\winget\Warabimochiy.ReplayRS.installer.yaml') -Raw

        $setupName = 'ReplayRS-Setup.exe'
        $x64Name = "ReplayRS-$tag-win64-portable.zip"
        $x86Name = "ReplayRS-$tag-win86-portable.zip"

        if ($assetMap[$x64Name] -and $scoop.architecture.'64bit'.hash.ToLower() -eq $assetMap[$x64Name]) {
            Check-Ok "Scoop 64bit SHA-256 matches $tag ($x64Name)"
        } else {
            Check-Fail "Scoop 64bit SHA-256 mismatch for $tag"
        }
        if ($assetMap[$x86Name] -and $scoop.architecture.'32bit'.hash.ToLower() -eq $assetMap[$x86Name]) {
            Check-Ok "Scoop 32bit SHA-256 matches $tag ($x86Name)"
        } else {
            Check-Fail "Scoop 32bit SHA-256 mismatch for $tag"
        }
        if ($assetMap[$setupName] -and $wingetInst.ToLower().Contains($assetMap[$setupName])) {
            Check-Ok "WinGet InstallerSha256 matches $tag ($setupName)"
        } else {
            Check-Fail "WinGet InstallerSha256 mismatch for $tag"
        }
    } catch {
        Check-Warn "Could not query GitHub Release $tag via gh CLI: $_"
    }
} else {
    Check-Warn "gh CLI not found; skipping remote SHA-256 parity check"
}

# 4. Check README.md language & key trust files
$readmePath = Join-Path $repoRoot 'README.md'
$readme = Get-Content $readmePath -Raw -Encoding UTF8
if ($readme -match '\u30bc\u30ed\u30b3\u30d4\u30fc GPU' -and $readme -match 'gh attestation verify') {
    Check-Ok "Root README.md is Japanese and includes SLSA verification command"
} else {
    Check-Fail "Root README.md missing Japanese lead or SLSA verification command"
}
foreach ($f in @('README.en.md', 'README.zh-CN.md', 'README.ko.md', 'SECURITY.md', 'CODE_OF_CONDUCT.md', '.github\workflows\traffic-archive.yml')) {
    if (Test-Path (Join-Path $repoRoot $f)) {
        Check-Ok "Required trust/i18n file exists: $f"
    } else {
        Check-Fail "Missing required file: $f"
    }
}

# 5. Check stale README.ja.md links
$staleHits = Select-String -Path (Join-Path $repoRoot 'README*.md'), (Join-Path $repoRoot '.github\workflows\*.yml') -Pattern 'README\.ja\.md' -ErrorAction SilentlyContinue
if ($staleHits) {
    $hitList = ($staleHits | ForEach-Object { "$($_.Filename):$($_.LineNumber)" }) -join ', '
    Check-Fail "Stale README.ja.md references found: $hitList"
} else {
    Check-Ok "Zero stale README.ja.md references"
}

# 6. Optional quick check for msix-store feature on x64
$prevEap = $ErrorActionPreference
$ErrorActionPreference = 'Continue'
$null = cargo check --target x86_64-pc-windows-gnullvm --features msix-store 2>&1
$cargoExit = $LASTEXITCODE
$ErrorActionPreference = $prevEap
if ($cargoExit -eq 0) {
    Check-Ok "msix-store feature compiles cleanly (x86_64-pc-windows-gnullvm)"
} else {
    Check-Fail "msix-store compile check failed (exit $cargoExit)"
}

if ($failed) { exit 1 }
exit 0
