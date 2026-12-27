<div align="center">

<img src="assets/app_preview_256.png" alt="ReplayRS Icon" width="108" height="108" />

# ReplayRS

**Windows용 초경량 · 제로카피 GPU 하드웨어 인스턴트 리플레이 & 화면 녹화 도구**

[![CI](https://github.com/Warabimochiy/ReplayRS/actions/workflows/ci.yml/badge.svg)](https://github.com/Warabimochiy/ReplayRS/actions/workflows/ci.yml)
[![Platform](https://img.shields.io/badge/Platform-Windows%2010%20%2F%2011-0A84FF?style=flat)](https://www.microsoft.com/windows)
[![Arch](https://img.shields.io/badge/Arch-x64%20%7C%20x86-26262C?style=flat)](docs/ARCHITECTURE.md)
[![Rust](https://img.shields.io/badge/Rust-2021-DEA584?style=flat&logo=rust)](https://www.rust-lang.org/)
[![UI](https://img.shields.io/badge/UI-JA%20%7C%20EN%20%7C%20ZH--CN%20%7C%20KO-30D158?style=flat)](#주요-기능-한눈에-보기)
[![Dev](https://img.shields.io/badge/Dev-Human%20%2B%20AI-5E5CE6?style=flat)](#ai-활용-안내)
[![License](https://img.shields.io/badge/License-MIT-A1A1AA?style=flat)](LICENSE)

[English](README.md) · [日本語](README.ja.md) · [简体中文](README.zh-CN.md) · **한국어**

[벤치마크 상세 (EN)](docs/BENCHMARKS.md) · [아키텍처 (EN)](docs/ARCHITECTURE.md) · [변경 이력 (EN)](CHANGELOG.md)

</div>

---

## 기존 방식보다 약 16배 가벼운 상주 성능

**ReplayRS**는 게임과 데스크톱의 결정적인 순간을 **거의 0에 가까운 상주 부하 · 유휴 시 SSD 쓰기 완전 0 · 안티치트 안전한 읽기 전용 캡처**로 저장할 수 있는 Rust 기반 네이티브 Windows 인스턴트 리플레이 및 수동 녹화 도구입니다.

캡처부터 NV12 변환, 하드웨어 인코딩까지 GPU 메모리(VRAM) 내부에서 제로카피로 완결하며, 인코딩된 비트스트림만 청크 슬랩(`Arc<SlabChunk>`) RAM 링 버퍼에 보관합니다. 설정 UI는 별도의 자식 프로세스로 완전히 분리되어 있어, UI를 닫았을 때 상주 데몬의 전체 CPU 사용률은 **0.214%**(동일 PC의 AMD Adrenalin `AMDRSServ` 대비 **약 16배 경량**)에 불과합니다.

<div align="center">
  <img src="assets/benchmark_ko.svg" alt="ReplayRS v2.4.1 vs AMDRSServ 성능 벤치마크 비교 차트" width="100%" />
</div>

> **측정 환경 (동일 PC)**: Windows 11 Pro 26H2 (Build 26300) / AMD Ryzen 7 5700X3D (8C/16T) / Radeon RX 9070 XT / 듀얼 DisplayPort (`2560×1440@200Hz` 125% DPI 10-bit SDR + `1080×1920@180Hz` 세로)  
> **동일 녹화 프로필**: `2560×1440@60fps` · HEVC `30 Mbps` · `360초` RAM 버퍼 · 오디오 `192 kbps` (AMD `HKCU:\Software\AMD\DVR`: `2026-12-27` 31.40초 실측, ReplayRS: 10초 샘플링 + 실제 클립 분석)

| 측정 항목 | 기존 방식 (`AMDRSServ` / Adrenalin) | `ReplayRS v2.4.1` (UI 닫힘) | `ReplayRS v2.4.1` (UI 표시 · 무음) |
| --- | :---: | :---: | :---: |
| **상주 데몬 CPU (1코어 환산)** | `37.76–55.6%` (`AMDRSSrcExt` 포함 `38.71%`) | **`3.42%`** (약 11~16배 경량) | `5.43%` |
| **상주 데몬 CPU (전체 16스레드)** | `2.36–3.5%` | **`0.214%`** | `0.339%` |
| **상주 전용 VRAM (1440p60 HEVC)** | `1,855.09 MB` (전체 **`2,365.32 MB`**) | **`93.89 MB`** (**약 20~25분의 1**) | 소프트웨어 D2D HUD 누수 **`0.00 MB`** |
| **GPU `Video Codec Engine` (1440p60 HEVC)** | `68.26%` (최대 `69.56%`) | **`13.03%`** (활성) / **`0.72–1.34%`** (5초 정지 참고치) | AMD 대비 **약 5~95배 절감** |
| **GPU `3D` / `Compute` 엔진 사용률** | `Compute`: `1.90%` (`3D`: `0.00%`) | `3D`: **`0.52%`** (데스크톱 갱신 샘플) | `v2.1.1` 완전 정지 측정 시 `0.01%` |
| **360초 / 1.35 GiB FastStart 저장 시간** | 비 FastStart (후미 `moov` · 미측정) | **`402.3 ms` (`3,429.3 MiB/s`)** | `v2.1.1` (`4.2–4.7 s`) 대비 **약 10배 고속** (단일 패스 MP4) |
| **MP4 구조 / `stts` / AAC 드리프트** | 후미 `moov` · `colr`/`pasp` 없음 · `stts=45` (`16.602–16.667 ms`, `>17.5 ms = 0`)\* | **`moov@32` · `stts=1` (`10,814f`) · `0.000 ms/hr`**\*\* | `pasp` · `colr` · `hvcC` · `esds` 검증 |
| **6분 1440p60 HEVC 피크 IDR (1초 GOP)** | `2,174.5 KB` (평균 `957.3 KB` · 데스크톱 `10.4 Mbps`)\* | **`1,355 KB` (평균 `623 KB` · 게임 `30 Mbps`)**† | **피크 `-37.7%`** (1.0초 VBV 스무딩) |
| **Win11 EcoQoS / 외부 런타임 의존** | `Ctrl=0x0` (기본) · `VCRUNTIME140` + Qt6 80개 + WebEngine | **`StateMask=0x0` (해제) / `VCRUNTIME140` 의존 0** | `+crt-static` 단독 실행 |
| **유휴 시 SSD 쓰기** | `0 ops / 0 B` (RAM 버퍼 모드) | **`0 ops / 0 B`** | **`0 ops / 0 B`** |
| **설정 UI CPU / 메모리** | `0.000%` / `502.86 MB` WS (`992.78 MB` Priv + `404.76 MB` VRAM 상주) | **`0.000%` / `0 MB`** (미실행) | **`0.000%`** / **`88.7–98.0 MB`** (JA) · **`91.1 MB`** (ZH-CN) |
| **상주 Private RAM / 핸들 / 스레드** | `854.4 MB` / `2,147` / `112` (전체 `2.10 GB` / `8,428` / `297`) | `~82–87 MB` WS / **`1,333` 핸들** | — |
| **설치 / 바이너리 크기** | `559.6 MB` (`CNext` · UI 258 DLL 로드) | **`6.8 MB`** 단일 `.exe` (순수 Rust RNNoise 내장) | **약 82배 소형** |

<sub>\* AMD 샘플: `unknown_replay_2026.12.27-21.45.mp4` (`2560×1440@60fps` HEVC / 360.0 s / 447.4 MB, `>17.5 ms = 0`, 361 IDR). \*\* ReplayRS 3분 실녹화 (MP4 컨테이너 및 `stts` 검증): `VALORANT_2026-12-26_22-28-14.mp4` (1440p60 HEVC / 180.23 s, `>17.5 ms = 0`). † ReplayRS 6분 실녹화 (피크 IDR 측정): `Muse Dash` 실제 게임 녹화 (`2560×1440@60fps` HEVC `30 Mbps` / `360 s` / `21,640`프레임 / `1초` GOP, `v2.1.1` 실측, `1.0초` VBV 스무딩). 4개 프로세스 상세 내역은 [docs/BENCHMARKS.md](docs/BENCHMARKS.md) 참고.</sub>

<details>
<summary><strong>버전별 최적화 추이 보기 (프로토타입 → v1.0 → v2.0.0 → v2.4.1)</strong></summary>

| 항목 | 기존 / 구버전 | `ReplayRS v2.4.1` | 개선 폭 |
| --- | :---: | :---: | :---: |
| 캡처 상주 CPU (스핀 루프 → `v1.0` → `v2.4.1`) | `~20%` (1C) → `7.20%` (`0.45%` 전체) | **`3.42%`** (`0.214%` 전체) | **`v1.0` 대비 `-52.4%`** |
| 유휴 시 디스크 쓰기 (`v1.0` 초기 → `v2.4.1`) | `5 ops / 5 s` (상태 파일 쓰기) | **`0 ops / 0 B`** | **유휴 쓰기 완전 제거** |
| 상주 전용 VRAM (`v2.2.0` → `v2.4.1`) | `127.88 MB` (NV12 12–16 / WGC 3) | **`93.89 MB`** (NV12 6–8 / WGC 2) | **`-33.99 MB` (`-26.6%`)** |
| 1440p60 HEVC 활성 / 정지 VCN | `38.0–38.9%` (상시) | **활성 `13.03%` / 5초 정지 `0.72–1.34%`** | **`-66%` ~ `-98%`** |
| 360초 / 1.35 GiB FastStart 저장 | `4.2–4.7 s` (`IMFSinkWriter` + 2패스 재작성) | **`402.3 ms` (`3,429.3 MiB/s`)** (단일 패스 `mp4_fast`) | **약 10배 고속 (저장 지연 해소)** |
| MP4 `stts` 엔트리 / AAC PTS 드리프트 | `20,951`개 / `5.625 ms/hr` | **`1`개 (`16.667 ms`) / `0.000 ms/hr`** | **유리수 그리드 PTS + SPSC 오디오** |
| 설정 UI 유휴 CPU / Working Set | `~9.3%` (1C) / JA `144.3 MB` · ZH `212.7 MB` | **`0.000%`** / **JA `88.7–98.0 MB`** · **ZH `91.1 MB`** | **유휴 재그리기 0 / `-32% ~ -57%`** |
| 오디오 드리프트 & Win11 스케줄링 | Mutex 큐 / 기본 EcoQoS | **락프리 SPSC + 최소 깊이 PLL / `StateMask=0`** | **끊김 방지 · E코어 제한 해제** |

전체 측정 데이터와 최적화 원리는 [docs/BENCHMARKS.md](docs/BENCHMARKS.md)(영문)를 참고하세요.

</details>

---

## 설치 및 빠른 시작

### 1. 통합 설치 파일 (권장)
1. [GitHub Releases](https://github.com/Warabimochiy/ReplayRS/releases)에서 **`ReplayRS-Setup.exe`**(약 `6.4 MiB`)를 다운로드해 실행합니다.
2. 관리자 권한 없이 설치할 수 있으며, OS에 맞춰 64비트 또는 32비트 바이너리를 자동으로 설치합니다.
3. 실행 후 시스템 트레이에 상주하며, 트레이 아이콘을 **왼쪽 한 번 클릭**하면 설정 화면이 열립니다.

### 2. 포터블 모드 (레지스트리 변경 없음)
[GitHub Releases](https://github.com/Warabimochiy/ReplayRS/releases)의 포터블 ZIP(`portable.txt` 포함)을 압축 해제하거나, `ReplayRS.exe`와 같은 폴더에 빈 파일 <strong><code>portable.txt</code></strong>를 두기만 하면 활성화됩니다. 설정(`config.toml`)과 진단 로그(`diagnostic.log`)가 해당 폴더 안에 저장되며 Windows 레지스트리를 일절 수정하지 않습니다.

### 3. Scoop (개인 버킷)
```powershell
scoop bucket add replayrs https://github.com/Warabimochiy/scoop-bucket
scoop install replayrs/replayrs
```

### 빌드 출처 검증(SLSA) 및 SmartScreen 안내
공식 GitHub Releases에는 GitHub Actions로 생성된 **SLSA Build Provenance Attestations**가 포함됩니다. 실행 전 다음 명령으로 검증할 수 있습니다:
```powershell
gh attestation verify ReplayRS-Setup.exe -R Warabimochiy/ReplayRS
```
> 미서명 GitHub 바이너리는 최초 실행 시 SmartScreen 경고가 표시될 수 있습니다. SHA-256 검증 및 오탐 대응은 [SECURITY.md](SECURITY.md)를 참고하세요.

> **제로 의존 단독 실행 및 자동 업데이트 안내**: `v2.3.0`부터 공식 Windows MSVC 빌드는 CRT를 정적 링크(`+crt-static`)하므로 클린 Windows 환경에서도 **`VCRUNTIME140.dll` / Visual C++ 재배포 가능 패키지 설치가 필요 없습니다**(CI `dumpbin /dependents` 검증 통과). 앱 내부(**고급 → 시스템 및 진단**)에서 원클릭 최신 버전 확인 및 SHA-256 검증 업데이트를 지원합니다.

### 기본 단축키
- **`Ctrl + Shift + F10`**: 인스턴트 리플레이 즉시 저장
- **`Ctrl + Alt + F9`**: 수동 라이브 녹화 시작 / 중지 (추가 GPU 인코딩 부하 0)

---

## 주요 기능 한눈에 보기

| 카테고리 | 주요 기능 |
| --- | --- |
| **캡처** | 전체 모니터 (`DXGI` 커서 즉시 재시도 + 하이브리드 GPU 시 `WGC` 자동 폴백) · 특정 창 (**PUBG 등 독점 전체 화면 최소화 `[Min]` 및 가상 데스크톱 감지** / WGC 지연 연결 및 복원 자동 재연결) · 멀티 모니터 혼합 DPI 드래그 영역 지정 (`Region`) · 하드웨어 HDR→SDR 톤 매핑 · `15–120 fps` |
| **인코딩 & 버퍼** | **AV1 / HEVC / H.264** · 멀티 벤더 HW MFT (`AMD` / `NVIDIA` / `Intel` / `Microsoft DX12`) · **EcoQoS 해제 (`StateMask=0`) + MMCSS + 선택적 `+1` GPU 우선순위** · 최적화 NV12 풀 (`6–8`, 큐 `3–5`) & WGC `2` 버퍼 (`93.89 MB` VRAM) · `ICodecAPI::IsModifiable` 준수 / `Speed`·`Balanced` / 선택 `DPB=1` · **정지 화면 스마트 VFR (`Trim()` 병행)** · 유리수 그리드 `60.000 fps` · `5–600초` RAM 버퍼 |
| **오디오** | 이벤트 기반 **WASAPI** + **무핸들 Process Loopback (앱별 오디오 분리 / Discord·Spotify 제외 · Win11 24H2+ 공식 지원)** · **락프리 SPSC 링 (`32,768` 샘플) + 22 ms 최소 깊이 EMA 드리프트 PLL + 유리수 AAC PTS (`0.000 ms/hr`)** · **순수 Rust 마이크 DSP (80Hz HPF + 선택적 순수 Rust RNNoise AI 노이즈 억제 + 150ms 게이트 + 컴프레서/리미터)** · **ISO 표준 1 / 2 / 3트랙 AAC-LC (3트랙: 트랙 1 혼합 default=1 + 시스템 + 마이크 분리)** · 기본 장치 자동 추적 · 블루투스 HFP / 5.1·7.1 리샘플러 |
| **저장 & 수동 녹화** | **순수 Rust 단일 패스 FastStart MP4** (1.35 GiB **`402–422 ms`**) · **크래시 내성 순수 Rust Hybrid MP4 수동 녹화** (1초 GOP 플러시 · ms급 제로카피 Soft-Remux · 미완료 복구 UI) · **청크 슬랩 링 (`Arc<SlabChunk>`, 힙 할당 >99% 절감)** · **보조 빠른 저장 · 타임라인 북마크 (MP4 챕터 + YouTube 복사) · RawInput 게임패드 단축키 (제로 폴링) · 앱별 자동 프로필 (3초 디바운스)** · **무손실 1초 GOP 트리밍 · GPU `VideoProcessor` 가속 Discord 10/20 MiB 자동 압축 (`1.15–1.31 s`) & `CF_HDROP` 클립보드 복사** · 절전/잠금/배터리/프라이버시 자동 일시정지 & 5초 MFT 감시 |
| **UI · HUD · 트레이 · 업데이트** | Apple HIG × Fluent 2 × Linear 7페이지 다크 설정 UI (`Ctrl+K` 다국어 검색 · 실시간 반영) · **앱 내 버전 표시 및 WinHTTP + SHA-256 자동 업데이트** · **소프트웨어 Direct2D** 아크릴 알림 HUD 및 `● REC` 배지 (VRAM 누수 `0.00 MB` · 녹화 제외 기본 ON) · 자가 복구 3상태 트레이 · **12종 내장 알림음 + 무제한 사용자 지정 효과음 (WAV/MP3/FLAC 등) + 9가지 이벤트 타이밍 개별 설정** |
| **다국어 & 마이그레이션** | **4개 언어 런타임 즉시 전환** (`Auto` / `JA` / `EN` / `ZH-CN` / `KO`) · 포터블 모드 · 기존 `AmdReplayRS` 설정 및 자동 실행 자동 마이그레이션 |

<details>
<summary><strong>상세 기능 사양 펼치기 (해상도 · 비트레이트 · 링 버퍼 설계 · 진단 기능 등)</strong></summary>

- **해상도 및 프레임 페이싱**: `Native` / `1440p` / `1080p` / `720p` / `Custom` (`320×240` – `7680×4320`, NV12 짝수 자동 정렬). 고정밀 `CreateWaitableTimerExW` (`timeBeginPeriod` 미사용)와 Win11 EcoQoS 해제 + MMCSS 실시간 우선순위로 `15–120 fps`를 제어하며, 60fps 초과 시 NV12 GPU 서피스 풀을 6슬롯에서 8슬롯으로 자동 확장합니다.
- **HDR → SDR 톤 매핑**: DXGI 측은 `IDXGIOutput5::DuplicateOutput1`(scRGB fp16 / 10-bit PQ), WGC 측은 `R16G16B16A16Float`를 캡처하여 `ID3D11VideoContext1`으로 BT.709 Studio NV12로 하드웨어 변환합니다.
- **레이트 제어 & 링 버퍼 (`src/ring_buffer.rs`)**: Peak-Constrained `VBR` / `CBR` / `Quality`, `2–150 Mbps` (기본 `25 Mbps`), GOP `1–5초` (기본 `2초`), 리플레이 버퍼 길이 `5–600초` (기본 `60초`) 및 예상 RAM 사용량 실시간 표시. 분할 상환 O(1) GOP 정렬 제거 및 O(log N) 이진 탐색 스냅샷을 지원합니다.
- **오디오 상세 (`src/audio.rs`)**: AAC-LC `96 / 128 / 160 / 192 kbps`, 시스템 오디오 / 마이크 독립 게인 (`0–200%`), 락프리 공유 메모리 (`Local\ReplayRS_Telemetry_V4`) 기반 실시간 스테레오 피크 VU 미터, 위상 연속 리샘플러 (`NativeResamplerState`) 및 서라운드 다운믹스를 내장합니다.
- **출력 & 단일 패스 FastStart (`src/mp4_fast.rs` / `src/muxer.rs` / `src/app_detect.rs`)**: `{출력 폴더}/{AppName}/Replay_YYYY-MM-DD_HH-MM-SS.mp4` 형식으로 저장합니다(수동 녹화: `Recording_YYYY-MM-DD_HH-MM-SS.mp4`; Windows 예약어 `CON`/`NUL`, 잘못된 문자 및 파일명 충돌 안전 처리). 단일 패스로 `ftyp` + `moov` + 1초 인터리브 `mdat`를 기록해 Discord / X / YouTube / 브라우저에서 즉시 스트리밍 재생할 수 있습니다.
- **설정 UI & 진단 (`src/ui.rs` / `src/overlay.rs` / `src/sound.rs`)**: 개요 (Bento Grid · 최근 저장된 클립 목록) + 기본 설정 (3페이지) + 고급 설정 (3페이지). 시스템 호환성 사전 점검, 리포트 복사, 설정 내보내기/가져오기, 저장 경로·단축키·언어 유지 초기화, 512 KB UTF-8 안전 로테이션 진단 로그 뷰어, Direct2D 아크릴 유리 HUD (표시 유지 중 재그리기 0회), 외부 WAV 파일이 필요 없는 프로시저럴 48 kHz 스테레오 PCM 효과음을 제공합니다.

</details>

---

## 안티치트 안전성 및 개인정보 보호 설계

경쟁형 FPS의 커널 레벨 안티치트(**Vanguard / Ricochet / Easy Anti-Cheat / BattlEye** 등) 환경에서도 안심하고 상주시킬 수 있도록 **읽기 전용 표준 Windows API만** 사용해 설계했습니다.

- **DLL 인젝션 0 / API 후킹 0**: 게임 프로세스에 오버레이 DLL을 주입하거나 DirectX `Present()`를 후킹하지 않습니다. 영상은 Windows 컴포지터 표준 API(`DXGI Desktop Duplication` / `WGC`), 오디오는 사용자 모드 `WASAPI`만 사용합니다.
- **게임 메모리 읽기 0 / 커널 드라이버 0**: 앱별 자동 폴더 정리 및 창 목록 조회는 `GetForegroundWindow`와 최소 권한 `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` → `QueryFullProcessImageNameW`를 사용하며, 안티치트 드라이버가 `OpenProcess`를 거부하면 **프로세스 핸들을 열지 않는 읽기 전용 `NtQuerySystemInformation(SystemProcessIdInformation)`**으로 실행 파일명만 조회합니다(불가 시 창 제목 또는 `"Desktop"`으로 안전 폴백). `PROCESS_VM_READ`나 디버깅 권한은 일절 요구하지 않습니다.
- **텔레메트리 0 · 서드파티 HTTP 크레이트 0**: 분석·추적 데이터를 일절 전송하지 않습니다. 유일한 선택적 네트워크 요청은 Windows 네이티브 **WinHTTP(TLS 1.3 · HTTPS 전용 리디렉션)**를 통한 공식 GitHub Releases 확인/다운로드뿐이며, 스트리밍 **SHA-256** 검증 실패 시 즉시 중단합니다. 설정에서 「시작 시 최신 버전 자동 확인」을 끄면 100% 오프라인으로 동작합니다.
- **녹화 제외 (기본 ON)**: 설정 창, 알림 HUD, `● REC` 배지 모두에 `WDA_EXCLUDEFROMCAPTURE`를 적용해 녹화 영상이나 화면 공유에 노출되지 않습니다.

---

## 아키텍처 & 비주얼 아이덴티티

```mermaid
flowchart TB
  subgraph Daemon["ReplayRS.exe (상주 데몬 · CPU 0.214%)"]
    CAP["DXGI / WGC Capture<br/>(BGRA / HDR fp16 / 10-bit PQ)"]
    VP["D3D11 VideoProcessor<br/>(GPU 크롭 / 스케일 / HDR→SDR → NV12 풀 6–8)"]
    ENC["Async HW MFT Encoder · EcoQoS 해제 + MMCSS<br/>(AMD / NVIDIA / Intel / DX12 · SW 폴백)"]
    AUDIO["WASAPI Loopback & Mic · 락프리 SPSC<br/>(2048프레임 AAC-LC · 최소 깊이 PLL · 유리수 PTS)"]
    RING["Chunked Slab RAM Ring (Arc&lt;SlabChunk&gt;)<br/>0 ops / 0 B 유휴 SSD 쓰기"]
    MUX["단일 패스 FastStart MP4 &amp; 크래시 내성 Hybrid MP4<br/>(402.3 ms / 1.35 GiB · 챕터 · Soft-Remux)"]
    CAP -->|"VRAM 제로카피"| VP -->|"SlotLease / IMFTrackedSample"| ENC
    ENC --> RING
    AUDIO --> RING
    RING -->|"저장 단축키 (&lt; 1 ms 제로카피)"| MUX
    RING -.->|"LivePacket Tap (추가 GPU 부하 0 · 영상+오디오)"| MUX
  end

  subgraph UI["ReplayRS.exe --settings (분리 UI 자식 프로세스 · 종료 시 0 MB)"]
    GUI["eframe / egui 7페이지 다크 UI<br/>Bento Grid · VU 미터 · 로그"]
  end

  Daemon <-->|"Win32 IPC (WM_APP+*) + 락프리 공유 메모리"| UI
```

모든 아이콘은 외부 래스터 이미지 없이 Rust 내부의 **슈퍼샘플링 SDF(초타원 `n = 4.6`) 렌더러**(`src/brand_icon.rs`)로 모든 크기와 3가지 상태를 프로시저럴 생성합니다.

| 기본 / 리플레이 대기 (`Active`) | 수동 라이브 녹화 중 (`LiveRecording`) | 일시 정지됨 (`Paused`) |
| :---: | :---: | :---: |
| <img src="assets/app_preview_256.png" alt="Active Icon" width="68" /> | <img src="assets/icon_rec_preview_128.png" alt="Live Recording Icon" width="68" /> | <img src="assets/icon_pause_preview_128.png" alt="Paused Icon" width="68" /> |
| 옵시디언 + 루비 코어 | 발광 루비 림 + 강조 코어 | 차분한 그래파이트 + 일시 정지 바 |

전체 컬러 토큰과 `crates/replayrs-core` + 27개 모듈의 상세 설계는 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)(영문)를 참고하세요.

---

## 호환성 및 검증 매트릭스

**실제 기기에서 검증된 항목**과 **구현되었으나 물리 하드웨어 검증이 완료되지 않은 항목**을 명확히 구분합니다.

- **필수 OS**: Windows 10 (1809 / Build 17763+) 또는 Windows 11 (WGC: 1903+ / 녹화 제외: 2004+ / WGC 테두리 제거: Build 20348+)
- **지원 아키텍처**: x64 (`x86_64`) / x86 (`i686` 32비트, `/LARGEADDRESSAWARE`)

| 카테고리 | 항목 | 상태 | 상세 |
| --- | --- | :---: | --- |
| **OS** | Windows 11 (x64) | ✅ 실기 검증됨 | Windows 11 Pro 26H2 (Build 26300)에서 전체 기능 및 프로파일링 확인 |
| **OS** | Windows 10 (1809–22H2) | 🧪 구현됨 · 실기 미검증 | Build 판별 및 API 폴백 구현됨. 물리 Win10 PC 종합 검증 미실시 |
| **아키텍처** | x64 (`x86_64`) & x86 (`i686`) | ✅ 실기 검증됨 | 양 타깃 CI (`VCRUNTIME140` 제로 + 헤드리스 WARP/CPU MFT E2E + Linux Miri 코어 검증) 및 **96/96** 워크스페이스 테스트 (루트 89 + `replayrs-core` 7), x64 실기 HW + `ffmpeg` **13/13** E2E 검증 완료 (Process Loopback·3트랙 MP4·모노 고속 RNNoise·GPU VP Discord 10MB/64k 모노 CBR·Hybrid 복구·무손실 트림·챕터/EDL 포함) |
| **아키텍처** | ARM64 (`aarch64`) | ⚠️ 미검증 | Win11 ARM64에서 x64 에뮬레이션으로 설치 가능. 네이티브 빌드 미검증 |
| **GPU** | AMD Radeon (AMF / DX12 MFT) | ✅ 실기 검증됨 | Radeon RX 9070 XT에서 H.264 / HEVC / AV1 HW 녹화 및 리플레이 확인 (VRAM `93.89 MB`) |
| **GPU** | NVIDIA (NVENC) | ✅ 테스터 검증됨 | NVIDIA GeForce RTX 5070 Ti 환경에서 테스터 동작 검증 완료 |
| **GPU** | Intel (QSV) | 🧪 구현됨 · 실기 미검증 | PCI ID (`0x8086`), MFT 벤더 선택 및 `IsModifiable` 검사 구현·테스트 완료. 실기 미검증 |
| **GPU** | CPU 소프트웨어 H.264 폴백 | ✅ 실기 검증됨 | `hw_e2e_software_cpu_fallback_h264`로 MP4 생성 확인 |
| **캡처** | DXGI / Region / WGC 창 & 모니터 | ✅ 실기 검증됨 | `2560×1440@200Hz` (125% DPI) + `1080×1920` 환경에서 검증 완료 |
| **캡처** | HDR10 / scRGB → SDR 톤 매핑 | 🧪 구현됨 · 실기 미검증 | `DuplicateOutput1` / WGC fp16 구현됨. 물리 HDR 모니터 미검증 |
| **오디오** | WASAPI 루프백 · Process Loopback (Win11 24H2+) · 마이크 DSP/RNNoise · 1/2/3트랙 AAC | ✅ 실기 검증됨 | Win11 Build 26300에서 Process Loopback · 3트랙 (`Mixed`/`System`/`Mic`) · RNNoise를 HW E2E 및 `ffprobe`로 검증 완료 |
| **오디오** | 블루투스 HFP / 5.1·7.1 서라운드 변환 | 🧪 테스트됨 · 실기 미검증 | 위상 연속 리샘플러 및 다운믹스 유닛 테스트 완료. 실기 미검증 |
| **입력** | 물리 HID 게임패드 (RawInput 단축키) | 🧪 구현됨 · 실기 미검증 | `WM_INPUT` + `HidP_GetUsages` 조합 감지는 유닛 테스트 완료. 물리 Xbox/DualSense/Switch 컨트롤러 미검증 |
| **출력 / 배포** | MP4 FastStart & 통합 설치 파일 | ✅ 실기 검증됨 | `moov`/`stco`/`co64` 검증 및 Inno Setup 6.7.3 설치/제거 확인 |
| **지원 제외** | Windows 7/8/8.1 · macOS/Linux · RTMP 송출 | ❌ 미지원 | Windows 10/11 네이티브 로컬 녹화 전용 설계 |

> **실기 리포트 환영**: Intel GPU, HDR 모니터, Windows 10, 블루투스 / 서라운드 오디오, 물리 HID 게임패드 환경에서 테스트하셨다면 [Hardware Compatibility Report](https://github.com/Warabimochiy/ReplayRS/issues/new?template=compat_report.yml) 또는 [GitHub Discussions](https://github.com/Warabimochiy/ReplayRS/discussions)로 결과를 공유해 주세요(`ReplayRS.exe --compat-report`로 진단 텍스트를 자동 생성할 수 있습니다).

---

## 소스에서 빌드, 테스트 & CLI

사전 요구 사항: **Rust (stable, edition 2021)** + **Visual Studio Build Tools (Windows MSVC)** (`llvm-mingw` 설정 예시는 [`.cargo/config.toml.example`](.cargo/config.toml.example) 참고). 설치 파일 생성 시에만 **Inno Setup 6**(6.6+ 권장)이 필요합니다.

```powershell
# 64비트 / 32비트 릴리스 빌드 (Windows MSVC 표준)
cargo build --release --target x86_64-pc-windows-msvc
cargo build --release --target i686-pc-windows-msvc

# 워크스페이스 유닛 + 헤드리스 CI E2E 테스트 96건 (루트 89 + replayrs-core 7) / 실기 E2E 테스트 13건 (HW 12 + WinHTTP 1)
cargo test --workspace
cargo test -- --ignored --test-threads=1

# 통합 설치 파일 생성 (dist\ReplayRS-Setup.exe)
ISCC.exe /DX64ExePath="..\target\x86_64-pc-windows-msvc\release\ReplayRS.exe" `
         /DX86ExePath="..\target\i686-pc-windows-msvc\release\ReplayRS.exe" `
         installer\ReplayRS.iss
```

<details>
<summary><strong>고급 / 검증용 CLI 옵션 전체 보기</strong></summary>

| 옵션 | 설명 |
| --- | --- |
| `ReplayRS.exe` | 상주 데몬(시스템 트레이) 실행 |
| `ReplayRS.exe --settings [--tab <page>] [--search <query>] [--lang <auto\|ja\|en\|zh\|ko>] [--allow-capture]` | 분리된 설정 UI 직접 실행 (탭 · 검색어 · 임시 언어 · 녹화 제외 해제 지정 가능) |
| `ReplayRS.exe --compat-report [--out <path>] [--lang <auto\|ja\|en\|zh\|ko>]` | OS · GPU · MFT 인코더 · 디스크 여유 공간 호환성 리포트 출력 또는 저장 |
| `ReplayRS.exe --test-overlay [--with-pill] [--allow-capture] [--lang <auto\|ja\|en\|zh\|ko>]` | 아크릴 HUD 토스트(및 `● REC` 배지) 미리보기 |
| `ReplayRS.exe --test-record [h264\|hevc\|av1] [secs] [out_dir] [report]` | 지정 코덱으로 자동 리플레이 녹화 및 MP4 저장 E2E 테스트 실행 |
| `ReplayRS.exe --test-targets [out_dir] [report]` | Region 및 WGC Window 캡처 자동 테스트 실행 |
| `ReplayRS.exe --gen-icons [out_dir]` | 프로시저럴 `.ico` 및 미리보기 PNG 아이콘 재생성 |
| `ReplayRS.exe --refresh-shell-icons` | Windows 탐색기에 셸 아이콘 캐시 새로 고침 알림 |

</details>

---

## AI 활용 안내

ReplayRS 개발에서는 **AI(생성형 AI / 코딩 지원 에이전트)를 적극적으로 활용**하고 있습니다.

- **사람의 역할**: 요구 사항 정의, 설계 방향 및 UI/UX 결정, 물리 Windows 11 환경에서의 동작 검증 및 프로파일링 확인, 최종 리뷰와 릴리스 판단은 작성자(`warabiy`)가 주도합니다.
- **AI의 역할**: 저수준 Windows API(DXGI / WGC / Media Foundation / WASAPI / Win32 · Direct2D)의 Rust 구현, 프로파일링 기반 병목 분석과 최적화, 4개 언어 현지화, 문서 작성을 지원하는 데 사용합니다.
- **품질 보증**: 공개된 모든 수치와 동작 설명은 자동 유닛 테스트(x64 / x86 CI), 실기 하드웨어 E2E 테스트 및 실측 프로파일링으로 검증한 내용만 기재합니다. 물리 하드웨어에서 아직 검증되지 않은 기능은 위 호환성 매트릭스에 명시했습니다.

---

## 라이선스

[MIT License](LICENSE)(`Copyright (c) 2026 warabiy`)에 따라 공개됩니다.
