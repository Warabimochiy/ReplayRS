---
trigger: always_on
description: Enforces factual accuracy, platform compliance, and human-in-the-loop safety for all ReplayRS promotion and distribution tasks.
---

# ReplayRS Growth & Distribution Guardrails

1. **Ground Truth Only**: Cite only verified figures from `README.md`, `docs/BENCHMARKS.md`, `CHANGELOG.md`, and `v2.4.1` release notes (e.g., `0.214%` all-16T CPU, `93.89 MB` dedicated VRAM, `402.3 ms` for `1.35 GiB` FastStart save, `1.15-1.31 s` GPU Discord 10/20 MiB compress, `6.8 MB` standalone EXE with embedded RNNoise, `96/96` workspace tests, `13/13` RX 9070 XT E2E). Always attribute the author's same-PC test rig (Windows 11 Pro 26H2 / Ryzen 7 5700X3D / Radeon RX 9070 XT, plus tester baseline verification on NVIDIA RTX 5070 Ti). Never claim physical verification on **Intel QSV**, **Windows 10**, **physical HDR displays**, **Bluetooth HFP / 5.1-7.1 surround**, or **physical HID gamepads**.
2. **Hard Human-in-the-Loop Gate**: NEVER post directly to X, Reddit, Hacker News, V2EX, GeekNews, Product Hunt, AlternativeTo, Zenn, Qiita, note, or third-party GitHub repositories (`ruanyf/weekly`, `521xueweihan/HelloGitHub`, `rust-lang/this-week-in-rust`, `rust-unofficial/awesome-rust`, `ScoopInstaller/Extras`, `microsoft/winget-pkgs`). NEVER send emails to media outlets. Always write outputs under `marketing/drafts/` (gitignored) or stage API drafts with `"published": false`.
3. **Platform Bans & Disclosures**:
   - NEVER target `r/opensource` (banned AI-assisted / solo / <1-year projects since Oct 2026).
   - For **Show HN**, output ONLY factual bullet notes and Q&A prep; NEVER draft polished submission prose (author must hand-write per March 2026 HN rules).
   - For **r/Windows11** (Software Showoff Sunday, eligible after 2027-01-17) and **dev.to**, always include an explicit, honest AI usage disclosure block.
   - For **Mado no Mori (窓の杜)** pitches, include all 8 official fields and an explicit warning: `DO NOT ATTACH BINARIES`.
   - For **X**, never use browser automation or URL-bearing paid API automation; keep drafts manual.
4. **Browser Safety**: `/browser` and browser automation are restricted strictly to `localhost` / `127.0.0.1` rendering checks and read-only public listing verification — never operate logged-in social or forum sessions.
