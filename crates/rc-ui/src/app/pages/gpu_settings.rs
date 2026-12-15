//! 设置页「常规」里的「编码显卡 / 解码显卡」选择与能力状态展示。
//!
//! - 列表仅列出纯 DXGI 枚举到的物理硬件显卡（不显示「自动」项、不加载 UMD、不唤醒休眠独显）；
//! - 未显式配置或上次选择的显卡已离线时，下拉框直接选中并展示当前实际绑定的主显示物理显卡；
//! - 切换后立即落盘 `ui-prefs.json`、热更新本进程与后台 `rc-host-agent` 的目标卡（下次新会话生效），
//!   并优先 0ms 命中多显卡历史缓存，未命中时单飞异步触发 `rc-cli probe-caps` 重探并同步刷新副标题。

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use rc_appcore::local_prefs::GpuSelector;
use rc_d3d11::probe::{list_hardware_adapters, match_adapter_index, AdapterSelector};
use rc_d3d11::HardwareAdapterDesc;
use rc_encode::Codec;
use rc_pipeline::CodecCapability;
use windows::core::{IInspectable, Interface, Result, HSTRING};
use windows::UI::Xaml::Controls::Primitives::Selector;
use windows::UI::Xaml::Controls::{
    ComboBox, ComboBoxItem, ContentControl, Control, ItemsControl, ToolTipService,
};

use super::super::App;

/// 将持久化 [`GpuSelector`] 转为 [`rc_d3d11::AdapterSelector`]。
pub(crate) fn adapter_selector_from_gpu_pref(sel: Option<&GpuSelector>) -> Option<AdapterSelector> {
    sel.map(|s| AdapterSelector {
        vendor_id: s.vendor_id,
        device_id: s.device_id,
        sub_sys_id: s.sub_sys_id,
        revision: s.revision,
        description: s.description.clone(),
        ordinal: s.ordinal,
    })
}

/// 从枚举到的硬件适配器构造可跨重启持久化的 [`GpuSelector`]。
pub(crate) fn gpu_selector_from_adapter(adapter: &HardwareAdapterDesc) -> GpuSelector {
    GpuSelector {
        vendor_id: adapter.vendor_id,
        device_id: adapter.device_id,
        sub_sys_id: adapter.sub_sys_id,
        revision: adapter.revision,
        description: adapter.description.clone(),
        ordinal: adapter.ordinal,
    }
}

/// 为物理显卡列表生成人类可读下拉文案（不含「自动」；同型号多卡追加 `#1` / `#2`）。
pub(crate) fn build_adapter_labels(adapters: &[HardwareAdapterDesc]) -> Vec<String> {
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    for a in adapters {
        let key = a.description.trim().to_string();
        *name_counts.entry(key).or_insert(0) += 1;
    }
    adapters
        .iter()
        .map(|a| {
            let key = a.description.trim().to_string();
            let dup = name_counts.get(&key).copied().unwrap_or(0) > 1;
            a.display_label(dup)
        })
        .collect()
}

/// 格式化专用显存大小（如 `8 GB` / `512 MB`）。
pub(crate) fn format_vram(bytes: u64) -> Option<String> {
    if bytes == 0 {
        return None;
    }
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        let gb_tenths = (bytes.saturating_mul(10) + GIB / 2) / GIB;
        if gb_tenths.is_multiple_of(10) {
            Some(format!("{} GB 显存", gb_tenths / 10))
        } else {
            Some(format!("{}.{} GB 显存", gb_tenths / 10, gb_tenths % 10))
        }
    } else {
        Some(format!("{} MB 显存", (bytes + MIB / 2) / MIB))
    }
}

/// 生成下拉框悬停提示（完整型号、显存与主显示器标注）。
pub(crate) fn build_gpu_tooltip(adapter: &HardwareAdapterDesc) -> String {
    let mut parts = vec![adapter.description.trim().to_string()];
    if let Some(vram) = format_vram(adapter.dedicated_video_memory_bytes) {
        parts.push(vram);
    }
    if adapter.is_primary {
        parts.push("主显示器所在显卡".to_string());
    }
    parts.join(" · ")
}

/// 提取已探测硬件编解码格式摘要（按 AV1 / HEVC / H.264 顺序）。
pub(crate) fn summarize_hw_codecs(caps: &[CodecCapability]) -> Option<String> {
    let mut names = Vec::with_capacity(3);
    for (codec, label) in [
        (Codec::Av1, "AV1"),
        (Codec::Hevc, "HEVC"),
        (Codec::H264, "H.264"),
    ] {
        if caps.iter().any(|c| c.codec == codec && c.hardware) {
            names.push(label);
        }
    }
    (!names.is_empty()).then(|| names.join(" / "))
}

