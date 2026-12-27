<div align="center">

<img src="assets/app_preview_256.png" alt="ReplayRS Icon" width="108" height="108" />

# ReplayRS

**面向 Windows 的超轻量、零拷贝 GPU 硬件即时回放与屏幕录制工具**

[![CI](https://github.com/Warabimochiy/ReplayRS/actions/workflows/ci.yml/badge.svg)](https://github.com/Warabimochiy/ReplayRS/actions/workflows/ci.yml)
[![Platform](https://img.shields.io/badge/Platform-Windows%2010%20%2F%2011-0A84FF?style=flat)](https://www.microsoft.com/windows)
[![Arch](https://img.shields.io/badge/Arch-x64%20%7C%20x86-26262C?style=flat)](docs/ARCHITECTURE.md)
[![Rust](https://img.shields.io/badge/Rust-2021-DEA584?style=flat&logo=rust)](https://www.rust-lang.org/)
[![UI](https://img.shields.io/badge/UI-JA%20%7C%20EN%20%7C%20ZH--CN%20%7C%20KO-30D158?style=flat)](#主要功能一览)
[![Dev](https://img.shields.io/badge/Dev-Human%20%2B%20AI-5E5CE6?style=flat)](#ai-辅助开发说明)
[![License](https://img.shields.io/badge/License-MIT-A1A1AA?style=flat)](LICENSE)

[English](README.md) · [日本語](README.ja.md) · **简体中文** · [한국어](README.ko.md)

[基准测试详情 (EN)](docs/BENCHMARKS.md) · [架构设计 (EN)](docs/ARCHITECTURE.md) · [更新日志 (EN)](CHANGELOG.md)

</div>

---

## 较传统方案轻量约 16 倍的常驻性能

**ReplayRS** 是一款使用 Rust 编写的 Windows 原生即时回放与手动录屏工具，主打 **近乎零后台负载、空闲时 SSD 写入完全为零、反作弊安全的只读采集**，让你随时定格游戏与桌面的精彩瞬间。

从画面采集、NV12 转换到硬件编码均在 GPU 显存（VRAM）内以零拷贝方式全程完成，仅将编码后的码流保存在分块 Slab（`Arc<SlabChunk>`）内存环形缓冲区中。设置 UI 运行在完全隔离的独立子进程内，关闭 UI 后后台守护进程的总 CPU 占用仅为 **0.214%**（在相同 PC 上较 AMD Adrenalin 的 `AMDRSServ` **轻量约 16 倍**）。

<div align="center">
  <img src="assets/benchmark_zh_cn.svg" alt="ReplayRS v2.4.1 与 AMDRSServ 性能基准对比图" width="100%" />
</div>

> **测试环境（同一台 PC）**：Windows 11 Pro 26H2 (Build 26300) / AMD Ryzen 7 5700X3D (8C/16T) / Radeon RX 9070 XT / 双 DisplayPort（`2560×1440@200Hz` 125% DPI 10-bit SDR + `1080×1920@180Hz` 竖屏）  
> **相同录制配置**：`2560×1440@60fps` · HEVC `30 Mbps` · `360 秒` RAM 缓冲 · 音频 `192 kbps`（AMD `HKCU:\Software\AMD\DVR` 于 `2026-12-27` 连续采样 31.40 秒；ReplayRS 10 秒采样＋实录视频解析）

| 指标 | 传统方案 (`AMDRSServ` / Adrenalin) | `ReplayRS v2.4.1`（UI 关闭） | `ReplayRS v2.4.1`（UI 打开·静音） |
| --- | :---: | :---: | :---: |
| **常驻守护进程 CPU（单核等效）** | `37.76–55.6%`（含 `AMDRSSrcExt` `38.71%`） | **`3.42%`**（约 11～16 倍轻量） | `5.43%` |
| **常驻守护进程 CPU（总计 16 线程）** | `2.36–3.5%` | **`0.214%`** | `0.339%` |
| **常驻专用显存（1440p60 HEVC）** | `1,855.09 MB`（整套 **`2,365.32 MB`**） | **`93.89 MB`**（**约 20～25 分之一**） | 软件 D2D 浮层显存泄漏 **`0.00 MB`** |
| **GPU `Video Codec Engine`（1440p60 HEVC）** | `68.26%`（峰值 `69.56%`） | **`13.03%`**（活跃） / **`0.72–1.34%`**（静止 5 秒参考值） | 较 AMD **低约 5～95 倍** |
| **GPU `3D` / `Compute` 引擎占用** | `Compute`: `1.90%`（`3D`: `0.00%`） | `3D`: **`0.52%`**（桌面活跃采样） | `v2.1.1` 完全静止采样为 `0.01%` |
| **360 秒 / 1.35 GiB FastStart 保存耗时** | 非 FastStart（末尾 `moov` · 未测） | **`402.3 ms` (`3,429.3 MiB/s`)** | 较 `v2.1.1`（`4.2–4.7 s`）**提速约 10 倍**（单遍 MP4） |
| **MP4 结构 / `stts` / AAC 漂移** | 末尾 `moov` · 无 `colr`/`pasp` · `stts=45`（`16.602–16.667 ms`, `>17.5 ms = 0`）\* | **`moov@32` · `stts=1`（`10,814f`）· `0.000 ms/hr`**\*\* | 已验证 `pasp` · `colr` · `hvcC` · `esds` |
| **6 分钟 1440p60 HEVC 峰值 IDR（1 秒 GOP）** | `2,174.5 KB`（平均 `957.3 KB` · 桌面 `10.4 Mbps`）\* | **`1,355 KB`（平均 `623 KB` · 游戏 `30 Mbps`）**† | **峰值 `-37.7%`**（1.0 秒 VBV 平滑） |
| **Win11 EcoQoS / 外部运行库依赖** | `Ctrl=0x0`（默认）· `VCRUNTIME140`＋80 个 Qt6＋WebEngine | **`StateMask=0x0`（已禁用）/ 零 `VCRUNTIME140`** | `+crt-static` 独立单文件运行 |
| **空闲时 SSD 写入** | `0 ops / 0 B`（RAM 缓冲模式） | **`0 ops / 0 B`** | **`0 ops / 0 B`** |
| **设置 UI CPU / 内存占用** | `0.000%` / `502.86 MB` WS（`992.78 MB` Priv＋`404.76 MB` 显存常驻） | **`0.000%` / `0 MB`**（未启动） | **`0.000%`** / **`88.7–98.0 MB`** (JA) · **`91.1 MB`** (ZH-CN) |
| **后台私有内存 / 句柄 / 线程** | `854.4 MB` / `2,147` / `112`（整套 `2.10 GB` / `8,428` / `297`） | `~82–87 MB` WS / **`1,333` 句柄** | — |
| **安装体积 / 可执行文件大小** | `559.6 MB`（`CNext` 目录 · UI 加载 258 DLL） | **`6.8 MB`** 单 `.exe`（内置纯 Rust RNNoise） | **缩小约 82 倍** |

<sub>\* AMD 样本：`unknown_replay_2026.12.27-21.45.mp4`（`2560×1440@60fps` HEVC / 360.0 s / 447.4 MB，`>17.5 ms = 0`，361 IDR）。\*\* ReplayRS 3 分钟实录（MP4 容器与 `stts` 校验）：`VALORANT_2026-12-26_22-28-14.mp4`（1440p60 HEVC / 180.23 s，`>17.5 ms = 0`）。† ReplayRS 6 分钟实录（峰值 IDR 实测）：`Muse Dash` 实录游戏视频（`2560×1440@60fps` HEVC `30 Mbps` / `360 s` / `21,640` 帧 / `1 秒` GOP，`v2.1.1` 实测，`1.0 秒` VBV 平滑）。完整 4 进程明细请参阅 [docs/BENCHMARKS.md](docs/BENCHMARKS.md)。</sub>

<details>
<summary><strong>展开各版本优化历程（原型 → v1.0 → v2.0.0 → v2.4.1）</strong></summary>

| 项目 | 传统 / 旧版本 | `ReplayRS v2.4.1` | 提升幅度 |
| --- | :---: | :---: | :---: |
| 采集常驻 CPU（自旋原型 → `v1.0` → `v2.4.1`） | `~20%` (1C) → `7.20%` (`0.45%` 总) | **`3.42%`** (`0.214%` 总) | **较 `v1.0` `-52.4%`** |
| 空闲时磁盘写入（`v1.0` 初期 → `v2.4.1`） | `5 ops / 5 s`（状态文件写入） | **`0 ops / 0 B`** | **空闲写入完全清零** |
| 常驻专用显存（`v2.2.0` → `v2.4.1`） | `127.88 MB`（NV12 12–16 / WGC 3） | **`93.89 MB`**（NV12 6–8 / WGC 2） | **`-33.99 MB` (`-26.6%`)** |
| 1440p60 HEVC 活跃 / 静止 VCN | `38.0–38.9%`（常驻） | **活跃 `13.03%` / 静止 5 秒 `0.72–1.34%`** | **`-66%` ～ `-98%`** |
| 360 秒 / 1.35 GiB FastStart 保存 | `4.2–4.7 s`（`IMFSinkWriter` + 双遍重写） | **`402.3 ms` (`3,429.3 MiB/s`)**（单遍 `mp4_fast`） | **提速约 10 倍（消除保存延迟）** |
| MP4 `stts` 条目 / AAC PTS 漂移 | `20,951` 条 / `5.625 ms/hr` | **`1` 条（`16.667 ms`）/ `0.000 ms/hr`** | **有理数网格 PTS + SPSC 音频** |
| 设置 UI 空闲 CPU / 工作集内存 | `~9.3%` (1C) / JA `144.3 MB` · ZH `212.7 MB` | **`0.000%`** / **JA `88.7–98.0 MB`** · **ZH `91.1 MB`** | **空闲重绘归零 / `-32% ～ -57%`** |
| 音频时钟漂移与 Win11 调度 | 互斥锁队列 / 默认 EcoQoS | **无锁 SPSC + 最小深度 PLL / `StateMask=0`** | **防断音、防能效核限频** |

完整测试数据与优化原理请参阅 [docs/BENCHMARKS.md](docs/BENCHMARKS.md)（英文）。

</details>

---

## 安装与快速上手

### 1. 通用安装版（推荐）
1. 前往 [GitHub Releases](https://github.com/Warabimochiy/ReplayRS/releases) 下载并运行 **`ReplayRS-Setup.exe`**（约 `6.4 MiB`）。
2. 无需管理员权限，安装程序会根据系统自动部署原生 64 位或 32 位可执行文件。
3. 启动后静默常驻系统托盘，**左键单击** 托盘图标即可打开设置界面。

### 2. 便携版（不写入注册表）
解压 [GitHub Releases](https://github.com/Warabimochiy/ReplayRS/releases) 中的便携版 ZIP（已内置 `portable.txt`），或在 `ReplayRS.exe` 所在目录中放置一个名为 **`portable.txt`** 的空文件即可启用。配置文件（`config.toml`）与诊断日志（`diagnostic.log`）将全部保存在同目录内，不修改任何 Windows 注册表项。

### 3. Scoop（个人源）
```powershell
scoop bucket add replayrs https://github.com/Warabimochiy/scoop-bucket
scoop install replayrs/replayrs
```

### 构建溯源校验（SLSA）与 SmartScreen 说明
官方 GitHub Releases 附带 GitHub Actions 生成的 **SLSA Build Provenance Attestations**，运行前可使用以下命令验证：
```powershell
gh attestation verify ReplayRS-Setup.exe -R Warabimochiy/ReplayRS
```
> 未签名的 GitHub 发布文件首次运行可能触发 SmartScreen 提示，SHA-256 校验与误报说明请参阅 [SECURITY.md](SECURITY.md)。

> **零依赖独立运行与自动更新说明**：自 `v2.3.0` 起，官方 Windows MSVC 构建版已静态链接 CRT（`+crt-static`），在纯净 Windows 环境中 **无需安装 `VCRUNTIME140.dll` / Visual C++ 可再发行程序包**（CI 通过 `dumpbin /dependents` 自动校验）。内置版本显示与一键 SHA-256 校验更新（安装向导支持 EN / JA / KO，应用界面完整支持简体中文）。

### 默认快捷键
- **`Ctrl + Shift + F10`**：立即保存即时回放
- **`Ctrl + Alt + F9`**：开始 / 停止常规手动录制（零额外 GPU 编码开销）

---

## 主要功能一览

| 分类 | 核心特性 |
| --- | --- |
| **画面采集** | 整个显示器（`DXGI` 光标即时重试 + 双显卡自动回退 `WGC`） · 指定窗口（**支持 PUBG 等独占全屏最小化 `[Min]` 与虚拟桌面发现** / WGC 延迟挂载与恢复自动重连） · 多显示器混合 DPI 交互式自定义区域框选（`Region`） · 硬件 HDR→SDR 色调映射 · `15–120 fps` |
| **编码与缓冲** | **AV1 / HEVC / H.264** · 多厂商硬件 MFT（`AMD` / `NVIDIA` / `Intel` / `Microsoft DX12`） · **禁用 EcoQoS（`StateMask=0`）+ MMCSS + 可选 `+1` GPU 优先级** · 精简 NV12 池（`6–8`, 队列 `3–5`）与 WGC `2` 缓冲（`93.89 MB` 显存） · `ICodecAPI::IsModifiable` 检查 / `Speed`·`Balanced` / 可选 `DPB=1` · **静态智能 VFR（含 `Trim()`）** · 有理数 `60.000 fps` · `5–600 秒` RAM 缓冲 |
| **音频处理** | 事件驱动 **WASAPI** + **无句柄 Process Loopback（按应用音频隔离 / 排除 Discord·Spotify，Win11 24H2+ 官方支持）** · **无锁 SPSC 环形缓冲（`32,768` 采样）+ 22 ms 最小深度 EMA 漂移 PLL + 有理数 AAC PTS（`0.000 ms/hr`）** · **纯 Rust 麦克风 DSP（80Hz 高通 + 可选纯 Rust RNNoise AI 降噪 + 150ms 噪声门 + 压缩器/限幅器）** · **ISO 标准 1 / 2 / 3 音轨 AAC-LC（3 轨：轨道 1 混合 default=1 + 系统 + 麦克风）** · 默认设备热切换 · 蓝牙 HFP / 5.1·7.1 混缩 |
| **保存与录制** | **纯 Rust 单遍 FastStart MP4**（1.35 GiB **`402–422 ms`**） · **抗崩溃纯 Rust Hybrid MP4 手动录制**（1 秒 GOP 落盘 · 停止毫秒级零拷贝 Soft-Remux · 修复工具） · **分块 Slab 环形缓冲（`Arc<SlabChunk>`，堆分配 >99% 减少）** · **第二快速保存、时间轴书签（MP4 章节 + YouTube 时间戳复制）、RawInput 手柄快捷键（零轮询）与按应用自动配置（3 秒防抖）** · **无损 1 秒 GOP 剪辑、GPU `VideoProcessor` 加速 Discord 10/20 MiB 自动压缩（`1.15–1.31 s`）与 `CF_HDROP` 剪贴板复制** · 休眠/锁屏/电池/隐私自动暂停与 5 秒 MFT 看门狗 |
| **UI · 浮层 · 托盘 · 更新** | Apple HIG × Fluent 2 × Linear 7 页深色设置 UI（`Ctrl+K` 多语言搜索 · 实时生效） · **内置版本显示与 WinHTTP + SHA-256 自动更新** · **软件 Direct2D** 亚克力通知浮层与 `● REC` 指示条（显存泄漏 `0.00 MB` · 隐私防录默认开启） · 自愈 3 状态托盘 · **12 种内置提示音 + 无限自定义音效 (WAV/MP3/FLAC 等) + 9 种触发时机独立配置** |
| **多语言与迁移** | **4 种语言运行时即时切换**（`Auto` / `JA` / `EN` / `ZH-CN` / `KO`） · 便携模式 · 自动无感迁移旧版 `AmdReplayRS` 配置与开机自启 |

<details>
<summary><strong>展开完整功能规格（分辨率、码率、环形缓冲设计、诊断功能等）</strong></summary>

- **分辨率与帧率控制**：`Native` / `1440p` / `1080p` / `720p` / `Custom`（`320×240` – `7680×4320`，自动按 NV12 偶数对齐）。通过高精度 `CreateWaitableTimerExW`（不使用 `timeBeginPeriod`）与 Win11 EcoQoS 禁用 + MMCSS 实时优先级控制 `15–120 fps` 节奏，超过 60 fps 时自动将 NV12 GPU 表面池从 6 槽扩展至 8 槽。
- **HDR → SDR 色调映射**：DXGI 路径使用 `IDXGIOutput5::DuplicateOutput1`（scRGB fp16 / 10-bit PQ），WGC 路径采集 `R16G16B16A16Float`，通过 `ID3D11VideoContext1` 在硬件端转换为 BT.709 Studio NV12。
- **码率控制与环形缓冲（`src/ring_buffer.rs`）**：峰值受限 `VBR` / `CBR` / `Quality`，`2–150 Mbps`（默认 `25 Mbps`），GOP `1–5 秒`（默认 `2 秒`），回放缓冲时长 `5–600 秒`（默认 `60 秒`）并实时估算 RAM 占用。采用均摊 O(1) GOP 对齐淘汰与 O(log N) 二分查找快照切片。
- **音频细节（`src/audio.rs`）**：AAC-LC `96 / 128 / 160 / 192 kbps`，系统声音 / 麦克风独立增益（`0–200%`），基于无锁共享内存（`Local\ReplayRS_Telemetry_V4`）的实时立体声峰值 VU 表，内置相位连续重采样器（`NativeResamplerState`）与多声道混缩。
- **输出与单遍 FastStart（`src/mp4_fast.rs` / `src/muxer.rs` / `src/app_detect.rs`）**：按 `{输出目录}/{AppName}/Replay_YYYY-MM-DD_HH-MM-SS.mp4` 保存（手动录制为 `Recording_YYYY-MM-DD_HH-MM-SS.mp4`；安全过滤 Windows 保留名 `CON`/`NUL`、非法字符并自动处理重名冲突）。单遍直接顺序写出 `ftyp` + `moov` + 1 秒交错 `mdat`，支持在 Discord / X / YouTube 及浏览器中即点即播。
- **设置 UI 与诊断（`src/ui.rs` / `src/overlay.rs` / `src/sound.rs`）**：概览（Bento Grid 与最近保存片段列表）+ 基本设置（3 页）+ 高级设置（3 页）。内置系统兼容性预检、报告复制、配置导出/导入、保留路径、快捷键与语言的重置、512 KB UTF-8 安全轮转诊断日志查看器、Direct2D 亚克力透明浮层（停留期间 0 次重绘），以及无需外部 WAV 文件的程序化 48 kHz 立体声 PCM 提示音。

</details>

---

## 反作弊安全性与隐私设计

为了在搭载内核级反作弊系统（**Vanguard / Ricochet / Easy Anti-Cheat / BattlEye** 等）的竞技 FPS 游戏中安心常驻，ReplayRS 从底层起仅使用 **只读的标准 Windows API**：

- **零 DLL 注入 / 零 API 钩子**：绝不向游戏进程注入浮层 DLL 或 Hook DirectX `Present()`。画面仅通过 Windows 合成器标准 API（`DXGI Desktop Duplication` / `WGC`）获取，音频仅使用用户态 `WASAPI`。
- **零游戏内存读取 / 零内核驱动**：按应用分文件夹与窗口枚举仅调用 `GetForegroundWindow` 与最小权限 `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` → `QueryFullProcessImageNameW`；当反作弊驱动拒绝 `OpenProcess` 时，自动回退到 **无需打开进程句柄的只读 `NtQuerySystemInformation(SystemProcessIdInformation)`** 仅查询可执行文件名（否则安全回退至窗口标题或 `"Desktop"`），绝不请求 `PROCESS_VM_READ` 或调试权限。
- **零遥测 / 零第三方 HTTP 依赖**：绝不上传任何分析或追踪数据。唯一可选的网络请求是通过 Windows 原生 **WinHTTP（TLS 1.3 · 仅限 HTTPS 重定向）** 从 GitHub Releases 检查与下载更新，并执行流式 **SHA-256** 失败即中止校验；在设置中关闭「启动时自动检查最新版本」即可 100% 离线运行。
- **隐私防录（默认开启）**：设置窗口、通知浮层与 `● REC` 指示条均启用 `WDA_EXCLUDEFROMCAPTURE`，不会出现在录像或屏幕共享画面中。

---

## 架构与视觉设计

```mermaid
flowchart TB
  subgraph Daemon["ReplayRS.exe（常驻守护进程 · CPU 0.214%）"]
    CAP["DXGI / WGC Capture<br/>(BGRA / HDR fp16 / 10-bit PQ)"]
    VP["D3D11 VideoProcessor<br/>(GPU 裁剪 / 缩放 / HDR→SDR → NV12 池 6–8)"]
    ENC["Async HW MFT Encoder · 禁用 EcoQoS + MMCSS<br/>(AMD / NVIDIA / Intel / DX12 · SW 回退)"]
    AUDIO["WASAPI Loopback & Mic · 无锁 SPSC<br/>(2048 帧 AAC-LC · 最小深度 PLL · 有理数 PTS)"]
    RING["Chunked Slab RAM Ring (Arc&lt;SlabChunk&gt;)<br/>0 ops / 0 B 空闲 SSD 写入"]
    MUX["单遍 FastStart MP4 &amp; 抗崩溃 Hybrid MP4<br/>(402.3 ms / 1.35 GiB · 章节 · Soft-Remux)"]
    CAP -->|"VRAM 零拷贝"| VP -->|"SlotLease / IMFTrackedSample"| ENC
    ENC --> RING
    AUDIO --> RING
    RING -->|"保存快捷键 (&lt; 1 ms 零拷贝)"| MUX
    RING -.->|"LivePacket Tap（零额外 GPU 负载 · 视频+音频）"| MUX
  end

  subgraph UI["ReplayRS.exe --settings（独立 UI 子进程 · 关闭时 0 MB）"]
    GUI["eframe / egui 7 页深色 UI<br/>Bento Grid · VU 电平表 · 日志"]
  end

  Daemon <-->|"Win32 IPC (WM_APP+*) + 无锁共享内存"| UI
```

所有图标均不依赖外部位图素材，由 Rust 内置的 **超采样 SDF（超椭圆 `n = 4.6`）渲染器**（`src/brand_icon.rs`）按全尺寸与 3 种状态程序化生成：

| 正常 / 回放待机 (`Active`) | 常规手动录制中 (`LiveRecording`) | 已暂停 (`Paused`) |
| :---: | :---: | :---: |
| <img src="assets/app_preview_256.png" alt="Active Icon" width="68" /> | <img src="assets/icon_rec_preview_128.png" alt="Live Recording Icon" width="68" /> | <img src="assets/icon_pause_preview_128.png" alt="Paused Icon" width="68" /> |
| 黑曜石 + 红宝石核心 | 发光红宝石边框 + 强化核心 | 柔和石墨灰 + 暂停双竖条 |

完整配色令牌与 `crates/replayrs-core` ＋全部 27 个模块的详细设计请参阅 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)（英文）。

---

## 兼容性与验证矩阵

下文明确区分了 **已在物理实机验证的项目** 与 **已完成实现但尚未在物理硬件上验证的项目**。

- **系统要求**：Windows 10（1809 / Build 17763+）或 Windows 11（WGC：1903+ / 隐私防录：2004+ / WGC 无边框：Build 20348+）
- **支持架构**：x64（`x86_64`）与 x86（`i686` 32 位，`/LARGEADDRESSAWARE`）

| 分类 | 项目 | 状态 | 说明 |
| --- | --- | :---: | --- |
| **操作系统** | Windows 11 (x64) | ✅ 实机已验证 | 已在 Windows 11 Pro 26H2 (Build 26300) 完成全功能与性能采样验证 |
| **操作系统** | Windows 10 (1809–22H2) | 🧪 已实现 · 实机未验证 | 已实现 Build 检测与 API 回退；尚未在物理 Win10 主机上全面测试 |
| **架构** | x64 (`x86_64`) & x86 (`i686`) | ✅ 实机已验证 | 双目标 CI（零 `VCRUNTIME140` + 无头 WARP/CPU MFT E2E + Linux Miri 核心验证）与 **96/96** 工作区测试（根包 89 + `replayrs-core` 7）；x64 实机 HW + `ffmpeg` **13/13** E2E 已验证（含 Process Loopback、3 轨 MP4、单声道加速 RNNoise、GPU VP Discord 10MB / 64k 单声道 CBR、Hybrid 修复、无损剪辑与章节/EDL） |
| **架构** | ARM64 (`aarch64`) | ⚠️ 未验证 | 可在 Win11 ARM64 上通过 x64 模拟运行；原生 ARM64 构建未测试 |
| **GPU** | AMD Radeon (AMF / DX12 MFT) | ✅ 实机已验证 | 已在 Radeon RX 9070 XT 上验证 H.264 / HEVC / AV1 硬件录制与回放（显存 `93.89 MB`） |
| **GPU** | NVIDIA (NVENC) | ✅ 测试者已验证 | 已完成 NVIDIA GeForce RTX 5070 Ti 环境实机测试验证 |
| **GPU** | Intel (QSV) | 🧪 已实现 · 实机未验证 | 已实现 PCI ID（`0x8086`）、MFT 厂商选择与 `IsModifiable` 校验；实机未验证 |
| **GPU** | CPU 软件 H.264 回退 | ✅ 实机已验证 | 已通过 `hw_e2e_software_cpu_fallback_h264` 验证 MP4 生成 |
| **采集** | DXGI / Region / WGC 窗口与显示器 | ✅ 实机已验证 | 已在 `2560×1440@200Hz` (125% DPI) + `1080×1920` 环境下验证 |
| **采集** | HDR10 / scRGB → SDR 色调映射 | 🧪 已实现 · 实机未验证 | 已实现 `DuplicateOutput1` / WGC fp16；尚未连接物理 HDR 显示器验证 |
| **音频** | WASAPI 环回、Process Loopback (Win11 24H2+)、麦克风 DSP/RNNoise、1/2/3 轨 AAC | ✅ 实机已验证 | 已在 Win11 Build 26300 上通过 HW E2E 与 `ffprobe` 验证 Process Loopback、3 轨 MP4（`Mixed`/`System`/`Mic`）与 RNNoise |
| **音频** | 蓝牙 HFP / 5.1·7.1 环绕声转换 | 🧪 已单测 · 实机未验证 | 相位连续重采样与混缩已通过单元测试；物理蓝牙/环绕声设备未验证 |
| **输入** | 物理 HID 手柄（RawInput 快捷键） | 🧪 已实现 · 实机未验证 | `WM_INPUT` + `HidP_GetUsages` 组合键检测已通过单元测试；物理 Xbox/DualSense/Switch 手柄未验证 |
| **输出 / 分发** | MP4 FastStart 与通用安装包 | ✅ 实机已验证 | 已验证 `moov`/`stco`/`co64` 及 Inno Setup 6.7.3 安装与卸载 |
| **不在支持范围** | Windows 7/8/8.1 · macOS/Linux · RTMP 推流 | ❌ 不支持 | 专为 Windows 10/11 原生本地录制设计 |

> **欢迎提交实机报告**：如果你在 Intel GPU、HDR 显示器、Windows 10、蓝牙 / 环绕声设备或物理 HID 手柄上进行了测试，欢迎通过 [Hardware Compatibility Report](https://github.com/Warabimochiy/ReplayRS/issues/new?template=compat_report.yml) 或 [GitHub Discussions](https://github.com/Warabimochiy/ReplayRS/discussions) 分享结果（可运行 `ReplayRS.exe --compat-report` 自动生成诊断摘要）。

---

## 从源码构建、测试与 CLI

前置条件：**Rust (stable, edition 2021)** + **Visual Studio Build Tools (Windows MSVC)**（若使用 `llvm-mingw`，请参阅 [`.cargo/config.toml.example`](.cargo/config.toml.example)）。仅生成安装包时需要 **Inno Setup 6**（建议 6.6+）。

```powershell
# 构建 64 位 / 32 位 Release 可执行文件（Windows MSVC）
cargo build --release --target x86_64-pc-windows-msvc
cargo build --release --target i686-pc-windows-msvc

# 运行 96 项工作区单元 + 无头 CI E2E 测试（根包 89 + replayrs-core 7）/ 13 项实机 E2E 测试（12 项 HW + 1 项 WinHTTP）
cargo test --workspace
cargo test -- --ignored --test-threads=1

# 生成通用安装程序（dist\ReplayRS-Setup.exe）
ISCC.exe /DX64ExePath="..\target\x86_64-pc-windows-msvc\release\ReplayRS.exe" `
         /DX86ExePath="..\target\i686-pc-windows-msvc\release\ReplayRS.exe" `
         installer\ReplayRS.iss
```

<details>
<summary><strong>展开高级 / 验证用 CLI 参数一览</strong></summary>

| 命令 | 说明 |
| --- | --- |
| `ReplayRS.exe` | 启动后台常驻守护进程（系统托盘） |
| `ReplayRS.exe --settings [--tab <page>] [--search <query>] [--lang <auto\|ja\|en\|zh\|ko>] [--allow-capture]` | 直接打开独立设置 UI（可指定页面、搜索词、临时语言、允许被录屏） |
| `ReplayRS.exe --compat-report [--out <path>] [--lang <auto\|ja\|en\|zh\|ko>]` | 输出或保存 OS、GPU、MFT 编码器与磁盘可用空间兼容性报告 |
| `ReplayRS.exe --test-overlay [--with-pill] [--allow-capture] [--lang <auto\|ja\|en\|zh\|ko>]` | 预览亚克力通知浮层（及可选的 `● REC` 指示条） |
| `ReplayRS.exe --test-record [h264\|hevc\|av1] [secs] [out_dir] [report]` | 使用指定编解码器运行自动回放录制与 MP4 保存 E2E 测试 |
| `ReplayRS.exe --test-targets [out_dir] [report]` | 运行 Region 与 WGC Window 采集自动测试 |
| `ReplayRS.exe --gen-icons [out_dir]` | 重新生成程序化 `.ico` 与预览 PNG 图标素材 |
| `ReplayRS.exe --refresh-shell-icons` | 通知 Windows 资源管理器刷新外壳图标缓存 |

</details>

---

## AI 辅助开发说明

ReplayRS 在开发过程中 **积极使用了 AI（生成式 AI / 编程辅助代理）**：

- **人类主导部分**：需求定义、设计方向与 UI/UX 决策、Windows 11 物理实机测试与性能分析、最终代码审查及发布决策均由作者（`warabiy`）主导。
- **AI 辅助部分**：用于辅助编写底层 Windows API 的 Rust 实现（DXGI / WGC / Media Foundation / WASAPI / Win32 与 Direct2D）、基于性能分析的瓶颈排查与优化、4 语言本地化及文档撰写。
- **质量保障**：所有公开的指标与可用性声明均经过自动单元测试（x64 / x86 CI）、实机硬件 E2E 测试与实测性能采样验证；尚未在物理硬件上验证的功能已在上方的兼容性矩阵中明确标注。

---

## 许可证

本项目基于 [MIT License](LICENSE)（`Copyright (c) 2026 warabiy`）开源。
