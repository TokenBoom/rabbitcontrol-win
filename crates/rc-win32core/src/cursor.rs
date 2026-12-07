//! 系统光标：此刻可不可见、图像是什么。被控端的两种鼠标模式都要它（core v0.2.16）：
//!
//! - **使用被控端鼠标**：采集后端把这张图像画进每一帧（`rc-capture-win::dxgi`）；
//! - **智能鼠标**：平台钩子把图像报给 core，core 在形状变了的时候推给控制端
//!   （`ClientPlatformHooks::poll_host_cursor_shape`）。
//!
//! 图像从光标自己的位图里读（`GetIconInfo`），不经 `DrawIconEx` 画到一张 DIB 上再取——那样
//! 透明处的颜色和 alpha 不一定保真。读出来的是**直通 alpha** 的 BGRA（行从上到下），没有乘过 alpha。
//!
//! 三种光标各自怎么读：
//!
//! - **带 alpha 的彩色光标**（现下的系统光标都是）：彩色位图是 32 位，alpha 在每像素第 4 字节；
//! - **老式的彩色光标**：彩色位图 32 位但 alpha 全是 0，透明与否在 AND 掩码里（1 = 透明）；
//! - **单色光标**：没有彩色位图，掩码是上下两块 1 位的平面（上 AND、下 XOR）：AND 1 / XOR 0
//!   透明，AND 0 / XOR 0 黑，AND 0 / XOR 1 白；AND 1 / XOR 1 是「反色」（在桌面颜色上取反），
//!   位图表示不了，按黑色算。
//!
//! 安全不变量：`GetObjectW` 给出的 DIB 段像素指针只在位图对象活着的时候有效，所以先逐行拷成
//! 自有数据（[`Plane`]）、再 `DeleteObject`，之后的解码不再碰裸指针；拷贝的行宽、行数都取自
//! `GetObjectW` 自己报的数。

#![allow(unsafe_code)] // GDI / User32 FFI 边界

use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP,
    BITMAPINFO, BITMAPINFOHEADER, DIBSECTION, DIB_RGB_COLORS, HBITMAP, HGDIOBJ, RGBQUAD,
};
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, DestroyCursor, GetCursorInfo, GetIconInfo, CURSORINFO, CURSOR_SHOWING,
    HCURSOR, ICONINFO,
};

/// 查询当前进程上下文的系统 DPI 缩放百分比（96 DPI 对应 100）。
pub fn system_dpi_scale_pct() -> u16 {
    // 仅调用无参数只读查询接口，返回 0 时回退默认 100%
    let dpi = unsafe { GetDpiForSystem() };
    if dpi == 0 {
        return 100;
    }
    ((dpi.saturating_mul(100) + 48) / 96).clamp(100, 800) as u16
}

/// 按远端与本机 DPI 缩放比调整光标位图与热点，防止高分屏光标跨端显示过大或过小。
pub fn scale_cursor_image(
    image: CursorImage,
    remote_scale_pct: u16,
    local_scale_pct: u16,
) -> CursorImage {
    if remote_scale_pct == 0 || local_scale_pct == 0 || remote_scale_pct == local_scale_pct {
        return image;
    }
    let expected = (image.width as usize)
        .checked_mul(image.height as usize)
        .and_then(|n| n.checked_mul(4));
    if expected != Some(image.bgra.len()) || image.width == 0 || image.height == 0 {
        return image;
    }
    let ratio = f64::from(local_scale_pct) / f64::from(remote_scale_pct);
    let dst_w = ((f64::from(image.width) * ratio).round() as i64).clamp(1, 512) as u32;
    let dst_h = ((f64::from(image.height) * ratio).round() as i64).clamp(1, 512) as u32;
    if dst_w == image.width && dst_h == image.height {
        return image;
    }
    let mut bgra = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
    for dy in 0..dst_h {
        let sy = ((u64::from(dy) * u64::from(image.height)) / u64::from(dst_h))
            .min(u64::from(image.height - 1)) as u32;
        for dx in 0..dst_w {
            let sx = ((u64::from(dx) * u64::from(image.width)) / u64::from(dst_w))
                .min(u64::from(image.width - 1)) as u32;
            let src_idx = ((sy * image.width + sx) * 4) as usize;
            let dst_idx = ((dy * dst_w + dx) * 4) as usize;
            bgra[dst_idx..dst_idx + 4].copy_from_slice(&image.bgra[src_idx..src_idx + 4]);
        }
    }
    let hx = ((f64::from(image.hotspot_x) * f64::from(dst_w) / f64::from(image.width)).round()
        as i32)
        .clamp(0, dst_w as i32 - 1);
    let hy = ((f64::from(image.hotspot_y) * f64::from(dst_h) / f64::from(image.height)).round()
        as i32)
        .clamp(0, dst_h as i32 - 1);
    CursorImage {
        width: dst_w,
        height: dst_h,
        hotspot_x: hx,
        hotspot_y: hy,
        bgra,
    }
}

