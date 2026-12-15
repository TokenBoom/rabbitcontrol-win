# rabbitcontrol-win 性能优化基线与决策报告

## 1. 测试环境

| 项 | 实测环境值 |
|---|---|
| 操作系统 | Microsoft Windows 10 专业版 `10.0.19045`（Build 19045） |
| GPU / 驱动 | NVIDIA GeForce GTX 970（驱动 `32.0.15.6094` / 560.94）<br>另存在 GameViewer Virtual Display Adapter（`15.6.5.199`） |
| Rust 工具链 | `rustc 1.98.1 (48a229cea 2026-09-01)`（`stable-x86_64-pc-windows-gnu`，编译命令附加 `--ignore-rust-version`） |
| 依赖核心库 | `rabbitcontrol-core` tag `v0.2.71`（本次未改动跨平台核心仓库） |

## 2. 阶段 0–5 落地清单

| 阶段 | 内容 | 主要文件 |
|---|---|---|
| 阶段 0 | `rc-cli loopback` 分段耗时与呈现间隔抖动报表 | [loopback.rs](file:///d:/code/rabbitcontrol/rabbitcontrol-win/crates/rc-cli/src/cmd/loopback.rs) |
| 统一开关 | `PerfFlags` 运行期开关与环境变量覆盖解析 | [perf_flags.rs](file:///d:/code/rabbitcontrol/rabbitcontrol-win/crates/rc-appcore/src/perf_flags.rs) |
| 阶段 1.1 | MMCSS 线程调度（`"Games"` / `"Pro Audio"`）及音频线程接入 | [qos.rs](file:///d:/code/rabbitcontrol/rabbitcontrol-win/crates/rc-win32core/src/qos.rs)、[lib.rs](file:///d:/code/rabbitcontrol/rabbitcontrol-win/crates/rc-win32core/src/lib.rs)、[capture.rs](file:///d:/code/rabbitcontrol/rabbitcontrol-win/crates/rc-audio-win/src/capture.rs)、[process_loopback.rs](file:///d:/code/rabbitcontrol/rabbitcontrol-win/crates/rc-audio-win/src/process_loopback.rs) |
| 阶段 1.2 | `PowerThrottlingGuard` 退出 Win11 EcoQoS 与后台定时器节流 | [power.rs](file:///d:/code/rabbitcontrol/rabbitcontrol-win/crates/rc-win32core/src/power.rs) |
| 阶段 1.3 | `precise_wait_until` 高分辨率可等待定时器 + 会话级 `SessionPerfGuard` | [timer.rs](file:///d:/code/rabbitcontrol/rabbitcontrol-win/crates/rc-win32core/src/timer.rs)、[lib.rs](file:///d:/code/rabbitcontrol/rabbitcontrol-win/crates/rc-platform-win/src/lib.rs) |
| 阶段 2.1–2.2 | 移除设备级队列限制，渲染器接入 Tearing 探测、可等待对象与热切换 | [lib.rs](file:///d:/code/rabbitcontrol/rabbitcontrol-win/crates/rc-d3d11/src/lib.rs)、[lib.rs](file:///d:/code/rabbitcontrol/rabbitcontrol-win/crates/rc-render-win/src/lib.rs) |
| 阶段 2.3 | D2D1 / DirectWrite 后台缓冲自绘 HUD（信号条、RTT/FPS、Toast、退出提示） | [hud.rs](file:///d:/code/rabbitcontrol/rabbitcontrol-win/crates/rc-render-win/src/hud.rs) |
| 阶段 2.4 / 3 | 独立 `WS_POPUP` 沉浸窗口 + Raw Input + `WH_KEYBOARD_LL` + 相对鼠标锁定 | [immersive_window.rs](file:///d:/code/rabbitcontrol/rabbitcontrol-win/crates/rc-ui/src/ui/immersive_window.rs)、[session_view.rs](file:///d:/code/rabbitcontrol/rabbitcontrol-win/crates/rc-ui/src/app/pages/session_view.rs)、[mod.rs](file:///d:/code/rabbitcontrol/rabbitcontrol-win/crates/rc-ui/src/app/mod.rs) |
| 阶段 5.1 | HLSL 像素着色器色彩转换（BT.709 有限范围 BGRA → NV12 + 光标叠加） | [csc.rs](file:///d:/code/rabbitcontrol/rabbitcontrol-win/crates/rc-capture-win/src/csc.rs)、[dxgi.rs](file:///d:/code/rabbitcontrol/rabbitcontrol-win/crates/rc-capture-win/src/dxgi.rs) |
| 阶段 5.4 | WASAPI 播放侧 `IAudioClient3` 最小周期低延迟流与自动回退 | [lib.rs](file:///d:/code/rabbitcontrol/rabbitcontrol-win/crates/rc-audio-win/src/lib.rs) |

## 3. 功能开关（环境变量可随时回退）

| 环境变量 | 可选值 | 默认值 | 说明 |
|---|---|---|---|
| `RC_PRESENT_MODE` | `auto` / `vsync` / `tearing` | `auto` | `auto` 在 `CheckFeatureSupport` 通过时自动允许 `DXGI_PRESENT_ALLOW_TEARING` |
| `RC_IMMERSIVE_HWND` | `on` / `off`（`1`/`0`/`true`/`false`） | `on` | 全屏时切入独立顶层 `WS_POPUP` HWND 沉浸窗口，关掉可退回原 XAML 全屏 |
| `RC_RAW_INPUT` | `on` / `off` | `on` | 沉浸窗口使用 `WM_INPUT` + `GetRawInputBuffer` 采集鼠标，关闭回退 `WM_MOUSEMOVE` |
| `RC_CSC` | `vp` / `shader` | `vp` | 采集端 BGRA → NV12 默认走固定功能 `VideoProcessor`，设 `shader` 切换 HLSL 路径 |
| `RC_AUDIO_LOW_LATENCY` | `on` / `off` | `on` | 控制端 WASAPI 播放优先尝试 `IAudioClient3::InitializeSharedAudioStream` |

## 4. 实测数据汇总

### 4.1 5 秒合成全链路回环（`rc-cli loopback --source synthetic --duration 5`，1080p @ 60 fps H.264 8 Mbps）

- **总览**：采集 287 帧 · 编码 287 帧 · 呈现 286 帧（`57.2 fps`）· 未完成 0 · 管线端到端 `p50 = 4.6 ms` / `p95 = 8.7 ms` / `p99 = 19.2 ms`
- **分段耗时（仅成功上屏帧）**：
  - 采集→编码前：`p50 = 0.0 ms` · `p95 = 0.0 ms` · `p99 = 0.2 ms`
  - 编码（Media Foundation）：`p50 = 4.2 ms` · `p95 = 6.6 ms` · `p99 = 18.0 ms`
  - 打包发送：`p50 = 0.0 ms` · `p95 = 0.0 ms` · `p99 = 0.0 ms`
  - 解码（Media Foundation）：`p50 = 0.3 ms` · `p95 = 0.7 ms` · `p99 = 3.4 ms`
  - 呈现（D3D11）：`p50 = 0.1 ms` · `p95 = 0.1 ms` · `p99 = 0.5 ms`
- **呈现间隔**：`n = 285` · `p50 = 16.7 ms` · `p99 = 36.4 ms` · 抖动（`p99 - p50`）= `19.7 ms`（对比阶段 1 初期 3 秒回环的 `p99 = 45.2 ms` / 抖动 `28.6 ms` 收敛明显）

### 4.2 DXGI 桌面复制与着色器色彩转换校验

- **DXGI 回环（`--source dxgi`）**：当前命令执行环境没有可访问的活动交互桌面会话（`DuplicateOutput 失败：拒绝访问 0x80070005`），需在已解锁本地桌面会话中由人工实机补测 PresentMon `PresentMode` 与端到端高速摄像。
- **着色器色彩转换画质校验（`csc::tests::shader_csc_matches_bt709_above_45db_psnr`）**：在 GTX 970 上实跑通过，HLSL 像素着色器输出的 NV12（Y `R8_UNORM` + UV `R8G8_UNORM`）与 BT.709 有限范围参考公式对比，Y 与 UV 平面 PSNR 均高于 `45 dB`。

## 5. 阶段 4 决策门结论

| 选做项 | 决策 | 依据 |
|---|---|---|
| 5.1 着色器色彩转换 | **已实施（开关 `RC_CSC=shader`）** | 为后续 YUV444 / P010 HDR 及消除驱动 `VideoProcessor` 色域差异提供确定性路径；GPU 单测验证通过 |
| 5.4 `IAudioClient3` 低延迟播放 | **已实施（开关 `RC_AUDIO_LOW_LATENCY`）** | 改造成本低、不支持时无缝回退标准共享流，不改写被控端 loopback 路径 |
| 5.2 NVENC 直连（含 RFI） | **暂缓** | 1) 实测 MF 硬件编码 `p50 = 4.2 ms` 已足够低；2) 仓库未引入 NVIDIA 官方 `nvEncodeAPI.h` 头文件且缺少多代硬件驱动矩阵；3) 参考帧失效（RFI）需先扩展 `rabbitcontrol-core` 丢包帧号反馈协议 |
| 5.3 D3D11VA 直连解码 | **不实施** | 实测 MF 硬件解码 `p50 = 0.3 ms`、`p95 = 0.7 ms`，完全不是管线瓶颈，无需引入数千行码流解析与 DPB 管理代码 |

## 6. 原厂三厂 SDK 解码器与渲染器公平 A/B 基线（2026-12-13，`feat/win-native-decoders` @ `14716bd` / 终审修齐 `49c7b44`）

测试机：`tUXSwrcZU7v2eL5q`（Intel UHD Graphics `0x8086:0x4688` 主屏共享设备 + NVIDIA GeForce RTX 3080 Ti Laptop GPU `0x10de:0x2460` 副卡，经 CI 产物部署，未在测试机编译）。码流由 `NVENC` 生成（闭合 GOP，1 I + 全 P，零 B 帧）。

### 6.1 2560×1440 公平 GPU 就绪耗时（`rc-cli decode-selftest --backend all --size 2560x1440 --frames 600 --resize 1280x720 --no-readback --encoder nvenc`）

`gpu_ready` = 从 `decode()` 开始到 `ID3D11Query(D3D11_QUERY_EVENT)` 确认纹理在 GPU 上可读的总耗时（消除 MF 软解异步 `UpdateSubresource` 的计时偏置）。首帧与 resize 后首帧均实测创建渲染器双 SRV（NV12 与 NVDEC 分平面 `SetPrivateDataInterface` `R8_UNORM + R8G8_UNORM`）。

| 编码 | 后端 | 执行设备 / 形态 | 输入/输出/丢弃 | `decode` p50 / p99 | **`gpu_ready` p50 / p99** | 顺序/尺寸/SRV 错 | resize 后产出 |
|---|---|---|---|---|---|---|---|
| HEVC | NVDEC | RTX 3080 Ti 硬件（诊断设备） | 900/900/0 | 3.32 / 4.49 ms | **3.57 / 4.80 ms** | 0 / 0 / 0 | 300/300 |
| HEVC | oneVPL | Intel UHD 770 硬件（生产共享设备） | 900/900/0 | 3.21 / 4.81 ms | **4.57 / 6.67 ms** | 0 / 0 / 0 | 300/300 |
| HEVC | MF | HEVCVideoExtension 软件 | 900/900/0 | 0.25 / 0.60 ms | 3.39 / 5.52 ms | 0 / 0 / 0 | 300/300 |
| H.264 | NVDEC | RTX 3080 Ti 硬件（诊断设备） | 900/900/0 | 4.10 / 5.51 ms | **4.35 / 5.90 ms** | 0 / 0 / 0 | 300/300 |
| H.264 | oneVPL | Intel UHD 770 硬件（生产共享设备） | 900/900/0 | 3.23 / 4.64 ms | **4.82 / 6.67 ms** | 0 / 0 / 0 | 300/300 |
| H.264 | MF | Microsoft H264 MFT 软件 | 900/900/0 | 0.26 / 0.74 ms | 3.07 / 4.54 ms | 0 / 0 / 0 | 300/300 |
| HEVC/H.264 | AMF | 非 AMD 机自动跳过 | — | — | — | 跳过（退出码 0） | — |

### 6.2 1920×1080 画质与渲染器双 SRV 回归（`--frames 150 --resize 1280x720`，完整回读 + PSNR）

- **HEVC（225 帧）**：NVDEC / oneVPL / MF 三后端 PSNR 逐位一致——PSNR-Y 最小/平均 **`50.31 / 59.20 dB`**，PSNR-UV 最小/平均 **`53.38 / 58.59 dB`**，首帧均立即产出，顺序/尺寸/SRV 错全 `0`，resize 恢复 `75/75`。
- **说明**：当前默认策略（`RC_DECODER` 未设 / `auto` / `native`）统一为三厂原厂硬解优先（NVIDIA NVDEC / Intel oneVPL / AMD AMF），创建失败或运行期硬件错误均单向自动兜底至 Media Foundation（含单应用窗口模式）；能力探测原厂命中时跳过 MF 探测并落盘 `win-caps-v6` 缓存；保留 `RC_DECODER=mf` 用于故障排查与 A/B 对照（缓存键策略隔离）。

