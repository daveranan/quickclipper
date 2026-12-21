//! Windows recording sources, adapted from Big Share's desktop/sources.rs.
use base64::{engine::general_purpose::STANDARD, Engine};
use image::ImageEncoder;
use std::{mem::size_of, ptr::null_mut};
use windows_sys::core::BOOL;
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::*, Gdi::*},
    Storage::Xps::PrintWindow,
    System::Threading::GetCurrentProcessId,
    UI::{HiDpi::*, WindowsAndMessaging::*},
};

/// The longest side of a picture, in pixels.
const THUMB: u32 = 360;

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct Region {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

#[derive(serde::Serialize)]
pub struct Source {
    title: String,
    hwnd: usize,
    pid: u32,
    #[serde(flatten)]
    region: Region,
}

fn physical_pixels<T>(f: impl FnOnce() -> T) -> T {
    unsafe {
        let previous = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let result = f();
        SetThreadDpiAwarenessContext(previous);
        result
    }
}

pub fn sources() -> Vec<Source> {
    physical_pixels(|| {
        let mut list = windows();
        list.extend(screens());
        list
    })
}

pub fn valid_window(hwnd: usize, pid: u32) -> bool {
    let mut current = 0;
    unsafe { GetWindowThreadProcessId(hwnd as HWND, &mut current) };
    current != 0 && current == pid && shareable(hwnd as HWND, std::process::id())
}

pub fn preview(hwnd: usize, pid: u32, region: Region) -> Option<String> {
    physical_pixels(|| {
        if hwnd == 0 {
            let display = screens()
                .into_iter()
                .find(|s| s.region.x == region.x && s.region.y == region.y)?;
            screen_picture(display.region)
        } else if valid_window(hwnd, pid) {
            let window = hwnd as HWND;
            window_picture(window, client_region(window)?)
        } else {
            None
        }
    })
}

fn windows() -> Vec<Source> {
    unsafe extern "system" fn each(hwnd: HWND, found: LPARAM) -> BOOL {
        let found = unsafe { &mut *(found as *mut Vec<HWND>) };
        found.push(hwnd);
        1
    }
    let mut all: Vec<HWND> = Vec::new();
    unsafe { EnumWindows(Some(each), &mut all as *mut _ as LPARAM) };
    let me = unsafe { GetCurrentProcessId() };
    all.into_iter()
        .filter(|&hwnd| shareable(hwnd, me))
        .filter_map(|hwnd| {
            let region = client_region(hwnd)?;
            Some(Source {
                title: title(hwnd),
                hwnd: hwnd as usize,
                region,
                pid: {
                    let mut id = 0;
                    unsafe { GetWindowThreadProcessId(hwnd, &mut id) };
                    id
                },
            })
        })
        .collect()
}

/// Hit-test in front-to-back order. WindowFromPoint would return our own
/// input surface. DWM's frame includes the title bar but excludes resize padding.
pub fn window_at(at: POINT) -> Option<RECT> {
    struct Hit {
        at: POINT,
        rect: Option<RECT>,
    }
    unsafe extern "system" fn each(hwnd: HWND, arg: LPARAM) -> BOOL {
        let hit = &mut *(arg as *mut Hit);
        let mut rect = RECT::default();
        if hwnd == GetShellWindow()
            || GetWindowRect(hwnd, &mut rect) == 0
            || PtInRect(&rect, hit.at) == 0
            || !shareable(hwnd, GetCurrentProcessId())
        {
            return 1;
        }
        let mut frame = RECT::default();
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            (&mut frame as *mut RECT).cast(),
            size_of::<RECT>() as u32,
        ) == 0
        {
            rect = frame;
        }
        if PtInRect(&rect, hit.at) == 0 {
            return 1;
        }
        hit.rect = Some(rect);
        0
    }
    let mut hit = Hit { at, rect: None };
    unsafe {
        EnumWindows(Some(each), (&mut hit as *mut Hit) as LPARAM);
    }
    hit.rect
}

/// A top-level window someone would choose to share: shown, not minimised,
/// not a tool window or hidden by the shell, with a title and some size,
/// and not this app's own.
fn shareable(hwnd: HWND, me: u32) -> bool {
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == me
            || IsWindowVisible(hwnd) == 0
            || IsIconic(hwnd) != 0
            || GetWindowTextLengthW(hwnd) == 0
        {
            return false;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOOLWINDOW != 0 || ex & WS_EX_NOACTIVATE != 0 {
            return false;
        }
        if !GetWindow(hwnd, GW_OWNER).is_null() && ex & WS_EX_APPWINDOW == 0 {
            return false;
        }
        let mut cloaked = 0u32;
        let hidden = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            &mut cloaked as *mut u32 as *mut _,
            4,
        ) == 0
            && cloaked != 0;
        if hidden {
            return false;
        }
        true
    }
}

