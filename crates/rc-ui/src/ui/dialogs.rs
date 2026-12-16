//! Win32 通用对话框（文件选择；模态自跑消息循环，UI 线程直调安全）。

#![allow(unsafe_code)] // Win32 对话框 FFI

use windows::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OPENFILENAMEW,
};

/// 单选文件对话框；取消返回 `None`。
pub fn pick_file() -> Option<String> {
    pick_file_with_filter("所有文件 (*.*)\0*.*\0\0")
}

/// 单选隐私屏保图片对话框（仅放行 PNG / JPEG / WebP）；取消返回 `None`。
pub fn pick_image_file() -> Option<String> {
    pick_file_with_filter("图片文件 (*.png;*.jpg;*.jpeg;*.webp)\0*.png;*.jpg;*.jpeg;*.webp\0\0")
}

fn pick_file_with_filter(filter_spec: &str) -> Option<String> {
    let mut buf = [0u16; 1024];
    // 过滤器为 NUL 分隔的双 NUL 结尾串，手工构造（HSTRING 不支持内嵌 NUL）
    let mut filter: Vec<u16> = filter_spec.encode_utf16().collect();
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: windows::Win32::Foundation::HWND::default(),
        lpstrFilter: windows::core::PCWSTR(filter.as_mut_ptr()),
        lpstrFile: windows::core::PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        Flags: OFN_FILEMUSTEXIST | OFN_HIDEREADONLY,
        ..Default::default()
    };
    unsafe {
        if GetOpenFileNameW(&mut ofn).as_bool() {
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            Some(String::from_utf16_lossy(&buf[..end]))
        } else {
            None
        }
    }
}

/// 选择本地文件夹对话框；取消返回 `None`。
pub fn pick_folder() -> Option<String> {
    use windows58::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
    use windows58::Win32::UI::Shell::{
        FileOpenDialog, IFileOpenDialog, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
    };

    let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::SingleThreaded).ok();
    unsafe {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL).ok()?;
        let opts = dialog.GetOptions().ok()?;
        dialog
            .SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
            .ok()?;
        if dialog.Show(None).is_err() {
            return None;
        }
        let item = dialog.GetResult().ok()?;
        let path_pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path_str = path_pwstr.to_string().ok();
        CoTaskMemFree(Some(path_pwstr.0.cast()));
        path_str.filter(|s| !s.trim().is_empty())
    }
}
