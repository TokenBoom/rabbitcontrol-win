# Windows 被控端静止文字周期性变糊

2026-12-15，基于 `rabbitcontrol-win v0.2.24`（`31c475a`），依赖 Core `v0.2.81`。本轮只增加诊断与复现测试，未调整应用默认值。

**双卡硬件回环确认，反复插入恢复关键帧（IDR）足以使静止文字周期性变糊再变清。** 在同样的输入、时间戳和码率下，去掉重复 IDR 后，文字像素的帧间变化明显减小。不同卡的幅度与更新节拍有关。尚缺同一会话的主控端逐次请求原因和呈现记录，无法把现场每次闪动都归到同一个触发源。

## 现场线索

Windows 被控端，2560×1440，165 fps，30 Mbps。下表汇总 `debug-host.log` 的一秒增量，以北京时间的行末采样时刻选段。快照列取 `agent.log` 同时段的静止快照日志条数，不能据此判断主控端实际显示了几次补丁。

| 采样时间 | 编码器 | 样本数 | 编码成功 / 错误 | 发送 IDR | 收到 / 转发请求 | QUIC 丢包增量 | 快照 |
|---|---|---:|---:|---:|---:|---:|---:|
| 10:33:17–10:33:28 | Intel H.264 | 12 | 167 / 0 | 10 | 16 / 16 | 0 | 0 |
| 10:33:37–10:34:02 | Intel HEVC | 26 | 154 / 0 | 11 | 10 / 10 | 0 | 34 |
| 10:55:03–10:55:29 | NVIDIA H.264 | 27 | 319 / 19 | 11 | 18 / 17 | 8 | 0 |
| 10:55:48–10:55:53 | NVIDIA HEVC | 6 | 38 / 0 | 5 | 16 / 16 | 0 | 7 |

四段 `pacer_df` 增量均为 0。请求可合并或延迟，首帧也可以是 IDR，计数不能按一一对应解释。`enc_err` 是管线计数，不能单凭它判断显卡驱动故障。NVIDIA H.264 片段还伴有编码错误和丢包，需要保留真实丢帧恢复能力。

## 双卡硬件回环

[desktop_flicker.rs](../crates/rc-platform-win/tests/desktop_flicker.rs) 使用生产 `GuardedEncoder` 包装 Intel UHD Graphics 的 oneVPL 或 GeForce RTX 3080 Ti Laptop GPU 的 NVENC，输出交给同一默认设备上的 Media Foundation 解码器。内存中绘制 2560×1440 的 17 px 微软雅黑 UI 中文文档，只有文字测量区外的 3×20 像素光标交替明暗。无桌面采集、跨卡采集搬运、网络、渲染或无损叠加层。

- 每组 32 帧，帧 0 是初始 IDR，帧 1–11 是 P 帧。从帧 12 起，仅实验组按指定间隔请求 IDR。用合成采集时间戳驱动，配置 fps 与实际输入节拍分开。未模拟网络墙钟或在完全静止时补帧。
- 仅读取 NV12 的亮度平面，区域从 (180, 150) 起，大小 800×900。最低 dB 为帧 12–31 对原始文字的最低 PSNR，越高越接近原图。后续峰值为帧 13–31 相对各自前一帧的亮度差均方根最大值，越低越稳定，排除了帧 11→12 的第一次变化。两者需一起看，持续模糊也可能很稳定。
- 两轮各 40 组，汇总指标在输出精度内一致。断言覆盖预期帧型、编码非空和逐帧解码成功。表中数值供回归对照，未设主观可见性阈值。

### 每 166,666 µs 更新，约每秒恢复一次

帧 12、18、24、30 请求 IDR。以 165 fps 配置下的帧 17→18→23 为例，NVIDIA HEVC 为 30.84→22.44→29.76 dB，Intel H.264 为 46.93→33.50→41.91 dB。Intel HEVC 的首个恢复帧反而更清晰，第二次从 49.10 降至 43.52 dB，随后回到 47.19 dB。只看首帧或全程最低值会遗漏这种波动。

