---
name: replayrs-launch-kit
description: >-
  Generate fact-checked, platform-compliant 4-language (EN/JA/ZH-CN/KO) launch,
  article, and media pitch drafts under marketing/drafts/ for a ReplayRS release.
  Use when preparing release announcements, blog drafts, or community posts.
---

# ReplayRS Launch Kit Skill

## Procedure
1. Read `README.md`, `CHANGELOG.md`, `docs/BENCHMARKS.md`, and the latest GitHub Release notes to extract verified figures only.
2. Read [references/channel-rules.md](./references/channel-rules.md) before drafting any channel-specific content.
3. Write all outputs strictly to `marketing/drafts/v<version>/` (gitignored). Never publish externally, open third-party Issues/PRs, or send emails.
4. Insert `[HUMAN_TODO]` markers wherever personal anecdotes, real screenshots, video clips, or hand-written prose (mandatory for Show HN & Zenn) are required.
5. Include explicit AI usage disclosures for `r/Windows11` and `dev.to`, and NEVER target `r/opensource`.

## Validation Checklist
- All numeric metrics match `docs/BENCHMARKS.md` and `CHANGELOG.md`.
- All 5 unverified hardware areas remain explicitly marked unverified.
- Zero external posts or emails were executed.
