---
name: replayrs-release-trust
description: >-
  Audit ReplayRS release readiness, packaging manifests (Scoop & WinGet),
  SHA-256 checksum parity, --features msix-store build health, SLSA provenance
  documentation, and benchmark/test-count consistency across READMEs and CHANGELOG.
---

# ReplayRS Release Trust & Audit Skill

## Steps
1. Run the verification script:
   `powershell -NoProfile -ExecutionPolicy Bypass -File .agents/skills/replayrs-release-trust/scripts/verify_release_trust.ps1`
2. Review every `[PASS]` / `[WARN]` / `[FAIL]` line.
3. For any release cut, remind the maintainer to run:
   - VirusTotal scans on all 3 release assets (`ReplayRS-Setup.exe`, `win64-portable.zip`, `win86-portable.zip`).
   - Microsoft WDSI Software Developer submission (`https://www.microsoft.com/en-us/wdsi/filesubmission?persona=SoftwareDeveloper`).
   - `gh attestation verify ReplayRS-Setup.exe -R Warabimochiy/ReplayRS`.