/// 光标图像：BGRA8、直通 alpha，行从上到下紧密排列。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorImage {
    /// 宽（像素）。
    pub width: u32,
    /// 高（像素）。
    pub height: u32,
    /// 热点（像素，相对左上角）。
    pub hotspot_x: i32,
    /// 热点（像素，相对左上角）。
    pub hotspot_y: i32,
    /// 像素，长度 `width * height * 4`。
    pub bgra: Vec<u8>,
}

impl CursorImage {
    /// 形状标识：像素一样的图像永远得到同一个数（FNV-1a 64）。core 靠「标识没变就不推」
    /// 去重，所以它必须稳定——不能拿光标句柄当标识（应用重建光标时句柄会变，形状没变）。
    pub fn shape_id(&self) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        let mut feed = |bytes: &[u8]| {
            for &byte in bytes {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        feed(&self.width.to_le_bytes());
        feed(&self.height.to_le_bytes());
        feed(&self.hotspot_x.to_le_bytes());
        feed(&self.hotspot_y.to_le_bytes());
        feed(&self.bgra);
        hash
    }

    /// 包含缩放百分比的形状标识（对齐 macOS `fnv1a_cursor_shape_id`），避免相同像素但 DPI 缩放变化时被去重缓存吞掉。
    pub fn shape_id_with_scale(&self, scale_pct: u16) -> u64 {
        let mut hash = self.shape_id();
        for &byte in &scale_pct.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }
}

/// 此刻的系统光标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemCursor {
    /// 可见。
    pub visible: bool,
    /// 图像；不可见时、或者读不出来（个别应用的自定义光标）为 `None`。
    pub image: Option<CursorImage>,
}

/// 自己建的系统光标，用完销毁。控制端的「智能鼠标」拿它把远端推来的形状变成本地光标。
///
/// 句柄是内核对象，`SetCursor` / `DestroyCursor` 不挑线程，所以可以跨线程持有。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedCursor(HCURSOR);

// SAFETY: HCURSOR 是内核对象句柄，任何线程都能 SetCursor / DestroyCursor
unsafe impl Send for OwnedCursor {}
unsafe impl Sync for OwnedCursor {}

impl OwnedCursor {
    /// 由一张图像建光标。[`CursorImage::create_cursor`] 的别名式入口，读起来顺。
    pub fn new(image: &CursorImage) -> Option<Self> {
        image.create_cursor()
    }

    /// 光标句柄的原始值（交给 `SetCursor`；各 crate 用的 windows-rs 版本不同，不传类型只传数）。
    pub fn raw(&self) -> isize {
        self.0 .0 as isize
    }
}

impl Drop for OwnedCursor {
    fn drop(&mut self) {
        // 正被显示着的光标销不掉（系统会留着），不算错
        unsafe {
            let _ = DestroyCursor(self.0);
        }
    }
}

/// 一块自建的 DIB 段（32 位彩色或 1 位掩码，行从上到下），析构时 `DeleteObject`。
struct DibBitmap(HBITMAP);

