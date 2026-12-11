//! 文件传输的冲突识别与事件合并（#38 对齐 macOS v0.2.66 / core#16）。
//!
//! 这里只放**纯逻辑**：错误分类、同 tick 进度合并、冲突与启动调用的乱序对账。
//! 界面（弹窗、传输队列）在 `app/pages/tools.rs`，只消费这里的结论。

use std::collections::HashMap;

use rc_client_core::session_bridge::ToolClientError;
use rc_tools::file_transfer::{FileEvent, TransferItem, TransferStatus};

/// 自动重命名耗尽（远端把编号后缀用完了）：按普通失败呈现，不再弹冲突框。
pub(crate) const AUTORENAME_EXHAUSTED_MARKER: &str = "自动重命名尝试次数已达上限";

/// 同名冲突错误的结构化结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FileConflictKind {
    /// 同名冲突，可弹确认框（`detail` 是前缀后的说明，可能为空）。
    Conflict {
        /// 冲突说明（如「目标文件已存在: name」的 name 部分）。
        detail: String,
    },
    /// 自动重命名尝试次数已达上限：按普通失败呈现。
    Exhausted,
}

/// 锚定识别 `file.already_exists` 冲突错误：前缀后必须到结尾、或紧跟 `:` / `：`。
///
/// 不做宽泛子串匹配——本地路径恰好含 `file.already_exists` 时不能误判。
/// 自动重命名耗尽（`…: 自动重命名尝试次数已达上限: name`）单独归为 [`FileConflictKind::Exhausted`]。
pub(crate) fn classify_conflict_text(raw: &str) -> Option<FileConflictKind> {
    let trimmed = raw.trim();
    let suffix = trimmed
        .strip_prefix(rc_tools::FILE_CONFLICT_ERROR_PREFIX)
        .and_then(|rest| {
            (rest.is_empty() || rest.starts_with(':') || rest.starts_with('：'))
                .then(|| rest.trim_start_matches([':', '：']).trim())
        })?;
    if suffix.starts_with(AUTORENAME_EXHAUSTED_MARKER) {
        return Some(FileConflictKind::Exhausted);
    }
    Some(FileConflictKind::Conflict {
        detail: suffix.to_string(),
    })
}

/// 同步启动调用的错误分类：权限拒绝**严格优先**于冲突识别。
///
/// - 本机未允许文件互传（`allow_file_transfer == false`）：一律按权限拒绝呈现，
///   错误内容再像冲突也不弹确认框（不变量，见 #38）；
/// - `ToolClientError::Forbidden`（远端 `tool.forbidden`，结构化变体）：权限拒绝；
/// - `Failed` 且消息锚定冲突前缀：冲突 / 自动重命名耗尽；
/// - 其余：普通失败。
pub(crate) fn classify_start_error(
    err: &ToolClientError,
    allow_file_transfer: bool,
) -> Result<FileConflictKind, String> {
    // 权限严格优先：本机没允许文件互传时，任何错误都不路由成冲突弹窗
    if !allow_file_transfer {
        return Err(match err {
            ToolClientError::Forbidden { message, .. } => message.clone(),
            other => other.to_string(),
        });
    }
    if matches!(err, ToolClientError::Forbidden { .. }) {
        return Err(err.to_string());
    }
    let text = match err {
        ToolClientError::Failed { message, .. } => message.clone(),
        other => other.to_string(),
    };
    Ok(match classify_conflict_text(&text) {
        Some(kind) => kind,
        None => return Err(text),
    })
}

/// 异步终态错误（`TransferItem.error`）的冲突识别：只认锚定前缀。
///
/// 权限拒绝在建库调用时就被结构化拦下了，异步终态里不应出现权限形态；
/// 出现也只按普通失败呈现，不会弹冲突框。
pub(crate) fn classify_transfer_error(raw: &str) -> Option<FileConflictKind> {
    classify_conflict_text(raw)
}

