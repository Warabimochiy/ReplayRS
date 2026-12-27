# Security Policy

## Supported Versions

| Version | Supported |
| --- | :---: |
| `2.4.x` (Latest) | ✅ Yes |
| `< 2.4.0` | ❌ Please upgrade to the latest release |

## Verifying Official Release Binaries

Every official release asset published on [GitHub Releases](https://github.com/Warabimochiy/ReplayRS/releases) is built directly on GitHub Actions from tagged source commits with static CRT linking (`+crt-static`, verified zero `VCRUNTIME140.dll` / `MSVCP140.dll` dependency via `dumpbin /dependents`) and signed with **GitHub Artifact Attestations (SLSA Build Provenance)**.

### 1. SLSA Build Provenance Verification
```powershell
gh attestation verify ReplayRS-Setup.exe -R Warabimochiy/ReplayRS
gh attestation verify ReplayRS-v2.4.1-win64-portable.zip -R Warabimochiy/ReplayRS
gh attestation verify ReplayRS-v2.4.1-win86-portable.zip -R Warabimochiy/ReplayRS
```

### 2. SHA-256 Verification
Compare `Get-FileHash <file> -Algorithm SHA256` against `SHA256SUMS.txt` attached to the corresponding GitHub Release.

## SmartScreen & Antivirus False Positives

Unsigned indie Windows executables and Inno Setup installers can trigger Windows Defender SmartScreen warnings or occasional heuristic false positives from AV engines. When reporting or verifying a detection, please check:

1. **SLSA Build Provenance** (`gh attestation verify` above) proving the binary came directly from this public repository's GitHub Actions workflow.
2. **SHA-256 checksum** against `SHA256SUMS.txt` on the official GitHub Release page.
3. **Full source auditability**: ReplayRS uses **zero DLL injection**, **zero API hooking**, **zero kernel drivers**, **zero game memory reads (`PROCESS_VM_READ`)**, and **zero telemetry**. The only optional network request is checking/downloading GitHub Releases via Windows native WinHTTP (TLS 1.3 + HTTPS-only redirects + fail-closed SHA-256 check).

## Reporting a Vulnerability

Please report suspected security vulnerabilities privately via [GitHub Security Advisories](https://github.com/Warabimochiy/ReplayRS/security/advisories/new) (if enabled) or open a minimal report in [GitHub Issues](https://github.com/Warabimochiy/ReplayRS/issues) asking for a private contact channel—do not post exploit details publicly before a fix is available.