impl DibBitmap {
    /// 建 `width × height`、`bits_per_pixel` 位的 DIB 段，把 `pixels`（行按 4 字节对齐）拷进去。
    fn create(width: usize, height: usize, bits_per_pixel: u16, pixels: &[u8]) -> Option<Self> {
        // 颜色表：1 位的位图要两张表项，BITMAPINFO 自带一张、再补一张
        let mut info = [0u8; std::mem::size_of::<BITMAPINFO>() + std::mem::size_of::<RGBQUAD>()];
        // SAFETY: info 是一块按 BITMAPINFO 布局的缓冲，长度不小于一个 BITMAPINFO
        let header = unsafe { &mut *(info.as_mut_ptr() as *mut BITMAPINFO) };
        header.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // 负数 = 行从上到下
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: bits_per_pixel,
            biCompression: 0, // BI_RGB
            ..Default::default()
        };
        let hdc = unsafe { CreateCompatibleDC(None) };
        if hdc.is_invalid() {
            return None;
        }
        let mut bits = std::ptr::null_mut();
        // SAFETY: info 是一块完整的 BITMAPINFO（外加一张表项），输出指针都是有效的
        let bitmap = unsafe { CreateDIBSection(hdc, header, DIB_RGB_COLORS, &mut bits, None, 0) };
        let _ = unsafe { DeleteDC(hdc) };
        let bitmap = bitmap.ok()?;
        if bits.is_null() {
            unsafe {
                let _ = DeleteObject(bitmap);
            }
            return None;
        }
        // SAFETY: DIB 段每行按 4 字节对齐，容量不小于调用方给的 `pixels`（行宽 × 行数）
        unsafe {
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u8, pixels.len());
        }
        Some(Self(bitmap))
    }

    fn handle(&self) -> HBITMAP {
        self.0
    }
}

impl Drop for DibBitmap {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.0);
        }
    }
}

impl CursorImage {
    /// 把这张图像做成系统光标（控制端显示远端形状用）。
    ///
    /// 系统的光标是「32 位彩色位图 + 1 位 AND 掩码」，掩码在完全透明的像素上置 1，彩色位图
    /// 原样放回去（这张图本来就从系统光标里读出来）。本模块的 [`current_cursor`] 读系统光标、
    /// 这里把它再变回光标，一来一回像素不变（见测试）。
    pub fn create_cursor(&self) -> Option<OwnedCursor> {
        let (width, height) = (self.width as usize, self.height as usize);
        if width == 0 || height == 0 || width > 512 || height > 512 {
            return None;
        }
        if self.bgra.len() != width * height * 4 {
            return None;
        }
        if !(0..width as i32).contains(&self.hotspot_x)
            || !(0..height as i32).contains(&self.hotspot_y)
        {
            return None;
        }
        let mask_row = width.div_ceil(32) * 4;
        let mut mask = vec![0u8; mask_row * height];
        for index in 0..width * height {
            if self.bgra[index * 4 + 3] == 0 {
                mask[(index / width) * mask_row + (index % width) / 8] |= 0x80 >> (index % 8);
            }
        }
        // 彩色位图原样写回去：这张图是从系统光标里读出来的（被控端 [`current_cursor`]），
        // 系统怎么存的就怎么放回去，不替它预乘 alpha——一来一回像素不变，远端光标长什么样、
        // 本地就是什么样
        let color = DibBitmap::create(width, height, 32, &self.bgra)?;
        let mask = DibBitmap::create(width, height, 1, &mask)?;
        let info = ICONINFO {
            fIcon: windows::Win32::Foundation::FALSE,
            xHotspot: self.hotspot_x as u32,
            yHotspot: self.hotspot_y as u32,
            hbmMask: mask.handle(),
            hbmColor: color.handle(),
        };
        // SAFETY: 两块位图都活着（出这个函数才释放），CreateIconIndirect 会自己拷一份
        let icon = unsafe { CreateIconIndirect(&info) }.ok()?;
        Some(OwnedCursor(HCURSOR(icon.0)))
    }
}

/// 读此刻的系统光标。锁屏 / 安全桌面上读不到，返回 `None`。
pub fn current_cursor() -> Option<SystemCursor> {
    let mut info = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetCursorInfo(&mut info) }.ok()?;
    let visible = info.flags.0 & CURSOR_SHOWING.0 != 0;
    let image = if visible {
        image_of(info.hCursor)
    } else {
        None
    };
    Some(SystemCursor { visible, image })
}

/// 读一个光标句柄的图像（测试里也拿系统光标的句柄进来）。
fn image_of(cursor: HCURSOR) -> Option<CursorImage> {
    if cursor.is_invalid() {
        return None;
    }
    let mut info = ICONINFO::default();
    unsafe { GetIconInfo(cursor, &mut info) }.ok()?;
    let image = read_image(&info);
    unsafe {
        if !info.hbmMask.is_invalid() {
            let _ = DeleteObject(info.hbmMask);
        }
        if !info.hbmColor.is_invalid() {
            let _ = DeleteObject(info.hbmColor);
        }
    }
    image
}

