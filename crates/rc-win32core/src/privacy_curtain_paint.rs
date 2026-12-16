//! 物理防窥隐私幕布 GDI 绘制子模块（FFI 边界模块）。
//!
//! 安全性：`unsafe` 仅限 Win32 GDI 绘制与字体句柄创建/释放调用点；所有画刷与字体均在
//! 本函数返回前配对 `SelectObject` 还原并 `DeleteObject` 释放，像素指针读取严格校验字节长度边界。

#![allow(unsafe_code)]

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, FillRect, SelectObject, SetBkMode,
    SetBrushOrgEx, SetStretchBltMode, SetTextColor, StretchDIBits, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER,
    DT_NOPREFIX, DT_VCENTER, DT_WORDBREAK, FF_DONTCARE, FW_NORMAL, FW_SEMIBOLD, HALFTONE, HDC,
    OUT_DEFAULT_PRECIS, PROOF_QUALITY, SRCCOPY, TRANSPARENT,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;

use crate::privacy_curtain_visual::{
    compute_contain_rect, CurtainVisual, CURTAIN_SUBTITLE, GRADIENT_TILE_SIZE,
};

fn wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 在 `WM_PAINT` 的有效 `HDC` 上绘制黑屏、渐变底色、自定义等比居中图片或双行 DPI 自适应文案。
pub(crate) unsafe fn paint_curtain_surface(
    hwnd: HWND,
    hdc: HDC,
    client: RECT,
    visual_opt: Option<&CurtainVisual>,
) {
    let width = (client.right - client.left).max(0);
    let height = (client.bottom - client.top).max(0);
    if width == 0 || height == 0 {
        return;
    }

    let Some(visual) = visual_opt else {
        let brush = CreateSolidBrush(COLORREF(0));
        if !brush.is_invalid() {
            let _ = FillRect(hdc, &client, brush);
            let _ = DeleteObject(brush);
        }
        return;
    };

    if visual.mode == "black" {
        let brush = CreateSolidBrush(COLORREF(0));
        if !brush.is_invalid() {
            let _ = FillRect(hdc, &client, brush);
            let _ = DeleteObject(brush);
        }
        return;
    }

    // 1. 铺满 135° 渐变背景（黑边或预设文字均共享同一平滑底色）。
    let grad_bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: GRADIENT_TILE_SIZE,
            biHeight: -GRADIENT_TILE_SIZE,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let _ = SetStretchBltMode(hdc, HALFTONE);
    let mut old_org = POINT::default();
    let _ = SetBrushOrgEx(hdc, 0, 0, Some(&mut old_org));
    let _ = StretchDIBits(
        hdc,
        client.left,
        client.top,
        width,
        height,
        0,
        0,
        GRADIENT_TILE_SIZE,
        GRADIENT_TILE_SIZE,
        Some(visual.gradient_bgra.as_ptr().cast()),
        &grad_bmi,
        DIB_RGB_COLORS,
        SRCCOPY,
    );

    // 2. 自定义图片：按屏幕宽高比等比完整居中绘制（绝不拉伸变形）。
    if let Some(img) = visual.custom_pbgra.as_ref() {
        let (img_w, img_h, pbgra) = &**img;
        let expected_bytes = (*img_w as usize)
            .checked_mul(*img_h as usize)
            .and_then(|px| px.checked_mul(4));
        if expected_bytes.is_some_and(|need| pbgra.len() >= need) {
            if let Some((dx, dy, dw, dh)) = compute_contain_rect(width, height, *img_w, *img_h) {
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: *img_w as i32,
                        biHeight: -(*img_h as i32),
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let _ = StretchDIBits(
                    hdc,
                    client.left + dx,
                    client.top + dy,
                    dw,
                    dh,
                    0,
                    0,
                    *img_w as i32,
                    *img_h as i32,
                    Some(pbgra.as_ptr().cast()),
                    &bmi,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                );
                return;
            }
        }
    }

    // 3. 内置预设两行居中提示文案（按当前物理屏 DPI 等比缩放字号）。
    if visual.spec.title.is_empty() {
        return;
    }
    let dpi = GetDpiForWindow(hwnd).max(96) as i32;
    let title_px = -((28 * dpi) / 96).clamp(20, 64);
    let sub_px = -((18 * dpi) / 96).clamp(14, 42);
    let font_name = wide_null("Microsoft YaHei UI");
    let _ = SetBkMode(hdc, TRANSPARENT);

    let pad_x = ((48 * dpi) / 96).min(width / 8);
    let center_y = client.top + height / 2;
    let line_h = (42 * dpi) / 96;
    let sub_h = (32 * dpi) / 96;
    let gap = (8 * dpi) / 96;

    // 主标题
    let title_font = CreateFontW(
        title_px,
        0,
        0,
        0,
        FW_SEMIBOLD.0 as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET.0 as u32,
        OUT_DEFAULT_PRECIS.0 as u32,
        CLIP_DEFAULT_PRECIS.0 as u32,
        PROOF_QUALITY.0 as u32,
        DEFAULT_PITCH.0 as u32 | FF_DONTCARE.0 as u32,
        PCWSTR(font_name.as_ptr()),
    );
    let old_font = if !title_font.is_invalid() {
        Some(SelectObject(hdc, title_font))
    } else {
        None
    };
    let _ = SetTextColor(hdc, COLORREF(0x00FF_FFFF));
    let mut title_w: Vec<u16> = visual.spec.title.encode_utf16().collect();
    let mut title_rect = RECT {
        left: client.left + pad_x,
        top: center_y - line_h - gap / 2,
        right: client.right - pad_x,
        bottom: center_y - gap / 2,
    };
    let _ = DrawTextW(
        hdc,
        &mut title_w,
        &mut title_rect,
        DT_CENTER | DT_VCENTER | DT_WORDBREAK | DT_NOPREFIX,
    );
    if let Some(prev) = old_font {
        let _ = SelectObject(hdc, prev);
    }
    if !title_font.is_invalid() {
        let _ = DeleteObject(title_font);
    }

    // 副标题
    let sub_font = CreateFontW(
        sub_px,
        0,
        0,
        0,
        FW_NORMAL.0 as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET.0 as u32,
        OUT_DEFAULT_PRECIS.0 as u32,
        CLIP_DEFAULT_PRECIS.0 as u32,
        PROOF_QUALITY.0 as u32,
        DEFAULT_PITCH.0 as u32 | FF_DONTCARE.0 as u32,
        PCWSTR(font_name.as_ptr()),
    );
    let old_sub = if !sub_font.is_invalid() {
        Some(SelectObject(hdc, sub_font))
    } else {
        None
    };
    let _ = SetTextColor(hdc, COLORREF(0x00D8_DCE6));
    let mut sub_w: Vec<u16> = CURTAIN_SUBTITLE.encode_utf16().collect();
    let mut sub_rect = RECT {
        left: client.left + pad_x,
        top: center_y + gap / 2,
        right: client.right - pad_x,
        bottom: center_y + gap / 2 + sub_h * 2,
    };
    let _ = DrawTextW(
        hdc,
        &mut sub_w,
        &mut sub_rect,
        DT_CENTER | DT_WORDBREAK | DT_NOPREFIX,
    );
    if let Some(prev) = old_sub {
        let _ = SelectObject(hdc, prev);
    }
    if !sub_font.is_invalid() {
        let _ = DeleteObject(sub_font);
    }
}
