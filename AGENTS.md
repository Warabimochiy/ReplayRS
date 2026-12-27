# ReplayRS Agent Instructions

## Build & Verification (Windows PowerShell 5.1)
- Always chain commands with `;` and check `$LASTEXITCODE` (never `&&`/`||`, never POSIX utilities).
- Never modify or delete user clips in `F:\Video`.
- Core verification commands:
  - `cargo test --workspace --target x86_64-pc-windows-gnullvm`
  - `cargo test --workspace --target i686-pc-windows-gnullvm`
  - `cargo check --target x86_64-pc-windows-gnullvm --features msix-store`
  - `cargo check --target i686-pc-windows-gnullvm --features msix-store`
  - `cargo clippy -p replayrs-core --all-targets -- -D warnings`
  - `.agents/skills/replayrs-release-trust/scripts/verify_release_trust.ps1`
- Release/distribution changes must keep static CRT (`+crt-static`, zero `VCRUNTIME140.dll`/`MSVCP140.dll`) and update `packaging/scoop/replayrs.json` and `packaging/winget/Warabimochiy.ReplayRS.installer.yaml` with published `SHA256SUMS.txt` hashes.

## Growth, Promotion & Distribution Workspace
- Always-on guardrails live in `.agents/rules/growth-guardrails.md`.
- Safety hook blocking accidental external posts lives in `.agents/hooks.json` + `.agents/scripts/guard_external_post.ps1`.
- On-demand skills:
  - `/replayrs-launch-kit` — 4-language launch drafts into `marketing/drafts/` (gitignored).
  - `/replayrs-release-trust` — manifest, SHA-256, `msix-store`, and doc consistency audit.
  - `/replayrs-community-radar` — triage drafts, SmartScreen/AV 4-point responses, and `--compat-report` replies.
- MCP config (`.agents/mcp_config.json`) enables `console-dev` (auth-free Streamable HTTP). If Node.js/`npx` is installed later, you may optionally add `@playwright/mcp@latest` for local HTML rendering verification.