fn read_image(info: &ICONINFO) -> Option<CursorImage> {
    let hotspot = (info.xHotspot as i32, info.yHotspot as i32);
    let size = |plane: &Plane| (plane.width as u32, plane.height as u32);
    let mask = (unsafe { Plane::read(info.hbmMask) })?;
    if info.hbmColor.is_invalid() {
        let bgra = mask.mono_to_bgra()?;
        let (width, height) = size(&mask);
        return Some(CursorImage {
            width,
            height: height / 2,
            hotspot_x: hotspot.0,
            hotspot_y: hotspot.1,
            bgra,
        });
    }
    let color = unsafe { Plane::read(info.hbmColor) }?;
    if color.bits_per_pixel != 32 {
        return None;
    }
    let (width, height) = size(&color);
    let mut bgra = color.data.clone();
    // alpha 全是 0：老式的「彩色位图 + AND 掩码」，透明与否在掩码里
    if bgra.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0) && mask.bits_per_pixel == 1 {
        for row in 0..height.min(mask.height as u32) {
            for col in 0..width.min(mask.width as u32) {
                bgra[(row * width + col) as usize * 4 + 3] =
                    if mask.bit(row, col) { 0 } else { 255 };
            }
        }
    }
    Some(CursorImage {
        width,
        height,
        hotspot_x: hotspot.0,
        hotspot_y: hotspot.1,
        bgra,
    })
}

/// 一块位图的像素：自有拷贝，行从上到下。
struct Plane {
    width: usize,
    height: usize,
    bits_per_pixel: u32,
    /// 每行字节。
    stride: usize,
    data: Vec<u8>,
}

impl Plane {
    /// 读位图对象的像素。DIB 段直接拷像素指针；设备相关位图经 `GetDIBits` 转成同样的格式。
    unsafe fn read(bitmap: HBITMAP) -> Option<Self> {
        if bitmap.is_invalid() {
            return None;
        }
        let mut header = BITMAP::default();
        if GetObjectW(
            HGDIOBJ(bitmap.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some((&mut header as *mut BITMAP).cast()),
        ) == 0
        {
            return None;
        }
        let mut plane = Self {
            width: header.bmWidth.max(0) as usize,
            height: header.bmHeight.max(0) as usize,
            bits_per_pixel: u32::from(header.bmBitsPixel),
            stride: header.bmWidthBytes.max(0) as usize,
            data: Vec::new(),
        };
        if plane.width == 0 || plane.height == 0 || !matches!(plane.bits_per_pixel, 1 | 32) {
            return None;
        }
        if !header.bmBits.is_null() {
            // DIB 段：行宽就是它自己的，行可能从下往上存（biHeight > 0）
            let mut dib = DIBSECTION::default();
            let full = std::mem::size_of::<DIBSECTION>();
            let bottom_up = GetObjectW(
                HGDIOBJ(bitmap.0),
                full as i32,
                Some((&mut dib as *mut DIBSECTION).cast()),
            ) as usize
                == full
                && dib.dsBmih.biHeight > 0;
            let span = plane.stride.checked_mul(plane.height)?;
            plane.data = vec![0u8; span];
            for row in 0..plane.height {
                let stored = if bottom_up {
                    plane.height - 1 - row
                } else {
                    row
                };
                let source = std::slice::from_raw_parts(
                    (header.bmBits as *const u8).add(stored * plane.stride),
                    plane.stride,
                );
                plane.data[row * plane.stride..(row + 1) * plane.stride].copy_from_slice(source);
            }
            return Some(plane);
        }
        // 设备相关位图：按原位深、自上而下转出来（biHeight 取负）。转出来的是 DIB，每行按
        // 4 字节对齐——和位图对象自报的行宽（按字对齐）不是一回事，缓冲要按前者分配
        plane.stride = (plane.width * plane.bits_per_pixel as usize).div_ceil(32) * 4;
        let span = plane.stride.checked_mul(plane.height)?;
        let hdc = CreateCompatibleDC(None);
        if hdc.is_invalid() {
            return None;
        }
        // 1 位的位图要两张颜色表项：BITMAPINFO 自带一张，再补一张
        let mut info = [0u8; std::mem::size_of::<BITMAPINFO>() + std::mem::size_of::<RGBQUAD>()];
        // SAFETY: info 是一块按 BITMAPINFO 布局的缓冲，长度不小于一个 BITMAPINFO
        let header = unsafe { &mut *(info.as_mut_ptr() as *mut BITMAPINFO) };
        header.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: plane.width as i32,
            biHeight: -(plane.height as i32),
            biPlanes: 1,
            biBitCount: plane.bits_per_pixel as u16,
            biCompression: 0, // BI_RGB
            ..Default::default()
        };
        plane.data = vec![0u8; span];
        let copied = GetDIBits(
            hdc,
            bitmap,
            0,
            plane.height as u32,
            Some(plane.data.as_mut_ptr().cast()),
            header,
            DIB_RGB_COLORS,
        );
        let _ = DeleteDC(hdc);
        (copied as usize == plane.height).then_some(plane)
    }

