//! `decode-selftest` 的纯逻辑部分：只依赖 std，不碰 Windows API，
//! 因此可以在任意平台上单独编译并跑单测（见 `decode_selftest_logic_tests.rs`）。
//!
//! 包含：合成运动画面、PSNR、序号匹配、百分位统计、尺寸参数解析、JSON 报告。

use std::fmt::Write as _;
use std::ops::Range;

/// 解析 `1920x1080`（也接受大写 `X`）。宽高必须为正偶数。
pub fn parse_size(text: &str) -> Result<(u32, u32), String> {
    let (w, h) = text
        .split_once(['x', 'X'])
        .ok_or_else(|| format!("尺寸应为 宽x高（如 1920x1080），收到 {text:?}"))?;
    let w: u32 = w.trim().parse().map_err(|_| format!("宽不是整数：{w:?}"))?;
    let h: u32 = h.trim().parse().map_err(|_| format!("高不是整数：{h:?}"))?;
    if w == 0 || h == 0 || !w.is_multiple_of(2) || !h.is_multiple_of(2) || w > 8192 || h > 8192 {
        return Err(format!("宽高必须是 2..=8192 的偶数，收到 {w}x{h}"));
    }
    Ok((w, h))
}

/// 合成帧亮度平面（`width*height` 字节，值域 16..=235）：
/// 随帧号滚动的斜向渐变 + 一个沿对角线移动、带竖条纹的色块。
/// 相邻帧差异明显，便于用 PSNR 判定输出对应哪个输入。
pub fn synth_y(width: u32, height: u32, index: u32) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let side = (w.min(h) / 6).max(16);
    let (rw, rh) = (w.saturating_sub(side).max(1), h.saturating_sub(side).max(1));
    let bx = (index as usize * 9) % rw;
    let by = (index as usize * 5) % rh;
    let mut y = vec![0u8; w * h];
    for row in 0..h {
        for col in 0..w {
            let grad = (col * 219 / w + row * 219 / h) / 2;
            let mut v = 16 + (grad + index as usize * 2) % 220;
            if col >= bx && col < bx + side && row >= by && row < by + side {
                v = if ((col - bx) / 8).is_multiple_of(2) {
                    235
                } else {
                    60
                };
            }
            y[row * w + col] = v as u8;
        }
    }
    y
}

/// 合成帧色度平面（NV12 交错 UV，`width*height/2` 字节，行距 = `width`）。
pub fn synth_uv(width: u32, height: u32, index: u32) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = (w / 2, h / 2);
    let mut uv = vec![0u8; w * ch];
    for row in 0..ch {
        for col in 0..cw {
            uv[row * w + col * 2] = (96 + (col * 64 / cw + index as usize) % 64) as u8;
            uv[row * w + col * 2 + 1] = (96 + (row * 64 / ch + index as usize * 2) % 64) as u8;
        }
    }
    uv
}

/// 完整 NV12 帧（Y 平面后紧接交错 UV 平面，行距 = `width`）。
pub fn synth_nv12(width: u32, height: u32, index: u32) -> Vec<u8> {
    let mut frame = synth_y(width, height, index);
    frame.extend_from_slice(&synth_uv(width, height, index));
    frame
}

/// PSNR 上限（两平面完全一致时返回）。
pub const PSNR_MAX: f64 = 99.0;

/// 两块 8bit 数据的 PSNR（dB）。长度不等或为空返回 0；完全一致返回 [`PSNR_MAX`]。
pub fn psnr(a: &[u8], b: &[u8]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let sse: u64 = a
        .iter()
        .zip(b)
        .map(|(&x, &y)| {
            let d = i64::from(x) - i64::from(y);
            (d * d) as u64
        })
        .sum();
    if sse == 0 {
        return PSNR_MAX;
    }
    let mse = sse as f64 / a.len() as f64;
    (10.0 * (255.0f64 * 255.0 / mse).log10()).min(PSNR_MAX)
}