/// 生成「编码显卡」行副标题（含硬编能力摘要、跨卡桥接提示与离线回退提示）。
pub(crate) fn build_encode_gpu_caption(
    adapters: &[HardwareAdapterDesc],
    selected_idx: Option<usize>,
    fell_back: bool,
    hw_summary: Option<&str>,
    probing: bool,
) -> String {
    let Some(sel) = selected_idx.and_then(|i| adapters.get(i)) else {
        return "未检测到可用硬件显卡，当前将使用软件编码".to_string();
    };
    let mut parts = vec!["本机被控时使用的硬件编码显卡".to_string()];
    if probing {
        parts.push("正在检测硬编能力…".to_string());
    } else if let Some(hw) = hw_summary {
        parts.push(format!("硬编支持：{hw}"));
    }
    if !sel.is_primary {
        if let Some(primary) = adapters.iter().find(|a| a.is_primary) {
            parts.push(format!(
                "主显示器在 {}，将自动启用跨卡帧桥接",
                primary.description.trim()
            ));
        }
    }
    if fell_back {
        parts.push("上次选择的显卡已离线，已自动回退当前主显示卡".to_string());
    }
    parts.join(" · ")
}

/// 生成「解码显卡」行副标题（含硬解能力摘要与离线回退提示）。
pub(crate) fn build_decode_gpu_caption(
    adapters: &[HardwareAdapterDesc],
    selected_idx: Option<usize>,
    fell_back: bool,
    hw_summary: Option<&str>,
    probing: bool,
) -> String {
    if selected_idx.and_then(|i| adapters.get(i)).is_none() {
        return "未检测到可用硬件显卡，当前将使用软件解码".to_string();
    }
    let mut parts = vec!["控制远端画面解码与渲染使用的显卡".to_string()];
    if probing {
        parts.push("正在检测硬解能力…".to_string());
    } else if let Some(hw) = hw_summary {
        parts.push(format!("硬解支持：{hw}"));
    }
    if fell_back {
        parts.push("上次选择的显卡已离线，已自动回退当前主显示卡".to_string());
    }
    parts.join(" · ")
}

/// RAII 抑制守卫：程序填充/同步下拉框期间屏蔽 `SelectionChanged`，彻底杜绝回填回声与锁屏误弹解锁框。
struct SuppressGuard<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for SuppressGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// 用给定文案列表重建 `ComboBox` 项（样式自动继承 `SoftComboBox` 的 `ItemContainerStyle`）。
fn populate_combo_items(combo: &ComboBox, labels: &[String]) -> Result<()> {
    let items_ctrl: ItemsControl = combo.cast()?;
    let items = items_ctrl.Items()?;
    items.Clear()?;
    for label in labels {
        let item = ComboBoxItem::new()?;
        let content_ctrl: ContentControl = item.cast()?;
        let content = windows::Foundation::PropertyValue::CreateString(HSTRING::from(label))?;
        content_ctrl.SetContent(&content)?;
        let inspectable: IInspectable = item.cast()?;
        items.Append(&inspectable)?;
    }
    Ok(())
}

impl App {
    /// 同步设置页「编码显卡 / 解码显卡」下拉列表、选中项与副标题（纯 DXGI 零唤醒）。
    pub(crate) fn sync_gpu_settings_ui(&mut self) -> Result<()> {
        let adapters = list_hardware_adapters();
        let list_changed = adapters != self.chrome.gpu_adapters;
        let labels = if adapters.is_empty() {
            vec!["未检测到硬件显卡（软件模式）".to_string()]
        } else {
            build_adapter_labels(&adapters)
        };

        let enc_sel = adapter_selector_from_gpu_pref(self.chrome.local_prefs.encode_gpu.as_ref());
        let dec_sel = adapter_selector_from_gpu_pref(self.chrome.local_prefs.decode_gpu.as_ref());
        let (enc_idx, enc_fallback) = match_adapter_index(&adapters, enc_sel.as_ref());
        let (dec_idx, dec_fallback) = match_adapter_index(&adapters, dec_sel.as_ref());

        self.chrome.gpu_adapters = adapters;
        self.chrome.encode_gpu_synced_idx = enc_idx;
        self.chrome.decode_gpu_synced_idx = dec_idx;
        self.chrome.encode_gpu_fallback = enc_fallback;
        self.chrome.decode_gpu_fallback = dec_fallback;

        self.chrome
            .gpu_combo_suppress
            .store(true, Ordering::Release);
        let _guard = SuppressGuard(&self.chrome.gpu_combo_suppress);

        let editable = !self.client_lock.locked && !self.chrome.gpu_adapters.is_empty();
        for (name, target_idx) in [("EncodeGpuBox", enc_idx), ("DecodeGpuBox", dec_idx)] {
            if let Some(combo) = self.find_opt::<ComboBox>(name) {
                let empty_items = combo
                    .cast::<ItemsControl>()
                    .and_then(|ic| ic.Items())
                    .map(|it| it.Size().unwrap_or(0) == 0)
                    .unwrap_or(true);
                if list_changed || empty_items {
                    populate_combo_items(&combo, &labels)?;
                }
                let idx_i32 = target_idx.map(|i| i as i32).unwrap_or(0);
                let selector: Selector = combo.cast()?;
                if selector.SelectedIndex().unwrap_or(-1) != idx_i32 {
                    selector.SetSelectedIndex(idx_i32)?;
                }
                if let Some(adapter) = target_idx.and_then(|i| self.chrome.gpu_adapters.get(i)) {
                    let tip = build_gpu_tooltip(adapter);
                    let _ = ToolTipService::SetToolTip(
                        &combo,
                        windows::Foundation::PropertyValue::CreateString(HSTRING::from(tip))?,
                    );
                }
            }
            if let Some(ctrl) = self.find_opt::<Control>(name) {
                ctrl.SetIsEnabled(editable)?;
            }
        }
        drop(_guard);

        self.refresh_gpu_captions()
    }

