//! oneVPL 编码参数构造器（不跨移动保存自引用指针）与硬件能力探测。

use super::*;

#[derive(Clone, Copy)]
pub(super) struct InitBrcEnvelope {
    pub(super) brc_mult: u16,
    pub(super) buf_kb: u16,
    pub(super) init_kb: u16,
}

#[derive(Clone)]
pub(super) struct VplParamPack {
    pub(super) video: mfxVideoParam,
    pub(super) co: mfxExtCodingOption,
    pub(super) co2: mfxExtCodingOption2,
    pub(super) co3: mfxExtCodingOption3,
    pub(super) vsi: mfxExtVideoSignalInfo,
    pub(super) ext_ptrs: [*mut mfxExtBuffer; 4],
}

impl VplParamPack {
    pub(super) fn build(
        config: &EncoderConfig,
        low_power: bool,
        fixed_brc: Option<InitBrcEnvelope>,
    ) -> std::result::Result<(Self, InitBrcEnvelope), VplErr> {
        let codec_id = match config.codec {
            Codec::H264 => MFX_CODEC_AVC,
            Codec::Hevc => MFX_CODEC_HEVC,
            Codec::Av1 => MFX_CODEC_AV1,
        };

        let w = config.resolution.width;
        let h = config.resolution.height;
        if w == 0 || h == 0 || w > MAX_VPL_DIM || h > MAX_VPL_DIM {
            return Err(VplErr::Unsupported(format!(
                "VPL resolution {w}x{h} out of valid range"
            )));
        }
        let fps = config.fps.max(1);
        let (brc_mult, target_kbps, buf_kb, init_kb) = match fixed_brc {
            Some(env) => (
                env.brc_mult,
                compute_reset_target_kbps(config.bitrate_bps, env.brc_mult),
                env.buf_kb,
                env.init_kb,
            ),
            None => initial_brc(config),
        };
        let env = InitBrcEnvelope {
            brc_mult,
            buf_kb,
            init_kb,
        };

        // Intel `vpl-gpu-rt`（`hevcehw_base_task.cpp:36` / H.264 `AsyncRoutineEmulator`）在
        // `EncodedOrder == 0 && AsyncDepth > 1` 时会强制设置 `m_bufferSize >= 1`，不仅增加整整
        // 1 帧（16.7ms@60fps）缓冲延迟，还会令首帧返回 `MFX_ERR_MORE_DATA (-10)` 并锁住输入表面。
        // 固定 `AsyncDepth = 1` 使 `m_bufferSize == 0`，实现真正的 0 帧额外延迟与首帧即出 syncp。
        let mut video = mfxVideoParam {
            AsyncDepth: 1,
            IOPattern: MFX_IOPATTERN_IN_VIDEO_MEMORY,
            ..Default::default()
        };

        let m = &mut video.mfx;
        m.LowPower = if low_power {
            MFX_CODINGOPTION_ON
        } else {
            MFX_CODINGOPTION_OFF
        };
        m.BRCParamMultiplier = brc_mult;
        m.CodecId = codec_id;
        m.CodecProfile = match config.codec {
            Codec::H264 => MFX_PROFILE_AVC_HIGH,
            Codec::Hevc => MFX_PROFILE_HEVC_MAIN,
            Codec::Av1 => MFX_PROFILE_AV1_MAIN,
        };
        m.TargetUsage = MFX_TARGETUSAGE_6;
        m.GopPicSize = if config.gop_len == 0 {
            u16::MAX
        } else {
            config.gop_len.clamp(1, u16::MAX as u32) as u16
        };
        m.GopRefDist = 1; // 零 B 帧
        m.GopOptFlag = MFX_GOP_CLOSED; // 严格闭合 GOP（无 RASL）
        m.IdrInterval = match config.codec {
            Codec::H264 => 0, // AVC: 0 = 每个 I 帧均为 IDR
            Codec::Hevc => 1, // HEVC: 1 = 每个 GOP 首帧均为 IDR
            Codec::Av1 => 0,
        };
        m.RateControlMethod = MFX_RATECONTROL_CBR;
        m.TargetKbps = target_kbps;
        m.MaxKbps = target_kbps;
        m.BufferSizeInKB = buf_kb;
        m.InitialDelayInKB = init_kb;
        m.NumSlice = 1;
        m.NumRefFrame = 1;

        m.FrameInfo.FourCC = MFX_FOURCC_NV12;
        m.FrameInfo.ChromaFormat = MFX_CHROMAFORMAT_YUV420;
        m.FrameInfo.PicStruct = MFX_PICSTRUCT_PROGRESSIVE;
        m.FrameInfo.Width = align16(w);
        m.FrameInfo.Height = align16(h);
        m.FrameInfo.CropX = 0;
        m.FrameInfo.CropY = 0;
        m.FrameInfo.CropW = w as u16;
        m.FrameInfo.CropH = h as u16;
        m.FrameInfo.FrameRateExtN = fps;
        m.FrameInfo.FrameRateExtD = 1;
        m.FrameInfo.AspectRatioW = 1;
        m.FrameInfo.AspectRatioH = 1;
        m.FrameInfo.BitDepthLuma = 8;
        m.FrameInfo.BitDepthChroma = 8;

        let co = mfxExtCodingOption {
            AUDelimiter: MFX_CODINGOPTION_OFF,
            PicTimingSEI: MFX_CODINGOPTION_OFF,
            NalHrdConformance: MFX_CODINGOPTION_OFF,
            VuiNalHrdParameters: MFX_CODINGOPTION_OFF,
            VuiVclHrdParameters: MFX_CODINGOPTION_OFF,
            MaxDecFrameBuffering: 1,
            ..Default::default()
        };

        // 注意：BRefType / BufferingPeriodSEI / DisableVUI 均非 MFX_CODINGOPTION_* 枚举！
        let co2 = mfxExtCodingOption2 {
            RepeatPPS: MFX_CODINGOPTION_ON,
            BufferingPeriodSEI: MFX_BPSEI_DEFAULT, // 0
            DisableVUI: 0,                         // 0 = 保留 VUI（写入 BT.709 有限范围！）
            BRefType: MFX_B_REF_OFF,               // 1
            AdaptiveI: MFX_CODINGOPTION_OFF,
            AdaptiveB: MFX_CODINGOPTION_OFF,
            LookAheadDepth: 0,
            MBBRC: MFX_CODINGOPTION_ON,
            ..Default::default()
        };

        let mut co3 = mfxExtCodingOption3::default();
        co3.set_low_delay_brc(MFX_CODINGOPTION_ON);
        co3.set_scenario_info(MFX_SCENARIO_REMOTE_GAMING);
        co3.set_adaptive_cqm(MFX_CODINGOPTION_OFF);
        co3.set_adaptive_ref(MFX_CODINGOPTION_OFF);
        if matches!(config.codec, Codec::H264 | Codec::Hevc) {
            co3.set_p_ref_type(MFX_P_REF_SIMPLE); // 1（非 0x20）
            co3.set_gpb(MFX_CODINGOPTION_OFF);
        }

        let vsi = mfxExtVideoSignalInfo::default(); // BT.709 Limited Range (1/1/1, VideoFullRange=0)

        Ok((
            Self {
                video,
                co,
                co2,
                co3,
                vsi,
                ext_ptrs: [std::ptr::null_mut(); 4],
            },
            env,
        ))
    }