    /// 1 位平面里 `(row, col)` 那一位（高位在前）。
    fn bit(&self, row: u32, col: u32) -> bool {
        let line = row as usize * self.stride;
        self.data
            .get(line + col as usize / 8)
            .is_some_and(|&byte| byte & (0x80 >> (col % 8)) != 0)
    }

    /// 单色光标的掩码（上 AND、下 XOR 两块 1 位平面）转 BGRA。
    fn mono_to_bgra(&self) -> Option<Vec<u8>> {
        if self.bits_per_pixel != 1 || !self.height.is_multiple_of(2) {
            return None;
        }
        let height = self.height / 2;
        let width = self.width;
        let mut bgra = vec![0u8; width * height * 4];
        for row in 0..height {
            for col in 0..width {
                let pixel = &mut bgra[(row * width + col) * 4..(row * width + col) * 4 + 4];
                match (
                    self.bit(row as u32, col as u32),
                    self.bit((row + height) as u32, col as u32),
                ) {
                    (true, false) => pixel.copy_from_slice(&[0, 0, 0, 0]),
                    // 反色：位图表示不了，按黑色算
                    (true, true) | (false, false) => pixel.copy_from_slice(&[0, 0, 0, 255]),
                    (false, true) => pixel.copy_from_slice(&[255, 255, 255, 255]),
                }
            }
        }
        Some(bgra)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateCursor, DestroyCursor, LoadCursorW, IDC_ARROW, IDC_CROSS,
    };

    fn system(name: &str, id: PCWSTR) -> CursorImage {
        let cursor = unsafe { LoadCursorW(None, id) }.expect(name);
        image_of(cursor).unwrap_or_else(|| panic!("{name} 读出图像"))
    }

    #[test]
    fn system_arrow_is_read_as_a_straight_alpha_image() {
        let first = system("系统箭头光标", IDC_ARROW);
        assert!(first.width > 0 && first.height > 0);
        assert!(first.width <= 512 && first.height <= 512);
        assert_eq!(first.bgra.len(), (first.width * first.height * 4) as usize);
        assert!(
            first.hotspot_x >= 0
                && first.hotspot_y >= 0
                && first.hotspot_x < first.width as i32
                && first.hotspot_y < first.height as i32,
            "热点 {:?}",
            (first.hotspot_x, first.hotspot_y)
        );
        // 箭头有透明处也有不透明处；透明处的 alpha 是 0
        let alphas: Vec<u8> = first.bgra.as_chunks::<4>().0.iter().map(|p| p[3]).collect();
        assert!(alphas.contains(&0), "箭头该有透明像素");
        // Windows 自带的光标把不透明像素的 alpha 写成 254，不是 255
        assert!(alphas.iter().any(|&a| a >= 250), "箭头该有不透明像素");
        // 同一个光标读两次：像素和形状标识都一样；十字光标是另一个形状
        assert_eq!(system("系统箭头光标", IDC_ARROW), first);
        assert_eq!(
            first.shape_id(),
            system("系统箭头光标", IDC_ARROW).shape_id()
        );
        assert_ne!(system("十字光标", IDC_CROSS).shape_id(), first.shape_id());
    }