    /// 刷新「编码显卡 / 解码显卡」副标题中的硬件编解码能力与状态提示（O(1) 无阻塞）。
    pub(crate) fn refresh_gpu_captions(&mut self) -> Result<()> {
        let rev = rc_client_core::codec_selector::default_hardware_caps_revision();
        let probing = rc_client_core::codec_selector::is_default_hardware_caps_probe_in_flight();
        self.chrome.gpu_caps_last_rev = rev;
        self.chrome.gpu_caps_last_probing = probing;

        let probed = rc_platform_win::media_caps::probed();
        let enc_hw = probed
            .as_deref()
            .and_then(|c| summarize_hw_codecs(&c.encode));
        let dec_hw = probed
            .as_deref()
            .and_then(|c| summarize_hw_codecs(&c.decode));

        let enc_caption = build_encode_gpu_caption(
            &self.chrome.gpu_adapters,
            self.chrome.encode_gpu_synced_idx,
            self.chrome.encode_gpu_fallback,
            enc_hw.as_deref(),
            (probing || self.chrome.gpu_reprobe_pending) && enc_hw.is_none(),
        );
        let dec_caption = build_decode_gpu_caption(
            &self.chrome.gpu_adapters,
            self.chrome.decode_gpu_synced_idx,
            self.chrome.decode_gpu_fallback,
            dec_hw.as_deref(),
            (probing || self.chrome.gpu_reprobe_pending) && dec_hw.is_none(),
        );
        let _ = self.label("EncodeGpuCaption", &enc_caption);
        let _ = self.label("DecodeGpuCaption", &dec_caption);
        Ok(())
    }

    /// 50ms UI tick 轻量巡检：
    /// 1. 若快速连续切卡留下了待合并重探标记，等在途探测结束后单飞补发最新组合重探；
    /// 2. 停留在设置页且后台硬件探测修订号或进行态变化时刷新副标题。
    pub(crate) fn tick_gpu_caps_caption(&mut self) -> Result<()> {
        let mut probing =
            rc_client_core::codec_selector::is_default_hardware_caps_probe_in_flight();
        if self.chrome.gpu_reprobe_pending && !probing {
            self.chrome.gpu_reprobe_pending = false;
            let rev_before = rc_client_core::codec_selector::default_hardware_caps_revision();
            if rc_platform_win::media_caps::reload_from_disk_if_present() {
                let _ = rc_client_core::codec_selector::reload_default_hardware_caps_from_disk();
                let _ = rc_platform_win::media_caps::reload_from_disk_if_present();
                crate::biz::session_codec_choice::notify_host_agent_reload_media_caps_async(
                    rev_before,
                );
            } else {
                let started =
                    rc_client_core::codec_selector::trigger_forced_default_hardware_caps_probe();
                if started {
                    crate::biz::session_codec_choice::notify_host_agent_reload_media_caps_async(
                        rev_before,
                    );
                } else {
                    self.chrome.gpu_reprobe_pending = true;
                }
            }
            probing = rc_client_core::codec_selector::is_default_hardware_caps_probe_in_flight();
        }
        if self.page != super::super::actions::Page::Settings {
            return Ok(());
        }
        let rev = rc_client_core::codec_selector::default_hardware_caps_revision();
        if rev != self.chrome.gpu_caps_last_rev || probing != self.chrome.gpu_caps_last_probing {
            self.refresh_gpu_captions()?;
        }
        Ok(())
    }

