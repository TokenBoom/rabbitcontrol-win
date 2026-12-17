//! 更新说明安全 Markdown 解析与 Windows 原生 XAML 渲染模块（零 WebView、零 `unsafe`）。

mod parse;
mod url;
mod xaml;

pub(crate) use url::is_safe_https_url;
pub(crate) use xaml::{clear_update_notes, render_update_notes, MarkdownRenderCache};

#[cfg(test)]
mod tests;
