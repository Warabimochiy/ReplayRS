---
name: replayrs-community-radar
description: >-
  Triage incoming GitHub Issues, Discussions, F5Bot email alerts, or HN
  mentions for ReplayRS, and draft factual, non-spam replies under
  marketing/radar/YYYY-MM-DD.md (including SmartScreen/AV 4-point responses and
  --compat-report tester welcomes).
---

# ReplayRS Community Radar Skill

## Procedure
1. Gather incoming items (GitHub Issues/Discussions via `gh`, or user-pasted F5Bot/HN excerpts).
2. Read [references/triage-templates.md](./references/triage-templates.md).
3. Classify each item:
   - SmartScreen / AV false-positive question -> use the 4-point factual response template.
   - Unverified hardware report (Intel QSV, Win10, HDR, BT/Surround, HID gamepads) -> use the `--compat-report` welcome template.
   - Competitor pain thread (ShadowPlay auto-OFF, ReLive VRAM, Steam SSD wear) -> draft a helpful, non-spam reply disclosing maintainer status.
4. Save output strictly to `marketing/radar/YYYY-MM-DD.md`. NEVER auto-reply or post externally.
