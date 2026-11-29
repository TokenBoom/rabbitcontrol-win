//! 主窗口的动效。
//!
//! 每段动效都是 `view.xaml` 根部资源里一段**写死目标**的 Storyboard，名字是「元素名 + In」
//! （页面、设置面板、横幅的入场），另有 `ModalIn`（模态框）、`ToastIn` / `ToastOut`（轻提示）。
//! 这里只管什么时候播。每个目标各写一段，读起来直观，也不用担心一段动效同时被指到两个地方。
//!
//! **只做入场，不做出场。** 出场要把「隐藏」推迟到动画结束，期间界面状态可能已经变了
//! （关掉一个弹窗立刻又打开另一个），得靠代次去防串；而瞬时收起本身并不难看。轻提示是
//! 例外——它是唯一会自己消失的东西：淡出期间再来一条新的就重新落下（`Chrome::toast_fading`）。
//!
//! 动效是锦上添花：播不出来（找不到动效）只记一行日志，不打断调用方。

use windows::core::{Interface, Result};
use windows::UI::Xaml::Media::Animation::{Storyboard, Timeline};

use super::{App, Event};

impl App {
    /// 入场：淡入 + 轻轻上移。`target` 是元素名，动效叫 `<target>In`。
    pub(crate) fn play_enter(&self, target: &str) {
        self.play_named(&format!("{target}In"));
    }

    /// 播一段写死目标的动效。返回有没有真的播出去。
    pub(super) fn play_named(&self, storyboard_name: &str) -> bool {
        let Some(storyboard) = self.find_opt::<Storyboard>(storyboard_name) else {
            return false;
        };
        if let Err(err) = storyboard.Begin() {
            tracing::debug!("[motion] {storyboard_name} 播放失败：{err}");
            return false;
        }
        true
    }

    /// 轻提示淡出完成后的收尾（`ToastOut` 的完成事件，在 `wire_motion` 里注册一次）。
    pub(crate) fn on_toast_faded(&mut self) -> Result<()> {
        // 淡出期间又来了一条新的提示：不收
        if std::mem::take(&mut self.chrome.toast_fading) {
            self.set_visible("Toast", false)?;
        }
        Ok(())
    }

    /// 动效相关的接线：轻提示淡出完成的回调。
    pub(crate) fn wire_motion(&self) -> Result<()> {
        use windows::core::IInspectable;
        use windows::Foundation::EventHandler;

        // 完成事件在基类 Timeline 上（0.37 投影不把基类方法挂到派生类型上）
        if let Some(storyboard) = self.find_opt::<Storyboard>("ToastOut") {
            let timeline: Timeline = storyboard.cast()?;
            let sender = self.sender();
            timeline.Completed(EventHandler::<IInspectable>::new(move |_, _| {
                sender.send(Event::ToastFaded);
                Ok(())
            }))?;
        }
        Ok(())
    }

    /// 让一个控件进入它模板里的某个视觉状态（走查用：悬停、按下这些状态没法靠投递鼠标消息触发）。
    #[cfg(debug_assertions)]
    pub(crate) fn preview_state(
        control: &windows::UI::Xaml::Controls::Control,
        state: &str,
        transitions: bool,
    ) -> bool {
        windows::UI::Xaml::VisualStateManager::GoToState(
            control,
            windows::core::HSTRING::from(state),
            transitions,
        )
        .unwrap_or(false)
    }
}