    #[test]
    fn monochrome_cursor_planes_become_alpha() {
        // 16×16 的单色光标，每行都一样（行序不影响断言）。一行的两个字节：AND 是 0F F0、
        // XOR 是 FF 00，于是左起 0–3 是白（AND 0 / XOR 1）、4–7 反色（1 / 1，按黑色算）、
        // 8–11 透明（1 / 0）、12–15 黑（0 / 0）
        let mut and = [0u8; 32];
        let mut xor = [0u8; 32];
        for row in 0..16 {
            and[row * 2..row * 2 + 2].copy_from_slice(&[0x0F, 0xF0]);
            xor[row * 2..row * 2 + 2].copy_from_slice(&[0xFF, 0x00]);
        }
        let cursor =
            unsafe { CreateCursor(None, 0, 0, 16, 16, and.as_ptr().cast(), xor.as_ptr().cast()) }
                .expect("建单色光标");
        let image = image_of(cursor).expect("单色光标读出图像");
        unsafe {
            let _ = DestroyCursor(cursor);
        }
        assert_eq!((image.width, image.height), (16, 16));
        let pixel = |x: usize, y: usize| -> [u8; 4] {
            let at = (y * 16 + x) * 4;
            image.bgra[at..at + 4].try_into().unwrap()
        };
        for y in [0usize, 15] {
            assert_eq!(pixel(0, y), [255, 255, 255, 255], "第 {y} 行：白");
            assert_eq!(pixel(5, y), [0, 0, 0, 255], "第 {y} 行：反色按黑");
            assert_eq!(pixel(9, y), [0, 0, 0, 0], "第 {y} 行：透明");
            assert_eq!(pixel(14, y), [0, 0, 0, 255], "第 {y} 行：黑");
        }
    }

    #[test]
    fn shape_id_changes_with_pixels_and_hotspot() {
        let base = CursorImage {
            width: 2,
            height: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            bgra: vec![1, 2, 3, 4, 5, 6, 7, 8],
        };
        assert_eq!(base.shape_id(), base.clone().shape_id());
        let moved = CursorImage {
            hotspot_x: 1,
            ..base.clone()
        };
        assert_ne!(base.shape_id(), moved.shape_id(), "热点不同就是不同的形状");
        let recolored = CursorImage {
            bgra: vec![1, 2, 3, 4, 5, 6, 7, 9],
            ..base.clone()
        };
        assert_ne!(base.shape_id(), recolored.shape_id());
    }

    #[test]
    fn an_image_becomes_a_cursor_and_comes_back_the_same() {
        // 4×2：透明 / 半透明的红 / 不透明的蓝 / 不透明的白；第二行全黑
        let image = CursorImage {
            width: 4,
            height: 2,
            hotspot_x: 1,
            hotspot_y: 1,
            bgra: vec![
                0, 0, 0, 0, 0, 0, 255, 128, 255, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255, 0, 0,
                0, 255, 0, 0, 0, 255, 0, 0, 0, 255,
            ],
        };
        let cursor = image.create_cursor().expect("建光标");
        let back = image_of(HCURSOR(cursor.raw() as _)).expect("读回");
        assert_eq!(
            (back.width, back.height, back.hotspot_x, back.hotspot_y),
            (4, 2, 1, 1)
        );
        assert_eq!(back.bgra, image.bgra, "像素原样写回去、原样读出来");
    }

    #[test]
    fn a_broken_image_makes_no_cursor() {
        let broken = CursorImage {
            width: 4,
            height: 4,
            hotspot_x: 0,
            hotspot_y: 0,
            bgra: vec![0; 8],
        };
        assert!(broken.create_cursor().is_none(), "像素长度不对");
        let broken = CursorImage {
            hotspot_x: 9,
            bgra: vec![0; 64],
            ..broken
        };
        assert!(broken.create_cursor().is_none(), "热点在图外");
    }

    #[test]
    fn the_current_cursor_reads_or_reports_none_but_never_panics() {
        // 锁屏 / 无桌面时 `current_cursor` 允许返回 `None`，但不能出事
        let _ = current_cursor();
    }

    #[test]
    fn scale_cursor_image_adjusts_dimensions_and_hotspot() {
        let src = CursorImage {
            width: 4,
            height: 4,
            hotspot_x: 2,
            hotspot_y: 2,
            bgra: vec![255; 4 * 4 * 4],
        };
        let half = scale_cursor_image(src.clone(), 200, 100);
        assert_eq!(
            (half.width, half.height, half.hotspot_x, half.hotspot_y),
            (2, 2, 1, 1)
        );
        assert_eq!(half.bgra.len(), 2 * 2 * 4);
        let unchanged = scale_cursor_image(src.clone(), 0, 100);
        assert_eq!(unchanged, src);
        assert!(system_dpi_scale_pct() >= 100);
        assert_ne!(
            src.shape_id_with_scale(100),
            src.shape_id_with_scale(200),
            "相同像素不同 DPI 缩放比例必须产出不同的 shape_id"
        );
    }
}
