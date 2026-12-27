# ReplayRS Community Response Templates

## 1. SmartScreen / Antivirus False-Positive (4-Point Factual Reply)
```markdown
Thanks for flagging this! ReplayRS is open-source (MIT) and currently distributes unsigned GitHub builds, which can trigger SmartScreen or heuristic AV alerts on fresh releases. Here are the 4 verification checks:

1. **VirusTotal scan**: <INSERT_VT_PERMALINK> (engine(s) flagging: <ENGINE_NAME_OR_NONE>)
2. **SLSA Build Provenance** (built directly by GitHub Actions from public source):
   `gh attestation verify ReplayRS-Setup.exe -R Warabimochiy/ReplayRS`
3. **Microsoft WDSI submission**: <SUBMITTED_DATE_AND_STATUS>
4. **Source & Store path**: Zero DLL injection / API hooking / kernel drivers / telemetry. See `SECURITY.md`, and once Microsoft Store (MSIX) publication is live, Store installs are automatically Microsoft-signed with zero SmartScreen prompt.
```

## 2. Unverified Hardware Tester Welcome (`--compat-report`)
```markdown
Thanks for testing ReplayRS on `<HARDWARE>`! That environment is currently marked unverified in our Hardware Verification Matrix, so real-world reports are super helpful.

If you have 15 seconds, please run:
`ReplayRS.exe --compat-report`
and paste the output here or in the pinned Discussion: https://github.com/Warabimochiy/ReplayRS/discussions/1
```

## 3. Non-Spam Competitor Pain Thread Reply (Disclosure Required)
```markdown
Full disclosure: I'm the maintainer of ReplayRS (MIT, open-source Rust). If you specifically want <PAIN_POINT_FIX>, it might be worth a look alongside OBS Studio / <OTHER_TOOL>. Measured on my PC (RX 9070 XT, Win11 26H2, 1440p60 HEVC): 0.214% total CPU, 93.89 MB VRAM, 0 B idle SSD writes. Still unverified on Intel QSV / Win10 / physical HDR / BT surround / physical HID gamepads.
```
