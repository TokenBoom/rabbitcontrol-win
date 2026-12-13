//! `decode-selftest` 的诊断设备准备与解码器构造逻辑。
//!
//! 从 `decode_selftest.rs` 拆出以保持每个生产文件职责清晰、行数受控。

use std::sync::Arc;

use rc_decode::Decoder;
use rc_types::Resolution;

use super::decode_selftest_logic::{
    amf_failure_is_fatal, max_resolution_for, nvdec_failure_is_fatal, vpl_failure_is_fatal,
    VENDOR_AMD, VENDOR_INTEL, VENDOR_NVIDIA,
};

/// 跨适配器诊断压测设备集合（仅当主共享设备不在对应原厂显卡上且对应运行时可用时按需创建）。
pub(super) struct DiagnosticDevices {
    nvdec: Option<Arc<rc_d3d11::SharedDevice>>,
    vpl: Option<Arc<rc_d3d11::SharedDevice>>,
    amf: Option<Arc<rc_d3d11::SharedDevice>>,
}

impl DiagnosticDevices {
    /// 按待测后端列表准备诊断设备；先校验对应原厂运行时 `is_available()` 再按需建设备，
    /// 避免在未安装该厂商运行时/显卡的机器上无谓探测；主共享设备已匹配时直接复用 `decode_dev`。
    pub(super) fn prepare(names: &[&str], decode_dev: &Arc<rc_d3d11::SharedDevice>) -> Self {
        let primary_vendor = decode_dev.adapter_info().vendor_id;
        let nvdec = if names.contains(&"nvdec")
            && primary_vendor != VENDOR_NVIDIA
            && rc_decode_nvdec::is_available()
        {
            // 主屏接核显、独显为副卡时：NVDEC 在共享设备（核显）上必然因“该适配器无 CUDA 设备”被拒绝，
            // 这是生产路由的正确行为，但无法测到 NVDEC 本身。诊断时改在 NVIDIA 适配器上单独建设备压测，
            // 并在输出里明示，避免与生产路由混淆。
            create_diag_device(VENDOR_NVIDIA, "NVIDIA", "NVDEC")
        } else {
            None
        };
        let vpl = if names.contains(&"vpl")
            && primary_vendor != VENDOR_INTEL
            && rc_decode_vpl::is_available()
        {
            // 同理：主共享设备不在 Intel 适配器上时，为 oneVPL 单独在 Intel 适配器上建诊断设备；
            // 若主共享设备本身就是 Intel（如 UHD 770），此处保持 None，直接复用 `decode_dev`。
            create_diag_device(VENDOR_INTEL, "Intel", "oneVPL")
        } else {
            None
        };
        let amf = if names.contains(&"amf")
            && primary_vendor != VENDOR_AMD
            && rc_decode_amf::is_available()
        {
            create_diag_device(VENDOR_AMD, "AMD", "AMF")
        } else {
            None
        };
        Self { nvdec, vpl, amf }
    }

    /// 取出指定后端应使用的 D3D11 设备。
    pub(super) fn device_for<'a>(
        &'a self,
        name: &str,
        decode_dev: &'a Arc<rc_d3d11::SharedDevice>,
    ) -> &'a Arc<rc_d3d11::SharedDevice> {
        match name {
            "nvdec" => self.nvdec.as_ref().unwrap_or(decode_dev),
            "vpl" => self.vpl.as_ref().unwrap_or(decode_dev),
            "amf" => self.amf.as_ref().unwrap_or(decode_dev),
            _ => decode_dev,
        }
    }
}

fn create_diag_device(
    vendor_id: u32,
    vendor_label: &str,
    backend_label: &str,
) -> Option<Arc<rc_d3d11::SharedDevice>> {
    match rc_d3d11::SharedDevice::create_for_vendor(vendor_id) {
        Ok(dev) => {
            let a = dev.adapter_info();
            println!(
                "注意：共享设备不在 {vendor_label} 适配器上；{backend_label} 改用诊断设备 {} (0x{:04x}:0x{:04x}) 压测（生产路由在此机器上不会选 {backend_label}）",
                a.description, a.vendor_id, a.device_id
            );
            Some(dev)
        }
        Err(err) => {
            println!("无法创建 {vendor_label} 诊断设备：{err}");
            None
        }
    }
}

/// 构造指定后端的解码器（直接构造，不经工厂偏好）。
pub(super) fn make_decoder(
    name: &str,
    codec: rc_encode::Codec,
    size: (u32, u32),
    dev: &Arc<rc_d3d11::SharedDevice>,
) -> Result<(Box<dyn Decoder>, String), String> {
    let frame_size = Resolution::new(size.0, size.1);
    let (max_w, max_h) = max_resolution_for(size);
    let max_resolution = Resolution::new(max_w, max_h);
    match name {
        "nvdec" => {
            if !rc_decode_nvdec::is_available() {
                return Err("NVDEC 不可用（nvcuda/nvcuvid 加载失败或无 NVIDIA 驱动）".into());
            }
            let dec = rc_decode_nvdec::NvdecDecoder::new_on(
                rc_decode_nvdec::NvdecConfig {
                    codec,
                    frame_size,
                    max_resolution,
                },
                Arc::clone(dev),
            )
            .map_err(|err| format!("NvdecDecoder::new_on 失败：{err}"))?;
            Ok((Box::new(dec), "NVDEC".to_string()))
        }
        "vpl" => {
            if !rc_decode_vpl::is_available() {
                return Err(
                    "oneVPL 不可用（libvpl / Intel 媒体运行时加载失败或缺少 2.x 符号）".into(),
                );
            }
            let dec = rc_decode_vpl::VplDecoder::new_on(
                rc_decode_vpl::VplDecoderConfig {
                    codec,
                    frame_size,
                    max_resolution,
                },
                Arc::clone(dev),
            )
            .map_err(|err| format!("VplDecoder::new_on 失败：{err}"))?;
            Ok((Box::new(dec), "oneVPL".to_string()))
        }
        "amf" => {
            if !rc_decode_amf::is_available() {
                return Err("AMD AMF 不可用（System32/amfrt64.dll 加载失败或版本过旧）".into());
            }
            let dec = rc_decode_amf::AmfDecoder::new_on(
                rc_decode_amf::AmfDecoderConfig {
                    codec,
                    frame_size,
                    max_resolution,
                },
                Arc::clone(dev),
            )
            .map_err(|err| format!("AmfDecoder::new_on 失败：{err}"))?;
            Ok((Box::new(dec), "AMF".to_string()))
        }
        _ => {
            let dec = rc_decode_mf::new_decoder(rc_decode_mf::MfDecoderConfig {
                codec,
                frame_size,
                ..rc_decode_mf::MfDecoderConfig::default()
            })
            .map_err(|err| format!("MF 解码器创建失败：{err}"))?;
            let detail = format!(
                "{}（{}）",
                dec.info().mft,
                if dec.info().hardware {
                    "硬件"
                } else {
                    "软件"
                }
            );
            Ok((Box::new(dec), detail))
        }
    }
}

/// 创建失败时判断是否为真故障（匹配对应原厂适配器且运行时可用却建不出来），否则视为跳过。
pub(super) fn creation_failure_is_fatal(name: &str, adapter_vendor_id: u32) -> bool {
    match name {
        "nvdec" => nvdec_failure_is_fatal(adapter_vendor_id, rc_decode_nvdec::is_available()),
        "vpl" => vpl_failure_is_fatal(adapter_vendor_id, rc_decode_vpl::is_available()),
        "amf" => amf_failure_is_fatal(adapter_vendor_id, rc_decode_amf::is_available()),
        _ => false,
    }
}