/// 第 `expected` 个输出应与哪些已送入的输入比对：`expected ± radius`，且不超过已送入数 `fed`。
pub fn match_window(expected: usize, fed: usize, radius: usize) -> Range<usize> {
    let lo = expected.saturating_sub(radius);
    let hi = (expected + radius + 1).min(fed);
    if lo >= hi {
        0..0
    } else {
        lo..hi
    }
}

/// 平均值；样本数为 0 返回 0。
pub fn mean(sum: f64, n: u32) -> f64 {
    if n == 0 {
        0.0
    } else {
        sum / f64::from(n)
    }
}

/// PCI Vendor ID：NVIDIA。
pub const VENDOR_NVIDIA: u32 = 0x10DE;
/// PCI Vendor ID：Intel。
pub const VENDOR_INTEL: u32 = 0x8086;
/// PCI Vendor ID：AMD。
pub const VENDOR_AMD: u32 = 0x1002;

/// 纯逻辑侧的后端选择模式（与 CLI `BackendArg` 一一对应，不依赖 clap）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendSelection {
    /// 只测 NVIDIA NVDEC。
    Nvdec,
    /// 只测 Intel oneVPL。
    Vpl,
    /// 只测 AMD AMF。
    Amf,
    /// 只测 Media Foundation。
    Mf,
    /// 主共享设备对应的原厂解码器 + Media Foundation（NVIDIA→nvdec+mf / Intel→vpl+mf / AMD→amf+mf / 其余→nvdec+mf）。
    Both,
    /// 依次测试全部后端（`nvdec`、`vpl`、`amf`、`mf`）。
    All,
}

/// 按选择模式与主共享设备厂商 ID 解析待测解码后端列表（保持执行顺序）。
///
/// - `Both`：按主设备厂商选原厂 + `mf`（`0x10DE`→nvdec、`0x8086`→vpl、`0x1002`→amf，其它→nvdec）；
/// - `All`：返回 `["nvdec", "vpl", "amf", "mf"]`。
pub fn select_backend_names(
    selection: BackendSelection,
    primary_vendor_id: u32,
) -> &'static [&'static str] {
    match selection {
        BackendSelection::Nvdec => &["nvdec"],
        BackendSelection::Vpl => &["vpl"],
        BackendSelection::Amf => &["amf"],
        BackendSelection::Mf => &["mf"],
        BackendSelection::Both => match primary_vendor_id {
            VENDOR_NVIDIA => &["nvdec", "mf"],
            VENDOR_INTEL => &["vpl", "mf"],
            VENDOR_AMD => &["amf", "mf"],
            _ => &["nvdec", "mf"],
        },
        BackendSelection::All => &["nvdec", "vpl", "amf", "mf"],
    }
}

/// 是否为显式单后端模式：为真时，该后端不可用按失败而非跳过处理。
/// `Both` / `All` 允许缺失对应厂商的后端跳过（但至少须有一个后端实测通过）。
pub fn is_explicit_single_backend(selection: BackendSelection) -> bool {
    matches!(
        selection,
        BackendSelection::Nvdec
            | BackendSelection::Vpl
            | BackendSelection::Amf
            | BackendSelection::Mf
    )
}

/// 传给解码器的 `max_resolution`：各维取 `max(请求尺寸, 4096)`，
/// 因此不会小于 `parse_size` 允许的最大请求（8192）所需；实际能力上限由各原厂后端自身探测裁决。
pub fn max_resolution_for(size: (u32, u32)) -> (u32, u32) {
    (size.0.max(4096), size.1.max(4096))
}

/// NVDEC 创建失败是否应按真故障处理：适配器是 NVIDIA 且 NVDEC 库可用。
/// 只有“确实没有 NVIDIA / 驱动不可用”才算跳过。
pub fn nvdec_failure_is_fatal(adapter_vendor_id: u32, nvdec_available: bool) -> bool {
    adapter_vendor_id == VENDOR_NVIDIA && nvdec_available
}