| 编码器 | 配置 fps | 对照最低 dB | 恢复最低 dB | 对照后续峰值 | 恢复后续峰值 | 恢复组最大帧 B |
|---|---:|---:|---:|---:|---:|---:|
| NVIDIA H.264 | 165 | 37.04 | 22.57 | 1.626 | 16.872 | 22123 |
| NVIDIA H.264 | 30 | 60.44 | 39.33 | 0.199 | 2.677 | 87625 |
| NVIDIA HEVC | 165 | 39.76 | 22.44 | 1.165 | 16.742 | 24649 |
| NVIDIA HEVC | 30 | 52.74 | 37.19 | 0.037 | 3.265 | 101382 |
| Intel H.264 | 165 | 45.37 | 33.50 | 0.652 | 5.435 | 90989 |
| Intel H.264 | 30 | 55.46 | 34.92 | 0.025 | 4.095 | 124998 |
| Intel HEVC | 165 | 42.21 | 43.52 | 0.566 | 1.773 | 155060 |
| Intel HEVC | 30 | 47.79 | 48.57 | 0.184 | 0.846 | 173387 |

### 每 500 ms 更新，每秒恢复一次

帧 12、14、…、30 请求 IDR。

| 编码器 | 配置 fps | 对照最低 dB | 恢复最低 dB | 对照后续峰值 | 恢复后续峰值 | 恢复组最大帧 B |
|---|---:|---:|---:|---:|---:|---:|
| NVIDIA H.264 | 165 | 37.04 | 22.57 | 1.626 | 14.015 | 22123 |
| NVIDIA H.264 | 30 | 60.44 | 39.33 | 0.199 | 2.135 | 87625 |
| NVIDIA HEVC | 165 | 39.76 | 22.44 | 1.165 | 12.023 | 24649 |
| NVIDIA HEVC | 30 | 52.74 | 37.19 | 0.037 | 2.712 | 101382 |
| Intel H.264 | 165 | 45.37 | 39.65 | 0.652 | 2.687 | 116877 |
| Intel H.264 | 30 | 55.46 | 34.92 | 0.025 | 4.002 | 128677 |
| Intel HEVC | 165 | 42.21 | 36.17 | 0.566 | 0.905 | 94866 |
| Intel HEVC | 30 | 47.79 | 33.81 | 0.184 | 3.883 | 84183 |

### 每 500 ms 更新，每次都恢复的压力对照

帧 12–31 全部请求 IDR。Intel HEVC 在 165 fps 配置下反复交替于约 36.18 与 33.83 dB。该组用于隔离连续关键帧的码控效应，未断言现场持续以此频率请求。

| 编码器 | 配置 fps | 对照最低 dB | 恢复最低 dB | 对照后续峰值 | 恢复后续峰值 | 恢复组最大帧 B |
|---|---:|---:|---:|---:|---:|---:|
| NVIDIA H.264 | 165 | 37.04 | 22.57 | 1.626 | 13.380 | 22123 |
| NVIDIA H.264 | 30 | 60.44 | 39.33 | 0.199 | 0.953 | 87625 |
| NVIDIA HEVC | 165 | 39.76 | 22.11 | 1.165 | 12.832 | 24649 |
| NVIDIA HEVC | 30 | 52.74 | 37.19 | 0.037 | 0.000 | 101382 |
| Intel H.264 | 165 | 45.37 | 39.65 | 0.652 | 2.861 | 116877 |
| Intel H.264 | 30 | 55.46 | 34.92 | 0.025 | 5.224 | 126418 |
| Intel HEVC | 165 | 42.21 | 33.83 | 0.566 | 5.390 | 94895 |
| Intel HEVC | 30 | 47.79 | 32.72 | 0.184 | 5.723 | 163026 |

## 如何解释与处理

