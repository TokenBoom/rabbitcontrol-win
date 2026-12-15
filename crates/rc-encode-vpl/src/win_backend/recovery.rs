//! 稀疏 IDR 的码控补偿。Intel UHD 上 AVC 接受 BRC_ONLY，HEVC 会把它改回
//! NO_SKIP，且仅扩大 VBV 仍会在反复恢复时耗尽。HEVC 在原 IDR 边界重启编码序列，
//! 并叠加弱网门控、剩余预算校验、冷却期、慢驱动双阈值熔断与软件回退毒化保护。

use std::time::Instant;

use super::*;
use crate::desktop_brc::has_budget_for_reset;

const MFX_SKIPFRAME_BRC_ONLY: u16 = 3;

/// oneVPL mfxstructures.h, mfxExtEncoderResetOption.
#[repr(C)]
struct ResetOption {
    header: mfxExtBuffer,
    start_new_sequence: u16,
    reserved: [u16; 11],
}

const _: () = assert!(size_of::<ResetOption>() == 32);

impl ResetOption {
    fn new(start_new_sequence: u16) -> Self {
        Self {
            header: mfxExtBuffer {
                BufferId: mfx_make_fourcc(b'E', b'N', b'R', b'O'),
                BufferSz: size_of::<Self>() as u32,
            },
            start_new_sequence,
            reserved: [0; 11],
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Recovery {
    Ordinary,
    AvcCredit,
    HevcRestart,
}

impl InitBrcEnvelope {
    pub(super) fn buffer_kb(&self) -> u32 {
        u32::from(self.buf_kb) * u32::from(self.brc_mult)
    }
}

impl VplParamPack {
    /// 仅克隆尚未绑定指针的配置。部分驱动 Query 认可、Init 才拒绝或软降级扩展，
    /// 此时在同一 `low_power` 档位用原参数重试一次，绝不误将 VDENC 踢出硬编。
    pub(super) fn init(
        &mut self,
        lib: &VplLibrary,
        session: mfxSession,
        codec: Codec,
    ) -> mfxStatus {
        if codec == Codec::H264 && self.supports_avc_credit(lib, session) {
            let mut candidate = self.clone();
            candidate.co2.SkipFrame = MFX_SKIPFRAME_BRC_ONLY;
            candidate.bind_ext_buffers(codec);
            // SAFETY: 仅在绑定后原址调用 Init，返回时不保留临时扩展指针。
            let st = unsafe { (lib.encode_init)(session, &mut candidate.video) };
            if st == MFX_WRN_PARTIAL_ACCELERATION {
                // `st >= 0` 表示编码器已初始化；重试无 SkipFrame 同档前必须先关闭。
                unsafe {
                    let _ = (lib.encode_close)(session);
                }
            } else if !matches!(
                st,
                MFX_ERR_UNSUPPORTED
                    | MFX_ERR_INVALID_VIDEO_PARAM
                    | MFX_ERR_INCOMPATIBLE_VIDEO_PARAM
            ) {
                self.video.mfx.FrameInfo = candidate.video.mfx.FrameInfo;
                return st;
            }
        }
        self.bind_ext_buffers(codec);
        // SAFETY: 使用未修改的基础配置，各扩展参数保持原址至调用返回。
        unsafe { (lib.encode_init)(session, &mut self.video) }
    }

    /// 先 Query 具体的 AVC 配置。不得用 INSERT_DUMMY 或 INSERT_NOTHING 代替码控记账。
    fn supports_avc_credit(&self, lib: &VplLibrary, session: mfxSession) -> bool {
        let mut input = self.clone();
        let mut output = self.clone();
        input.co2.SkipFrame = MFX_SKIPFRAME_BRC_ONLY;
        input.bind_ext_buffers(Codec::H264);
        output.bind_ext_buffers(Codec::H264);
        // SAFETY: Query 同步调用，输入输出各自持有已就地绑定的扩展参数。
        let st = unsafe { (lib.encode_query)(session, &mut input.video, &mut output.video) };
        st >= MFX_ERR_NONE
            && st != MFX_WRN_PARTIAL_ACCELERATION
            && output.co2.SkipFrame == MFX_SKIPFRAME_BRC_ONLY
    }
}

impl Recovery {
    pub(super) fn probe(lib: &VplLibrary, session: mfxSession, codec: Codec) -> Self {
        let mut video = mfxVideoParam::default();
        match codec {
            Codec::Av1 => Self::Ordinary,
            Codec::H264 => {
                // 以实际回读为准，驱动可能在 Init / Reset 时修正请求值。
                let mut co2 = mfxExtCodingOption2::default();
                let mut ptr = std::ptr::from_mut(&mut co2).cast();
                video.ExtParam = &mut ptr;
                video.NumExtParam = 1;
                // SAFETY: session 已初始化，输出缓冲在调用期间存活。
                let st = unsafe { (lib.encode_get_video_param)(session, &mut video) };
                if st == MFX_ERR_NONE && co2.SkipFrame == MFX_SKIPFRAME_BRC_ONLY {
                    Self::AvcCredit
                } else {
                    Self::Ordinary
                }
            }
            Codec::Hevc => {
                // Intel `vpl-gpu-rt` 中 `mfxExtEncoderResetOption` 属于 Reset 专用扩展，
                // Mode 2 Query 会将其清零，仅 Mode 1 Query（`in = NULL`）回报字段支持标记（非零）。
                let mut option = ResetOption::new(MFX_CODINGOPTION_UNKNOWN);
                let mut ptr = std::ptr::from_mut(&mut option).cast();
                video.mfx.CodecId = MFX_CODEC_HEVC;
                video.ExtParam = &mut ptr;
                video.NumExtParam = 1;
                // SAFETY: Query 模式 1 只查询扩展支持，不修改会话，ptr 指向完整可写的 32 字节结构。
                let st = unsafe { (lib.encode_query)(session, std::ptr::null_mut(), &mut video) };
                if st == MFX_ERR_NONE && option.start_new_sequence != 0 {
                    Self::HevcRestart
                } else {
                    Self::Ordinary
                }
            }
        }
    }

    pub(super) fn configure_reset(&self, pack: &mut VplParamPack) {
        if *self == Self::AvcCredit {
            pack.co2.SkipFrame = MFX_SKIPFRAME_BRC_ONLY;
        }
    }
}

impl WinVplOps {
    /// 不增加编码请求。返回值只用于 AVC 已确认的 BRC_ONLY 模式，其余路径始终为 0。
    ///
    /// 调用方须先校验当前槽位未 `Locked`；若剩余调度预算不足、冷却期未过或有在途任务，
    /// 直接跳过本次 Reset 返回 `Ok(0)` 而不触发慢驱动熔断。
    pub(super) fn prepare_sparse_idr(
        &mut self,
        missed: u16,
        allow_hevc_reset: bool,
        now_us: u32,
        wall_now: Instant,
        remaining_budget_us: i32,
    ) -> std::result::Result<u16, VplErr> {
        if missed == 0 || self.recovery == Recovery::Ordinary {
            return Ok(0);
        }
        if self.recovery == Recovery::AvcCredit {
            return Ok(missed);
        }
        if !allow_hevc_reset {
            return Ok(0);
        }
        if !has_budget_for_reset(remaining_budget_us) {
            return Ok(0);
        }
        if !self.sparse_idr.can_hevc_reset(now_us, wall_now) {
            return Ok(0);
        }
        // VplEngine 对该后端只允许一个在途任务。未取走的输出或驱动仍持有的表面均不重置。
        if self
            .slots
            .iter()
            .any(|s| !s.syncp.is_null() || s.surface.Data.Locked != 0)
        {
            return Ok(0);
        }
        let (mut pack, _) = VplParamPack::build(&self.config, self.low_power, Some(self.init_brc))?;
        pack.bind_ext_buffers(Codec::Hevc);
        let base_n = usize::from(pack.video.NumExtParam);
        debug_assert!(base_n <= pack.ext_ptrs.len());
        let count = base_n.min(pack.ext_ptrs.len());
        let mut option = ResetOption::new(MFX_CODINGOPTION_ON);
        let mut ext = [std::ptr::null_mut(); 5];
        ext[..count].copy_from_slice(&pack.ext_ptrs[..count]);
        ext[count] = std::ptr::from_mut(&mut option).cast();
        pack.video.ExtParam = ext.as_mut_ptr();
        pack.video.NumExtParam = (count + 1) as u16;
        // SAFETY: 在途已清空，pack、option 和指针数组保持原址直到同步 Reset 返回。
        let t0 = Instant::now();
        let st = unsafe { (self.lib.encode_reset)(self.session, &mut pack.video) };
        let elapsed = t0.elapsed();
        match st {
            // `st > 0` 表示驱动已把活跃会话切入部分软加速，必须返回 Fatal 毒化会话触发干净回退，
            // 严禁继续在软编会话上跑后续 P 帧。
            MFX_WRN_PARTIAL_ACCELERATION => {
                self.recovery = Recovery::Ordinary;
                Err(VplErr::Fatal(
                    "VPL sparse IDR reset returned PARTIAL_ACCELERATION".into(),
                ))
            }
            status if status >= MFX_ERR_NONE => {
                // 立即记录冷却：即便随后的 EncodeFrameAsync 返回 Busy 也不在重试时重复 Reset。
                self.sparse_idr.record_hevc_reset(now_us, wall_now);
                if self.slow_reset.observe(elapsed) {
                    self.recovery = Recovery::Ordinary;
                    tracing::warn!(
                        elapsed_ms = elapsed.as_millis() as u64,
                        "VPL sparse IDR reset exceeded latency budget; disabling HEVC restart"
                    );
                }
                Ok(0)
            }
            MFX_ERR_UNSUPPORTED
            | MFX_ERR_INVALID_VIDEO_PARAM
            | MFX_ERR_INCOMPATIBLE_VIDEO_PARAM => {
                // 可选扩展遭拒时本次仍走原有强制 IDR，不干扰独立的动态码率 Reset。
                self.recovery = Recovery::Ordinary;
                tracing::debug!(st, "VPL sparse IDR reset unavailable");
                Ok(0)
            }
            _ => Err(map_vpl_status("VPL sparse IDR reset", st)),
        }
    }
}