    /// 「编码显卡」下拉框切换处理。
    pub(crate) fn on_encode_gpu_changed(&mut self) -> Result<()> {
        self.apply_gpu_combo_selection(true)
    }

    /// 「解码显卡」下拉框切换处理。
    pub(crate) fn on_decode_gpu_changed(&mut self) -> Result<()> {
        self.apply_gpu_combo_selection(false)
    }

    fn apply_gpu_combo_selection(&mut self, is_encode: bool) -> Result<()> {
        let box_name = if is_encode {
            "EncodeGpuBox"
        } else {
            "DecodeGpuBox"
        };
        let Some(idx) = self.combo_index(box_name) else {
            return Ok(());
        };
        let synced = if is_encode {
            self.chrome.encode_gpu_synced_idx
        } else {
            self.chrome.decode_gpu_synced_idx
        };
        if synced == Some(idx) {
            return Ok(());
        }
        let Some(adapter) = self.chrome.gpu_adapters.get(idx).cloned() else {
            return Ok(());
        };
        let new_selector = gpu_selector_from_adapter(&adapter);
        let prev_selector = if is_encode {
            self.chrome.local_prefs.encode_gpu.replace(new_selector)
        } else {
            self.chrome.local_prefs.decode_gpu.replace(new_selector)
        };
        if !self.save_local_prefs()? {
            if is_encode {
                self.chrome.local_prefs.encode_gpu = prev_selector;
            } else {
                self.chrome.local_prefs.decode_gpu = prev_selector;
            }
            let _ = self.sync_gpu_settings_ui();
            return Ok(());
        }

        if is_encode {
            self.chrome.encode_gpu_synced_idx = Some(idx);
            self.chrome.encode_gpu_fallback = false;
        } else {
            self.chrome.decode_gpu_synced_idx = Some(idx);
            self.chrome.decode_gpu_fallback = false;
        }

        if let Some(combo) = self.find_opt::<ComboBox>(box_name) {
            let tip = build_gpu_tooltip(&adapter);
            let _ = ToolTipService::SetToolTip(
                &combo,
                windows::Foundation::PropertyValue::CreateString(HSTRING::from(tip))?,
            );
        }

        let enc_sel = adapter_selector_from_gpu_pref(self.chrome.local_prefs.encode_gpu.as_ref());
        let dec_sel = adapter_selector_from_gpu_pref(self.chrome.local_prefs.decode_gpu.as_ref());
        let rev_before = rc_client_core::codec_selector::default_hardware_caps_revision();
        let (enc_chg, dec_chg, cache_hit) =
            rc_platform_win::apply_gpu_preferences(enc_sel, dec_sel);

        // 先通知后台代理重载偏好与编码目标 LUID（异步非阻塞）
        super::settings_page::notify_agent_reload_prefs();

        if enc_chg.effective_gpu_changed() || dec_chg.effective_gpu_changed() {
            if cache_hit {
                // 0ms 命中多显卡历史缓存：立即同步 Core 内存快照，并清除 forced 标记与待重探队列
                self.chrome.gpu_reprobe_pending = false;
                let _ = rc_client_core::codec_selector::reload_default_hardware_caps_from_disk();
                let _ = rc_platform_win::media_caps::reload_from_disk_if_present();
                crate::biz::session_codec_choice::notify_host_agent_reload_media_caps_async(
                    rev_before,
                );
            } else {
                // 未命中历史缓存：单飞后台触发 rc-cli probe-caps；若已有在途探测则登记合并待重探标记
                let started =
                    rc_client_core::codec_selector::trigger_forced_default_hardware_caps_probe();
                if started {
                    self.chrome.gpu_reprobe_pending = false;
                    crate::biz::session_codec_choice::notify_host_agent_reload_media_caps_async(
                        rev_before,
                    );
                } else {
                    self.chrome.gpu_reprobe_pending = true;
                }
            }
        }

        self.refresh_gpu_captions()?;
        let role = if is_encode {
            "编码显卡"
        } else {
            "解码显卡"
        };
        tracing::info!(
            role,
            gpu = %adapter.description,
            luid = format_args!("0x{:016x}", adapter.luid),
            cache_hit,
            "[settings] 已更新显卡偏好"
        );
        self.show_toast(&format!(
            "已切换{role}为 {}，下次建立会话时生效",
            adapter.description.trim()
        ))
    }
}

#[cfg(test)]
#[path = "gpu_settings_test.rs"]
mod tests;