1. [NVENC 缓冲预算](../crates/rc-encode-nvenc/src/abi.rs) 按标称帧率的一帧码量乘 1.25 计算。30 Mbps、165 fps 时只有 227,272 bit。IDR 需要重建整幅文字，随后的 P 帧可以逐步修正。办公场景可临时把**会话帧率**调到 30 fps，保持 30 Mbps。代价是运动流畅度下降，单帧峰值增加。
2. [oneVPL 稀疏补偿](../crates/rc-encode-vpl/src/desktop_brc.rs) 以 250 ms 空闲间隔为门槛，HEVC Reset 另有 950 ms 冷却。约 6 fps 的输入达不到空闲门槛，500 ms 连续恢复时也不能每次都 Reset。Intel 在 500 ms 分组下降低标称帧率可能使波动加大。
3. Core 的 `rc-session/src/watchdog.rs` 在超过 500 ms 未收到完整帧后可触发恢复。`rc-session/src/host_session/control.rs` 对满足条件且距上次发送至少 450 ms 的静屏请求进行抑制。若请求与新画面交错到达，抑制可能失效。现有汇总日志不能区分看门狗、解码器请求和重连。
4. Core 的 `rc-client-core/src/session_bridge/session_loop/tick.rs` 在显示动态帧时清空静止叠加层，`host_bridge/session_loop/io_pump.rs` 在转发恢复请求后暂停补丁 500 ms。该切换可能放大观感。回环未启用补丁仍能复现，关闭无损锐化只适合用作对照。
5. 下一步应对齐两端同一时段的请求原因、重试次数、尾帧序号、最近完整帧及发送时间、实际 IDR 和补丁清除时刻，再决定是否收窄多余请求。临时实验中，只扩大 NVENC 缓冲仍有连续恢复劣化，逐帧切换编码帧率会改变码流参数集。本轮未采用这两种改法，也未屏蔽恢复。

## 复测

在 macOS 的 MinGW 交叉构建环境、仓库根目录执行以下命令。

```sh
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
export CC_x86_64_pc_windows_gnu=x86_64-w64-mingw32-gcc
export AR_x86_64_pc_windows_gnu=x86_64-w64-mingw32-ar
CARGO_PROFILE_TEST_OPT_LEVEL=2 CARGO_PROFILE_TEST_DEBUG=0 \
  cargo test --locked --target x86_64-pc-windows-gnu \
  -p rc-encode-vpl -p rc-platform-win --test desktop_idr --test desktop_flicker --no-run
```

在有对应编码显卡和两种 MF 解码器的 Windows 主机上运行生成的测试程序，参数均为 `--ignored --test-threads=1 --nocapture`。单卡可在 `desktop_flicker` 后追加 `onevpl_text_flicker`、`nvenc_text_flicker` 或 `nvenc_sparse_recovery_preserves_parameter_sets_and_bounds_motion_and_weak_net` 过滤。输出中的 `psnr_from_11_db` 从最后一张预热 P 帧起，便于逐帧核对。原有 `desktop_idr` 是 Intel 120 fps、14 Mbps 等场景的独立回归门槛。

## 修复落地与真机复测（2026-12-15）

按「先消除多余恢复请求与重试风暴，再优化双卡稀疏恢复码控」分阶段落地（全量改动均零新增锁、零修改线协议、零改写 `frameRateNum`/VUI/SPS/VPS/PPS，保留全部弱网与真实丢帧恢复能力）：

1. **Core 会话与观测（`rabbitcontrol-core`）**：
   - 补齐 `HostSession` 与 `ClientSession` 按原因分桶的 IDR 计数（`DecoderNeedKeyframe` / `WatchdogStall` / `ReconnectRecovery`、静屏抑制、实际武装与重试次数），并在 1 Hz 调试日志 `[1S HOST]` / `[1S CLIENT]` 中输出。
   - `DeliveryTracker` 新增单调 `wire_seq` 连续性核验（`verify_contiguous_tail_from`），兼容多窗口共享 `frame_seq` 跳号与无 `HAS_WIRE_SEQ` 旧端；`IdrController` 在收到严格连续健康 P 帧时冻结 `InFlight` `WatchdogStall` 的 100 ms 重试风暴（1 s 过期回 `Idle`，高优先级 `DecoderNeedKeyframe`/`ReconnectRecovery` 立即解除冻结并升级），同时仍正常消化在途 `IdrAck`。
   - `ClientSession` 新增已确认静屏尾帧 2 s 复探退避（首帧仍保持 500 ms SLA；任意新帧、部分分片、用户输入、显式 `request_idr`/`request_idr_now` 或重连立即清空）；`HostSession` 区分 `idr_requests_forwarded()` 与 `idr_requests_armed()`，避免重复到达的 `WatchdogStall` 反复延长 `still_refine` 暂停窗口。