/// 同一 tick 内同一任务的连续 `Active` 进度只保留最新快照；终态永不丢弃、
/// 不跨终态重排；非传输事件严格保持原 FIFO 顺序（参考 macOS `coalesce_file_events`）。
pub(crate) fn coalesce_file_events(events: Vec<FileEvent>) -> Vec<FileEvent> {
    let mut out = Vec::with_capacity(events.len());
    let mut last_active_idx: HashMap<u64, usize> = HashMap::new();
    for ev in events {
        match ev {
            FileEvent::TransferUpdated(item) => {
                if item.status == TransferStatus::Active {
                    if let Some(&idx) = last_active_idx.get(&item.id) {
                        out[idx] = FileEvent::TransferUpdated(item);
                    } else {
                        last_active_idx.insert(item.id, out.len());
                        out.push(FileEvent::TransferUpdated(item));
                    }
                } else {
                    // 终态之后同任务可能再来 Active（重发新任务用新 id，旧 id 不会）；
                    // 移除登记让后续事件照常落位
                    last_active_idx.remove(&item.id);
                    out.push(FileEvent::TransferUpdated(item));
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// 一次传输启动请求的参数（冲突重试时原样重发）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileRequestArgs {
    /// `true` = 上传（`src` 是本地文件路径、`dst_dir` 是远端目录）；`false` = 下载。
    pub upload: bool,
    /// 上传的本地文件路径 / 下载的远端路径。
    pub src: String,
    /// 上传的远端目录 / 下载的本地目录。
    pub dst_dir: String,
}

/// 一个待确认的同名冲突。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileConflict {
    /// 队列键（自增；同步拒收没有传输记录，用它去重 / 定位）。
    pub key: u64,
    /// 失败占位记录的传输 ID（异步冲突才有；`None` = 同步拒收，无占位可清）。
    pub transfer_id: Option<u64>,
    /// 原请求参数（重试时携带对应 `ConflictPolicy` 重发）。
    pub args: FileRequestArgs,
    /// 展示用文件名。
    pub name: String,
    /// 冲突说明。
    pub detail: String,
}

/// 冲突与启动调用的乱序对账状态机。
///
/// 正常时序：启动 `Ok(id)` 先登记参数，之后的 `Failed(file.already_exists)`
/// 事件按 id 取到参数入队。乱序（终态事件早于启动返回）：事件先到、查不到
/// 参数 → 寄存；`Ok(id)` 返回时补登记并取回寄存的冲突入队。
#[derive(Debug, Default)]
pub(crate) struct ConflictIntake {
    next_key: u64,
    /// 已启动（`Ok` 返回）的请求参数。
    started: HashMap<u64, FileRequestArgs>,
    /// 乱序寄存：按 id 等待启动返回的冲突终态。
    orphan: HashMap<u64, (FileConflictKind, TransferItem)>,
}

/// 一次失败终态的分类结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FailedOutcome {
    /// 普通失败 / 自动重命名耗尽：按失败呈现，不弹框。
    Plain,
    /// 同名冲突且参数在手：直接入队。
    Ready(FileConflict),
    /// 同名冲突但启动调用还没返回（乱序）：已寄存，等 `on_started` 补齐。
    Orphaned,
}

impl ConflictIntake {
    /// 启动调用返回 `Ok(id)`：登记参数；该 id 的冲突终态若已乱序到达则一并返回。
    pub(crate) fn on_started(&mut self, id: u64, args: FileRequestArgs) -> Vec<FileConflict> {
        self.started.insert(id, args.clone());
        match self.orphan.remove(&id) {
            Some((kind, item)) => {
                let FileConflictKind::Conflict { detail } = kind else {
                    return Vec::new();
                };
                Vec::from([self.make_conflict(Some(id), args, &item, detail)])
            }
            None => Vec::new(),
        }
    }

    /// 传输终态是失败：给出分类结论（见 [`FailedOutcome`]）；普通失败返回 `None`。
    pub(crate) fn on_failed(&mut self, item: &TransferItem) -> Option<FailedOutcome> {
        let raw = item.error.as_deref().unwrap_or_default();
        let FileConflictKind::Conflict { detail } = classify_transfer_error(raw)? else {
            // 自动重命名耗尽：按普通失败呈现，不弹框
            return Some(FailedOutcome::Plain);
        };
        Some(match self.started.remove(&item.id) {
            Some(args) => {
                FailedOutcome::Ready(self.make_conflict(Some(item.id), args, item, detail))
            }
            None => {
                self.orphan.insert(
                    item.id,
                    (FileConflictKind::Conflict { detail }, item.clone()),
                );
                FailedOutcome::Orphaned
            }
        })
    }

    /// 把一次乱序 / 在手的失败终态转成入队材料。
    fn make_conflict(
        &mut self,
        transfer_id: Option<u64>,
        args: FileRequestArgs,
        item: &TransferItem,
        detail: String,
    ) -> FileConflict {
        self.next_key += 1;
        FileConflict {
            key: self.next_key,
            transfer_id,
            args,
            name: item.name.clone(),
            detail,
        }
    }

    /// 同步拒收（启动调用直接 `Err`，没有传输记录）：构造入队材料。
    pub(crate) fn build_sync_reject(
        &mut self,
        args: FileRequestArgs,
        name: &str,
        detail: String,
    ) -> FileConflict {
        self.next_key += 1;
        FileConflict {
            key: self.next_key,
            transfer_id: None,
            args,
            name: name.to_string(),
            detail,
        }
    }

    /// 会话切换 / 断开：全部状态重置（#38：不跨会话保留冲突队列）。
    pub(crate) fn reset(&mut self) {
        self.next_key = 0;
        self.started.clear();
        self.orphan.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rc_tools::file_transfer::{TransferDirection, TransferStatus};

    fn failed_item(id: u64, error: &str) -> TransferItem {
        TransferItem {
            id,
            name: "report.docx".to_string(),
            direction: TransferDirection::Upload,
            status: TransferStatus::Failed,
            total_bytes: 100,
            done_bytes: 0,
            from_path: "C:\\tmp\\report.docx".to_string(),
            to_path: "~/report.docx".to_string(),
            error: Some(error.to_string()),
        }
    }

    fn args() -> FileRequestArgs {
        FileRequestArgs {
            upload: true,
            src: "C:\\tmp\\report.docx".to_string(),
            dst_dir: "~".to_string(),
        }
    }

    // ---------- classify_conflict_text ----------

    #[test]
    fn conflict_prefix_is_matched_anchored_only() {
        // 锚定形态：前缀 + 结尾 / `:` / `：`
        assert_eq!(
            classify_conflict_text("file.already_exists"),
            Some(FileConflictKind::Conflict {
                detail: String::new()
            })
        );
        assert_eq!(
            classify_conflict_text("file.already_exists: 目标文件已存在: a.txt"),
            Some(FileConflictKind::Conflict {
                detail: "目标文件已存在: a.txt".to_string()
            })
        );
        assert_eq!(
            classify_conflict_text(" file.already_exists：目标文件已存在"),
            Some(FileConflictKind::Conflict {
                detail: "目标文件已存在".to_string()
            })
        );
        // 宽泛子串不匹配：前缀后跟的是别的字符（本地路径含前缀字样也不能误判）
        assert_eq!(classify_conflict_text("file.already_exists.txt"), None);
        assert_eq!(
            classify_conflict_text("C:\\file.already_exists\\x: 打不开"),
            None
        );
        assert_eq!(classify_conflict_text("磁盘已满"), None);
    }

    #[test]
    fn autorename_exhausted_is_plain_failure_not_conflict() {
        assert_eq!(
            classify_conflict_text("file.already_exists: 自动重命名尝试次数已达上限: log.txt"),
            Some(FileConflictKind::Exhausted)
        );
    }

    // ---------- classify_start_error ----------

    #[test]
    fn forbidden_is_structural_and_transfer_disabled_wins_over_conflict() {
        let conflict = ToolClientError::Failed {
            channel: 3,
            message: "file.already_exists: 目标文件已存在: a.txt".to_string(),
        };
        // 本机允许：冲突照常识别
        assert_eq!(
            classify_start_error(&conflict, true),
            Ok(FileConflictKind::Conflict {
                detail: "目标文件已存在: a.txt".to_string()
            })
        );
        // 本机未允许文件互传：权限严格优先，同样的错误也不弹冲突框
        assert!(classify_start_error(&conflict, false).is_err());

        let forbidden = ToolClientError::Forbidden {
            channel: 3,
            message: "远端未允许使用文件传输".to_string(),
        };
        assert!(classify_start_error(&forbidden, true).is_err());
        assert!(classify_start_error(&forbidden, false).is_err());

        let plain = ToolClientError::Failed {
            channel: 3,
            message: "磁盘已满".to_string(),
        };
        assert_eq!(
            classify_start_error(&plain, true),
            Err("磁盘已满".to_string())
        );
    }

    // ---------- coalesce_file_events ----------

    fn active(id: u64, done: u64) -> FileEvent {
        FileEvent::TransferUpdated(TransferItem {
            id,
            name: format!("f{id}"),
            direction: TransferDirection::Upload,
            status: TransferStatus::Active,
            total_bytes: 100,
            done_bytes: done,
            from_path: String::new(),
            to_path: String::new(),
            error: None,
        })
    }

    fn with_status(id: u64, status: TransferStatus) -> FileEvent {
        FileEvent::TransferUpdated(TransferItem {
            id,
            name: format!("f{id}"),
            direction: TransferDirection::Upload,
            status,
            total_bytes: 100,
            done_bytes: 100,
            from_path: String::new(),
            to_path: String::new(),
            error: None,
        })
    }

    fn ids(events: &[FileEvent]) -> Vec<String> {
        events
            .iter()
            .map(|ev| match ev {
                FileEvent::TransferUpdated(item) => {
                    format!("t{}:{:?}{}", item.id, item.status, item.done_bytes)
                }
                FileEvent::RemoteDir { path, .. } => format!("dir:{path}"),
                FileEvent::MkdirResult { .. } => "mkdir".to_string(),
                FileEvent::DeleteResult { .. } => "delete".to_string(),
                FileEvent::RenameResult { .. } => "rename".to_string(),
            })
            .collect()
    }

    #[test]
    fn coalesce_keeps_latest_active_per_id_and_all_terminals_in_order() {
        let events = vec![
            active(1, 10),
            active(2, 5),
            active(1, 40),
            with_status(1, TransferStatus::Done),
            active(1, 99), // 终态之后的同 id Active 照常保留（新登记）
            active(2, 60),
            with_status(2, TransferStatus::Failed),
        ];
        let out = coalesce_file_events(events);
        // 合并 = 留在该任务首个 Active 的位置、内容取最新快照（macOS 同款）；
        // 终态按到达顺序落位，不跨终态重排
        assert_eq!(
            ids(&out),
            [
                "t1:Active40",
                "t2:Active60",
                "t1:Done100",
                "t1:Active99",
                "t2:Failed100",
            ]
        );
    }

    #[test]
    fn coalesce_preserves_non_transfer_events_in_fifo_order() {
        let events = vec![
            FileEvent::RemoteDir {
                path: "~".to_string(),
                entries: Vec::new(),
                error: None,
            },
            active(7, 1),
            active(7, 2),
            FileEvent::MkdirResult {
                path: "~/a".to_string(),
                ok: true,
                error: None,
            },
            FileEvent::DeleteResult {
                path: "~/b".to_string(),
                ok: true,
                error: None,
            },
            FileEvent::RenameResult {
                path: "~/c".to_string(),
                new_path: Some("~/d".to_string()),
                ok: true,
                error: None,
            },
        ];
        let out = coalesce_file_events(events);
        assert_eq!(
            ids(&out),
            ["dir:~", "t7:Active2", "mkdir", "delete", "rename"]
        );
    }

    // ---------- ConflictIntake 乱序对账 ----------

    #[test]
    fn intake_resolves_in_order_and_out_of_order_failures() {
        let mut intake = ConflictIntake::default();

        // 正常时序：先 Ok 登记，再失败事件 → 直接出材料
        assert!(intake.on_started(11, args()).is_empty());
        match intake
            .on_failed(&failed_item(
                11,
                "file.already_exists: 目标文件已存在: report.docx",
            ))
            .expect("冲突")
        {
            FailedOutcome::Ready(conflict) => {
                assert_eq!(conflict.transfer_id, Some(11));
                assert_eq!(conflict.args.dst_dir, "~");
                assert_eq!(conflict.detail, "目标文件已存在: report.docx");
            }
            other => panic!("应直接出材料，实际 {other:?}"),
        }

        // 乱序时序：失败事件先到（查不到参数）→ 寄存；Ok 返回时补齐
        assert!(matches!(
            intake.on_failed(&failed_item(12, "file.already_exists")),
            Some(FailedOutcome::Orphaned)
        ));
        let resolved = intake.on_started(12, args());
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].transfer_id, Some(12));
        assert_eq!(resolved[0].name, "report.docx");

        // 普通失败：None（调用方只更新队列槽位）；耗尽才是 Some(Plain)
        assert!(intake.on_failed(&failed_item(13, "磁盘已满")).is_none());
    }

    #[test]
    fn intake_skips_exhausted_and_resets_with_session() {
        let mut intake = ConflictIntake::default();
        assert!(intake.on_started(21, args()).is_empty());
        // 耗尽：按普通失败呈现，不入队也不寄存
        assert!(matches!(
            intake.on_failed(&failed_item(
                21,
                "file.already_exists: 自动重命名尝试次数已达上限: log.txt"
            )),
            Some(FailedOutcome::Plain)
        ));

        // 乱序寄存后重置：状态清空，启动返回不再吐出旧会话的冲突
        intake
            .on_failed(&failed_item(22, "file.already_exists"))
            .expect("寄存");
        intake.reset();
        assert!(intake.on_started(22, args()).is_empty());
    }

    #[test]
    fn intake_builds_sync_reject_conflicts_with_unique_keys() {
        let mut intake = ConflictIntake::default();
        let c1 = intake.build_sync_reject(args(), "a.txt", "目标文件已存在: a.txt".into());
        let c2 = intake.build_sync_reject(args(), "b.txt", "目标文件已存在: b.txt".into());
        assert_ne!(c1.key, c2.key, "同步拒收没有传输 id，用队列键去重 / 定位");
        assert_eq!(c1.transfer_id, None);
        assert_eq!(c2.name, "b.txt");
    }
}