/// oneVPL 创建失败是否应按真故障处理：适配器是 Intel 且 oneVPL 运行时可用。
/// 只有“确实没有 Intel / 运行时不可用”才算跳过。
pub fn vpl_failure_is_fatal(adapter_vendor_id: u32, vpl_available: bool) -> bool {
    adapter_vendor_id == VENDOR_INTEL && vpl_available
}

/// AMD AMF 创建失败是否应按真故障处理：适配器是 AMD 且 AMF 运行时可用。
/// 只有“确实没有 AMD / 运行时不可用”才算跳过。
pub fn amf_failure_is_fatal(adapter_vendor_id: u32, amf_available: bool) -> bool {
    adapter_vendor_id == VENDOR_AMD && amf_available
}

/// 在候选 `(输入序号, PSNR)` 里挑最接近的输入序号。
/// 期望序号的 PSNR 只要不比最高者低 0.01 dB 就视为最佳（平局偏向期望）。
pub fn pick_best(expected: usize, candidates: &[(usize, f64)]) -> Option<usize> {
    let best = candidates
        .iter()
        .copied()
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))?;
    let expected_psnr = candidates.iter().find(|c| c.0 == expected).map(|c| c.1);
    match expected_psnr {
        Some(p) if p >= best.1 - 0.01 => Some(expected),
        _ => Some(best.0),
    }
}

/// 一组耗时样本（µs）的分位统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Percentiles {
    /// 中位数。
    pub p50: u64,
    /// 95 分位。
    pub p95: u64,
    /// 99 分位。
    pub p99: u64,
    /// 最大值。
    pub max: u64,
}

/// 最近秩法分位数；空样本全 0。会就地排序。
pub fn percentiles(samples: &mut [u64]) -> Percentiles {
    if samples.is_empty() {
        return Percentiles::default();
    }
    samples.sort_unstable();
    let n = samples.len();
    let at = |p: usize| samples[(n * p).div_ceil(100).max(1) - 1];
    Percentiles {
        p50: at(50),
        p95: at(95),
        p99: at(99),
        max: samples[n - 1],
    }
}

/// 单个解码后端的自检结果。
#[derive(Debug, Clone, Default)]
pub struct BackendReport {
    /// 后端名（`nvdec` / `vpl` / `amf` / `mf`）。
    pub name: String,
    /// 解码器自述（MF 的 MFT 名等）。
    pub detail: String,
    /// 未能创建时的原因（此时其余统计无意义）。
    pub skipped: Option<String>,
    /// 送入的码流包数。
    pub inputs: u32,
    /// 产出的画面数。
    pub outputs: u32,
    /// 返回 `Nothing` 的次数。
    pub nothing: u32,
    /// 返回 `NeedKeyframe` 的次数。
    pub need_keyframe: u32,
    /// 第 1 个输入是否立即产出输出（零显示延迟）。
    pub first_immediate: bool,
    /// 每帧 `decode()` 调用耗时（µs）。
    pub decode_us: Percentiles,
    /// `--no-readback` 模式下每帧 GPU 就绪总耗时（`decode()` + `Flush` + Event Query，µs）；
    /// 默认读回模式为 `None`。
    pub gpu_ready_us: Option<Percentiles>,
    /// Y 平面 PSNR 最小值（dB）。无有效样本时保持 `+inf`，JSON 序列化为 `null`，表格显示 `—`。
    pub psnr_min: f64,
    /// Y 平面 PSNR 平均值（dB）。
    pub psnr_avg: f64,
    /// UV 平面 PSNR 最小值（dB）。无有效样本时同 `psnr_min`（`+inf` → JSON `null`）。
    pub uv_psnr_min: f64,
    /// UV 平面 PSNR 平均值（dB）。
    pub uv_psnr_avg: f64,
    /// 排空阶段额外取得的画面数。
    pub drained: u32,
    /// 输出序号与输入序号不一致的帧数。
    pub order_errors: u32,
    /// 输出尺寸与期望不符的帧数。
    pub size_errors: u32,
    /// 渲染器双 SRV 端到端校验失败次数（首帧及 resize 后首帧）。
    pub srv_errors: u32,
    /// `--resize` 后（第二档分辨率）产出的画面数。
    pub outputs_after_resize: u32,
    /// 失败原因（空 = 通过）。
    pub failures: Vec<String>,
}