2. **Windows Intel oneVPL（`crates/rc-encode-vpl`）**：
   - 在 `desktop_brc.rs` 中补充纯时间间隔的多帧持续稀疏更新累积（单帧 `66 ms..250 ms` 且 `>= 2×` 标称帧周期，动态帧 `< 50 ms` 立即清零），并严格限定 `allow_hevc_reset = false`（仅喂给 H.264 `AvcCredit` `SkipFrame=BRC_ONLY`，绝不对 6 fps HEVC 误触发 `MFXVideoENCODE_Reset`）。
3. **Windows NVIDIA NVENC（`crates/rc-encode-nvenc`）**：
   - 新增 `desktop_brc.rs`，采用「动态严守单帧 VBV + 稀疏恢复单帧 RC Reset + 完成后立即无重置还原」双态策略：仅对 H.264/HEVC、高码率未降档（`>= 8 Mbps` 且 `>= 75%` 初始码率）、稀疏空闲（单帧或持续 `<= 15 fps` 累积 `>= 250 ms`）、在途队列自然空闲（`in_flight == 0`）、剩余预算 `>= 20 ms` 且满足 `>= 450 ms` 冷却时触发 `nvEncReconfigureEncoder(resetEncoder=true, forceIDR=true)`，VBV 封顶 H.264 160 KB / HEVC 224 KB，临时码率严格锚定并裁剪在 ITU-T H.264 High Profile / H.265 Main Tier 同 Level 码率上限内（杜绝 SPS `level_idc` 抬升或 HEVC `general_tier_flag` 翻高）。
   - 稀疏 IDR 提交后立即挂起 `pending_restore_single_vbv` 并通过 `wants_idle_drain_for_pending_update()` 保证 `recv_encoded()` / `flush()` 立即无重置还原真实码率与单帧 VBV；另配慢 Reset 双阈值熔断（单次 `> 40 ms` 或连续 2 次 `> 15 ms` 自动回退普通 IDR）。

### 修复前后真机实测对照（2560×1440，165 fps，30 Mbps）

| 编码器与节拍 | 修复前最低 dB | 修复后最低 dB | 修复前后续 RMS 峰值 | 修复后后续 RMS 峰值 | 修复后最大帧 B | 参数集 / 门控 |
|---|---:|---:|---:|---:|---:|---|
| NVIDIA H.264（166 ms，4 IDR） | 22.57 | **37.29**（+14.72） | 16.872 | **1.658** | 76,649 | SPS/PPS 逐字节一致 |
| NVIDIA H.264（500 ms，10 IDR） | 22.57 | **37.29**（+14.72） | 14.015 | **0.690** | 76,649 | SPS/PPS 逐字节一致 |
| NVIDIA HEVC（166 ms，4 IDR） | 22.44 | **38.29**（+15.85） | 16.742 | **1.682** | 101,376 | VPS/SPS/PPS 逐字节一致 |
| NVIDIA HEVC（500 ms，10 IDR） | 22.44 | **38.29**（+15.85） | 12.023 | **0.097** | 101,376 | VPS/SPS/PPS 逐字节一致 |
| NVIDIA HEVC（30 fps，166 ms，4 IDR） | 37.19 | **43.20**（+6.01） | 3.265 | **1.577** | 130,083 | 保持原 30 fps 码率 |
| Intel H.264（166 ms，4 IDR） | 33.50 | **35.38**（前 3 次 38.91–39.65） | 5.435 | **4.447** | 90,989 | 零新增峰值 |
| Intel HEVC（166 ms，4 IDR） | 43.52 | **43.52**（保持基线） | 1.773 | **1.773** | 155,060 | 禁 6 fps Reset 零回退 |

- **NVENC 240 帧 165 fps 动态滚屏与 2/4 Mbps 弱网门控（`nvenc_sparse_recovery_preserves_parameter_sets_and_bounds_motion_and_weak_net`）**：全部通过。H.264 滚屏 `2.08 Mbps`（稳态峰值 `9,299 B <= 64 KB`）、弱网 2/4 Mbps 峰值 `30,368 B`；HEVC 滚屏 `1.76 Mbps`（稳态峰值 `6,901 B <= 64 KB`）、弱网 2/4 Mbps 峰值 `32,705 B`。
- **Intel `desktop_idr` 独立回归**：3/3 全部通过（H.264 最低 `42.33 dB`、HEVC 最低 `39.47 dB`，2/4 Mbps 弱网峰值 `<= 53,053 B`）。