    pub(super) fn bind_ext_buffers(&mut self, codec: Codec) {
        match codec {
            Codec::Av1 => {
                self.ext_ptrs[0] = (&mut self.vsi as *mut mfxExtVideoSignalInfo).cast();
                self.ext_ptrs[1] = (&mut self.co3 as *mut mfxExtCodingOption3).cast();
                self.video.ExtParam = self.ext_ptrs.as_mut_ptr();
                self.video.NumExtParam = 2;
            }
            _ => {
                self.ext_ptrs[0] = (&mut self.co as *mut mfxExtCodingOption).cast();
                self.ext_ptrs[1] = (&mut self.co2 as *mut mfxExtCodingOption2).cast();
                self.ext_ptrs[2] = (&mut self.co3 as *mut mfxExtCodingOption3).cast();
                self.ext_ptrs[3] = (&mut self.vsi as *mut mfxExtVideoSignalInfo).cast();
                self.video.ExtParam = self.ext_ptrs.as_mut_ptr();
                self.video.NumExtParam = 4;
            }
        }
    }
}

/// 探测本机 Intel oneVPL 对指定 codec 的硬件编码能力（零残留会话）。
pub fn probe_vpl(shared: &SharedDevice, codec: Codec) -> Option<VplProbeInfo> {
    let adapter = shared.adapter_info();
    if adapter.vendor_id != VENDOR_INTEL {
        return None;
    }
    let lib = VplLibrary::load().ok()?;
    let (loader, session) = lib.open_d3d11_session(adapter.luid).ok()?;

    let mut result = None;
    let st_hdl = unsafe {
        (lib.core_set_handle)(session, MFX_HANDLE_D3D11_DEVICE, shared.device().as_raw())
    };
    if st_hdl >= MFX_ERR_NONE {
        let query_res = |res: Resolution, low_power: bool| -> bool {
            let probe_cfg = EncoderConfig {
                codec,
                resolution: res,
                fps: 60,
                bitrate_bps: 8_000_000,
                gop_len: 120,
                ..EncoderConfig::default()
            };
            let Ok((mut in_pack, _)) = VplParamPack::build(&probe_cfg, low_power, None) else {
                return false;
            };
            let Ok((mut out_pack, _)) = VplParamPack::build(&probe_cfg, low_power, None) else {
                return false;
            };
            in_pack.bind_ext_buffers(codec);
            out_pack.bind_ext_buffers(codec);
            let st =
                unsafe { (lib.encode_query)(session, &mut in_pack.video, &mut out_pack.video) };
            st >= MFX_ERR_NONE
                && st != MFX_WRN_PARTIAL_ACCELERATION
                && out_pack.video.mfx.GopRefDist <= 1
        };

        for low_power in [true, false] {
            if query_res(Resolution::new(1920, 1080), low_power) {
                let (max_w, max_h) = if query_res(Resolution::new(3840, 2160), low_power) {
                    (3840, 2160)
                } else if query_res(Resolution::new(2560, 1440), low_power) {
                    (2560, 1440)
                } else {
                    (1920, 1080)
                };
                result = Some(VplProbeInfo {
                    codec,
                    max_width: max_w,
                    max_height: max_h,
                    low_power,
                    dynamic_bitrate: true,
                });
                break;
            }
        }
    }

    unsafe {
        let _ = (lib.close)(session);
        if !loader.is_null() {
            if let Some(d) = &lib.dispatch {
                (d.unload)(loader);
            }
        }
    }

    result
}