impl BackendReport {
    /// 是否通过（被跳过不算通过也不算失败，由调用方单独处理）。
    pub fn passed(&self) -> bool {
        self.skipped.is_none() && self.failures.is_empty() && self.srv_errors == 0
    }

    /// 丢弃数 = 输入 − 输出。
    pub fn dropped(&self) -> u32 {
        self.inputs.saturating_sub(self.outputs)
    }
}

/// 单个后端自检结果的判定门槛（纯逻辑，跨平台单测直接覆盖）。
#[derive(Debug, Clone, Copy)]
pub struct EvalRules {
    /// Y 平面 PSNR 门槛（dB）。
    pub min_psnr: f64,
    /// UV 平面 PSNR 门槛（dB）。
    pub min_psnr_uv: f64,
    /// 是否启用了 `--resize`。
    pub expect_resize: bool,
    /// 是否严格要求首帧立即产出。
    pub strict_latency: bool,
    /// 是否为 `--no-readback` 纯测速模式（跳过 PSNR 门槛，但仍强制校验丢帧/错误/尺寸/SRV/resize）。
    pub no_readback: bool,
}

/// 按门槛规则把不合格项写入 `report.failures`。
pub fn evaluate_report(report: &mut BackendReport, rules: &EvalRules) {
    if report.outputs == 0 {
        report.failures.push("没有任何画面输出".to_string());
    }
    if !rules.no_readback && report.outputs > 0 {
        // 无有效样本时 psnr_min 保持 +inf（JSON 里输出 null），按失败处理。
        if !report.psnr_min.is_finite() {
            report.failures.push("没有有效的 PSNR-Y 样本".to_string());
        } else if report.psnr_min < rules.min_psnr {
            report.failures.push(format!(
                "PSNR-Y 最小 {:.2} dB 低于门槛 {:.1} dB",
                report.psnr_min, rules.min_psnr
            ));
        }
        if !report.uv_psnr_min.is_finite() {
            report.failures.push("没有有效的 PSNR-UV 样本".to_string());
        } else if report.uv_psnr_min < rules.min_psnr_uv {
            report.failures.push(format!(
                "PSNR-UV 最小 {:.2} dB 低于门槛 {:.1} dB",
                report.uv_psnr_min, rules.min_psnr_uv
            ));
        }
    }
    if report.order_errors > 0 {
        report
            .failures
            .push(format!("{} 帧输出顺序与输入不一致", report.order_errors));
    }
    if report.size_errors > 0 {
        report
            .failures
            .push(format!("{} 帧输出尺寸不符", report.size_errors));
    }
    if report.srv_errors > 0 && !report.failures.iter().any(|f| f.contains("SRV")) {
        report
            .failures
            .push(format!("{} 次渲染器 SRV 校验失败", report.srv_errors));
    }
    if report.dropped() > 0 {
        report.failures.push(format!(
            "丢弃 {} 帧（输入 {}，输出 {}，Nothing {}，NeedKeyframe {}）",
            report.dropped(),
            report.inputs,
            report.outputs,
            report.nothing,
            report.need_keyframe
        ));
    }
    if rules.expect_resize && report.outputs_after_resize == 0 {
        report.failures.push("resize 后没有恢复出画面".to_string());
    }
    if rules.strict_latency && !report.first_immediate {
        report
            .failures
            .push("第 1 个输入没有立即产出输出（非零显示延迟）".to_string());
    }
}