fn title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn client_region(hwnd: HWND) -> Option<Region> {
    let mut r = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut r) } == 0 {
        return None;
    }
    let mut origin = POINT { x: 0, y: 0 };
    unsafe { ClientToScreen(hwnd, &mut origin) };
    let (w, h) = ((r.right - r.left) as u32, (r.bottom - r.top) as u32);
    (w >= 64 && h >= 64).then_some(Region {
        x: origin.x,
        y: origin.y,
        width: w,
        height: h,
    })
}

fn screens() -> Vec<Source> {
    unsafe extern "system" fn each(monitor: HMONITOR, _: HDC, _: *mut RECT, found: LPARAM) -> BOOL {
        let found = unsafe { &mut *(found as *mut Vec<(RECT, bool)>) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
            found.push((info.rcMonitor, info.dwFlags & MONITORINFOF_PRIMARY != 0));
        }
        1
    }
    let mut found: Vec<(RECT, bool)> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            null_mut(),
            std::ptr::null(),
            Some(each),
            &mut found as *mut _ as LPARAM,
        )
    };
    // The primary screen first, then left to right.
    found.sort_by_key(|(r, primary)| (!primary, r.left, r.top));
    found
        .into_iter()
        .enumerate()
        .map(|(i, (r, _))| {
            let region = Region {
                x: r.left,
                y: r.top,
                width: (r.right - r.left) as u32,
                height: (r.bottom - r.top) as u32,
            };
            Source {
                title: format!("Screen {}", i + 1),
                hwnd: 0,
                region,
                pid: 0,
            }
        })
        .collect()
}

/// Draws into a bitmap `w` by `h` with `draw`, and shrinks the result.
fn picture(w: u32, h: u32, draw: impl FnOnce(HDC) -> bool) -> Option<String> {
    if w.checked_mul(h)? > 40_000_000 {
        return None;
    }
    unsafe {
        let screen = GetDC(null_mut());
        let dc = CreateCompatibleDC(screen);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(screen, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        let mut out = None;
        if !bitmap.is_null() && !bits.is_null() {
            let old = SelectObject(dc, bitmap);
            if draw(dc) {
                let bgra = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);
                out = shrink(bgra, w, h);
            }
            SelectObject(dc, old);
            DeleteObject(bitmap);
        }
        DeleteDC(dc);
        ReleaseDC(null_mut(), screen);
        out
    }
}

fn window_picture(hwnd: HWND, r: Region) -> Option<String> {
    // Drawn by the window itself, so other windows over it don't show.
    const PW_CLIENTONLY: u32 = 1;
    const PW_RENDERFULLCONTENT: u32 = 2;
    picture(r.width, r.height, |dc| unsafe {
        PrintWindow(hwnd, dc, PW_CLIENTONLY | PW_RENDERFULLCONTENT) != 0
    })
}

fn screen_picture(r: Region) -> Option<String> {
    picture(r.width, r.height, |dc| unsafe {
        let screen = GetDC(null_mut());
        let ok = BitBlt(
            dc,
            0,
            0,
            r.width as i32,
            r.height as i32,
            screen,
            r.x,
            r.y,
            SRCCOPY | CAPTUREBLT,
        ) != 0;
        ReleaseDC(null_mut(), screen);
        ok
    })
}

/// Shrinks BGRA rows to fit THUMB, averaging each block of pixels.
fn shrink(bgra: &[u8], w: u32, h: u32) -> Option<String> {
    let scale = (THUMB as f32 / w.max(h) as f32).min(1.);
    let (tw, th) = (
        ((w as f32 * scale).round() as u32).max(1),
        ((h as f32 * scale).round() as u32).max(1),
    );
    let mut pixels = Vec::with_capacity((3 * tw * th) as usize);
    for ty in 0..th {
        let (y0, y1) = (ty * h / th, ((ty + 1) * h / th).max(ty * h / th + 1));
        for tx in 0..tw {
            let (x0, x1) = (tx * w / tw, ((tx + 1) * w / tw).max(tx * w / tw + 1));
            let (mut b, mut g, mut r, mut n) = (0u32, 0u32, 0u32, 0u32);
            // Every second pixel each way is plenty for a small picture.
            for y in (y0..y1.min(h)).step_by(2) {
                for x in (x0..x1.min(w)).step_by(2) {
                    let i = ((y * w + x) * 4) as usize;
                    b += bgra[i] as u32;
                    g += bgra[i + 1] as u32;
                    r += bgra[i + 2] as u32;
                    n += 1;
                }
            }
            let n = n.max(1);
            pixels.extend([(r / n) as u8, (g / n) as u8, (b / n) as u8]);
        }
    }
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(&pixels, tw, th, image::ExtendedColorType::Rgb8)
        .ok()?;
    Some(format!("data:image/png;base64,{}", STANDARD.encode(bytes)))
}
