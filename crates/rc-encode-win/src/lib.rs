//! Windows 编码端统一路由、并发会话配额、跨端（macOS VideoToolbox）码流卫兵与错误归因层。
//!
//! 本 crate 保持 **100% 纯安全 Rust（`#![deny(unsafe_code)]`）** 与零平台 API 依赖，
//! 可在 Windows 与 macOS 上离线运行全部单元测试与跨端黄金码流兼容性校验。

#![deny(missing_docs)]
#![deny(unsafe_code)]

pub mod bitstream;
pub mod budget;
pub mod guard;
pub mod router;

pub use bitstream::{
    classify_frame_kind, extract_access_unit_dimensions, parse_av1_seq_dimensions,
    parse_h264_sps_dimensions, validate_access_unit, BitstreamError, GopInspector, GopSummary,
    ParamSetEvent, ParamSetTracker, Picture, RandomAccess, SliceCounts,
};
pub use budget::{SessionBudget, SessionPermit, SessionPriority};
pub use guard::GuardedEncoder;
pub use router::{
    select_backend_order, BackendKind, EncoderBackendChoice, WIN_ENCODER_CACHE_EPOCH,
};