/// 整次自检的汇总（用于 JSON 输出）。
#[derive(Debug, Clone, Default)]
pub struct FullReport {
    /// 码流类型名。
    pub codec: String,
    /// 起始尺寸。
    pub size: (u32, u32),
    /// 每档帧数（起始档）。
    pub frames: u32,
    /// `--resize` 目标尺寸。
    pub resize: Option<(u32, u32)>,
    /// PSNR 门槛。
    pub min_psnr: f64,
    /// UV 平面 PSNR 门槛。
    pub min_psnr_uv: f64,
    /// 编码后端标签。
    pub encoder: String,
    /// 是否以 `--no-readback` 纯测速模式运行。
    pub no_readback: bool,
    /// 各后端结果。
    pub backends: Vec<BackendReport>,
}

fn json_str(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 表格里的 dB 数值；非有限值（无样本）显示 `—`。
pub fn fmt_db(v: f64) -> String {
    if v.is_finite() {
        format!("{v:.2}")
    } else {
        "—".to_string()
    }
}

fn json_f64(v: f64) -> String {
    if v.is_finite() {
        format!("{v:.3}")
    } else {
        "null".to_string()
    }
}

impl BackendReport {
    fn to_json(&self) -> String {
        let skipped = self.skipped.as_deref().map_or("null".to_string(), json_str);
        let gpu_ready = self.gpu_ready_us.map_or(String::new(), |g| {
            format!(
                ",\"gpu_ready_us\":{{\"p50\":{},\"p95\":{},\"p99\":{},\"max\":{}}}",
                g.p50, g.p95, g.p99, g.max
            )
        });
        let srv_errors = if self.srv_errors > 0 {
            format!(",\"srv_errors\":{}", self.srv_errors)
        } else {
            String::new()
        };
        let failures = self
            .failures
            .iter()
            .map(|f| json_str(f))
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "{{\"name\":{},\"detail\":{},\"skipped\":{},\"passed\":{},\"inputs\":{},\"outputs\":{},\
             \"dropped\":{},\"nothing\":{},\"need_keyframe\":{},\"first_immediate\":{},\
             \"decode_us\":{{\"p50\":{},\"p95\":{},\"p99\":{},\"max\":{}}}{},\
             \"psnr_y_min\":{},\"psnr_y_avg\":{},\"psnr_uv_min\":{},\"psnr_uv_avg\":{},\"drained\":{},\"order_errors\":{},\
             \"size_errors\":{}{},\"outputs_after_resize\":{},\"failures\":[{}]}}",
            json_str(&self.name),
            json_str(&self.detail),
            skipped,
            self.passed(),
            self.inputs,
            self.outputs,
            self.dropped(),
            self.nothing,
            self.need_keyframe,
            self.first_immediate,
            self.decode_us.p50,
            self.decode_us.p95,
            self.decode_us.p99,
            self.decode_us.max,
            gpu_ready,
            json_f64(self.psnr_min),
            json_f64(self.psnr_avg),
            json_f64(self.uv_psnr_min),
            json_f64(self.uv_psnr_avg),
            self.drained,
            self.order_errors,
            self.size_errors,
            srv_errors,
            self.outputs_after_resize,
            failures,
        )
    }
}

impl FullReport {
    /// 序列化为 JSON 文本。
    pub fn to_json(&self) -> String {
        let resize = self
            .resize
            .map_or("null".to_string(), |(w, h)| format!("[{w},{h}]"));
        let no_readback = if self.no_readback {
            ",\"no_readback\":true"
        } else {
            ""
        };
        let backends = self
            .backends
            .iter()
            .map(BackendReport::to_json)
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "{{\"codec\":{},\"size\":[{},{}],\"frames\":{},\"resize\":{},\"min_psnr\":{},\"min_psnr_uv\":{},\
             \"encoder\":{}{},\"backends\":[{}]}}",
            json_str(&self.codec),
            self.size.0,
            self.size.1,
            self.frames,
            resize,
            json_f64(self.min_psnr),
            json_f64(self.min_psnr_uv),
            json_str(&self.encoder),
            no_readback,
            backends,
        )
    }

    /// 人类可读的对照表（每个后端一列）。
    pub fn to_table(&self) -> String {
        let mut out = String::new();
        let _ = write!(out, "{:<26}", "指标");
        for b in &self.backends {
            let _ = write!(out, "{:>22}", b.name);
        }
        out.push('\n');
        let row = |out: &mut String, label: &str, f: &dyn Fn(&BackendReport) -> String| {
            let _ = write!(out, "{label:<26}");
            for b in &self.backends {
                let cell = if b.skipped.is_some() {
                    if label == "结果" { "跳过" } else { "—" }.to_string()
                } else {
                    f(b)
                };
                let _ = write!(out, "{cell:>22}");
            }
            out.push('\n');
        };
        row(&mut out, "输入 / 输出 / 丢弃", &|b| {
            format!("{}/{}/{}", b.inputs, b.outputs, b.dropped())
        });
        row(&mut out, "首帧立即产出", &|b| {
            if b.first_immediate { "是" } else { "否" }.to_string()
        });
        row(&mut out, "decode µs p50", &|b| b.decode_us.p50.to_string());
        row(&mut out, "decode µs p95", &|b| b.decode_us.p95.to_string());
        row(&mut out, "decode µs p99", &|b| b.decode_us.p99.to_string());
        row(&mut out, "decode µs max", &|b| b.decode_us.max.to_string());
        let show_gpu_ready =
            self.no_readback || self.backends.iter().any(|b| b.gpu_ready_us.is_some());
        if show_gpu_ready {
            row(&mut out, "gpu_ready µs p50", &|b| {
                b.gpu_ready_us
                    .map_or_else(|| "—".to_string(), |g| g.p50.to_string())
            });
            row(&mut out, "gpu_ready µs p95", &|b| {
                b.gpu_ready_us
                    .map_or_else(|| "—".to_string(), |g| g.p95.to_string())
            });
            row(&mut out, "gpu_ready µs p99", &|b| {
                b.gpu_ready_us
                    .map_or_else(|| "—".to_string(), |g| g.p99.to_string())
            });
            row(&mut out, "gpu_ready µs max", &|b| {
                b.gpu_ready_us
                    .map_or_else(|| "—".to_string(), |g| g.max.to_string())
            });
        }
        row(&mut out, "PSNR-Y 最小 dB", &|b| fmt_db(b.psnr_min));
        row(&mut out, "PSNR-Y 平均 dB", &|b| fmt_db(b.psnr_avg));
        row(&mut out, "PSNR-UV 最小 dB", &|b| fmt_db(b.uv_psnr_min));
        row(&mut out, "PSNR-UV 平均 dB", &|b| fmt_db(b.uv_psnr_avg));
        row(&mut out, "排空取得画面", &|b| b.drained.to_string());
        row(&mut out, "顺序错 / 尺寸错", &|b| {
            format!("{}/{}", b.order_errors, b.size_errors)
        });
        row(&mut out, "resize 后产出", &|b| {
            b.outputs_after_resize.to_string()
        });
        row(&mut out, "结果", &|b| {
            if b.passed() { "通过" } else { "失败" }.to_string()
        });
        for b in &self.backends {
            if let Some(reason) = &b.skipped {
                let _ = writeln!(out, "[{}] 跳过：{reason}", b.name);
            }
            for f in &b.failures {
                let _ = writeln!(out, "[{}] 失败：{f}", b.name);
            }
        }
        out
    }
}

#[cfg(test)]
#[path = "decode_selftest_logic_tests.rs"]
mod tests;
