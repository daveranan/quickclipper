//! Drag-to-record area adapted from Big Share's desktop/picker.rs.
use super::RecordingRegion;
use std::mem::size_of;
use std::{
    cell::Cell,
    ptr::{null, null_mut},
};
use windows_sys::{
    w,
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
};

const COLOR_KEY: u32 = 0x03_02_01;
fn register_class(name: *const u16, proc: WNDPROC, background: HBRUSH) -> Result<(), u32> {
    unsafe {
        let class = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: proc,
            hInstance: GetModuleHandleW(std::ptr::null()),
            lpszClassName: name,
            hCursor: LoadCursorW(null_mut(), IDC_CROSS),
            hbrBackground: background,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            let code = GetLastError();
            if code != ERROR_CLASS_ALREADY_EXISTS {
                return Err(code);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
struct Picker {
    start: POINT,
    rect: RECT,
    monitor: RECT,
    dragging: bool,
    accepted: bool,
    outline: HWND,
}

fn monitor(at: POINT, mode: MONITOR_FROM_FLAGS) -> Option<RECT> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    (unsafe { GetMonitorInfoW(MonitorFromPoint(at, mode), &mut info) } != 0)
        .then_some(info.rcMonitor)
}

fn layout(p: &mut Picker, at: POINT) {
    let m = p.monitor;
    let x = at.x.clamp(m.left, m.right - 1);
    let y = at.y.clamp(m.top, m.bottom - 1);
    p.rect = RECT {
        left: x.min(p.start.x),
        top: y.min(p.start.y),
        right: x.max(p.start.x) + 1,
        bottom: y.max(p.start.y) + 1,
    };
}

fn valid_area(rect: RECT) -> bool {
    rect.right - rect.left >= 8 && rect.bottom - rect.top >= 8
}

fn show_outline(p: Picker) {
    let r = p.rect;
    unsafe {
        SetWindowPos(
            p.outline,
            HWND_TOPMOST,
            r.left,
            r.top,
            (r.right - r.left).max(1),
            (r.bottom - r.top).max(1),
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        InvalidateRect(p.outline, null(), 0);
    }
}

unsafe extern "system" fn outline_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg != WM_PAINT {
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(hwnd, &mut ps);
        let mut r = RECT::default();
        GetClientRect(hwnd, &mut r);
        let brush = GetStockObject(DC_BRUSH);
        SetDCBrushColor(dc, COLOR_KEY);
        FillRect(dc, &r, brush);
        SetDCBrushColor(dc, 0xfa_d2_5a);
        FrameRect(dc, &r, brush);
        SetBkColor(dc, 0x26_20_19);
        SetTextColor(dc, 0xf8_f4_f0);
        let hint: Vec<u16> = format!(
            " {} x {}   |   Release to record   |   Esc to cancel ",
            r.right & !1,
            r.bottom & !1
        )
        .encode_utf16()
        .collect();
        TextOutW(dc, 6, 6, hint.as_ptr(), hint.len() as i32);
        EndPaint(hwnd, &ps);
        0
    }
}

unsafe extern "system" fn picker_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                (*(lp as *const CREATESTRUCTW)).lpCreateParams as isize,
            );
        }
        let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Cell<Picker>;
        let Some(state) = state.as_ref() else {
            return DefWindowProcW(hwnd, msg, wp, lp);
        };
        let mut p = state.get();
        if (msg == WM_KEYDOWN && wp == VK_ESCAPE as usize)
            || msg == WM_RBUTTONDOWN
            || (msg == WM_CAPTURECHANGED && p.dragging)
            || msg == WM_CANCELMODE
        {
            p.dragging = false;
            state.set(p);
            DestroyWindow(hwnd);
            return 0;
        }
        if !matches!(msg, WM_LBUTTONDOWN | WM_MOUSEMOVE | WM_LBUTTONUP) {
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        // Use the event position. The live cursor may already have moved by mouse-up.
        let mut at = POINT {
            x: lp as i16 as i32,
            y: (lp >> 16) as i16 as i32,
        };
        ClientToScreen(hwnd, &mut at);
        if msg == WM_LBUTTONDOWN {
            let Some(bounds) = monitor(at, MONITOR_DEFAULTTONEAREST) else {
                return 0;
            };
            p.start = at;
            p.monitor = bounds;
            p.dragging = true;
            SetCapture(hwnd);
        } else if !p.dragging {
            return 0;
        }
        layout(&mut p, at);
        if msg == WM_LBUTTONUP {
            p.dragging = false;
            p.accepted = valid_area(p.rect);
            state.set(p);
            ReleaseCapture();
            DestroyWindow(hwnd);
        } else {
            state.set(p);
            show_outline(p);
        }
        0
    }
}

pub fn select() -> Option<RecordingRegion> {
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let name = w!("QuickClipperPick");
        let outline_class = w!("QuickClipperOutline");
        register_class(name, Some(picker_proc), GetStockObject(WHITE_BRUSH)).ok()?;
        register_class(outline_class, Some(outline_proc), null_mut()).ok()?;
        let state = Cell::new(Picker::default());
        let style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED;
        let instance = GetModuleHandleW(null());
        let title = w!("Select recording area");
        let hwnd = CreateWindowExW(
            style,
            name,
            title,
            WS_POPUP,
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
            null_mut(),
            null_mut(),
            instance,
            std::ptr::addr_of!(state).cast(),
        );
        if hwnd.is_null() {
            return None;
        }
        let outline = CreateWindowExW(
            style | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
            outline_class,
            w!(""),
            WS_POPUP,
            0,
            0,
            0,
            0,
            hwnd,
            null_mut(),
            instance,
            null(),
        );
        if outline.is_null()
            || SetLayeredWindowAttributes(outline, COLOR_KEY, 255, LWA_COLORKEY) == 0
            || SetLayeredWindowAttributes(hwnd, 0, 44, LWA_ALPHA) == 0
        {
            DestroyWindow(hwnd);
            return None;
        }
        state.set(Picker {
            outline,
            ..state.get()
        });
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        SetFocus(hwnd);
        let mut msg = MSG::default();
        while IsWindow(hwnd) != 0 && GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if IsWindow(hwnd) != 0 {
            DestroyWindow(hwnd);
        }
        let p = state.get();
        p.accepted.then(|| RecordingRegion {
            x: p.rect.left,
            y: p.rect.top,
            width: (p.rect.right - p.rect.left) as u32,
            height: (p.rect.bottom - p.rect.top) as u32,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "Opens and dismisses the native Windows area picker"]
    fn native_picker_cancels_or_accepts_on_release() {
        use std::{
            sync::mpsc,
            thread,
            time::{Duration, Instant},
        };

        fn drive<T: Send + 'static>(
            class: &str,
            msg: u32,
            key: usize,
            f: impl FnOnce() -> T + Send + 'static,
        ) -> T {
            let class: Vec<u16> = class.encode_utf16().chain([0]).collect();
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let _ = tx.send(f());
            });
            let deadline = Instant::now() + Duration::from_secs(6);
            loop {
                let mut win = null_mut();
                unsafe {
                    loop {
                        win = FindWindowExW(null_mut(), win, class.as_ptr(), null());
                        if win.is_null() {
                            break;
                        }
                        let mut pid = 0;
                        GetWindowThreadProcessId(win, &mut pid);
                        if pid == std::process::id() && IsWindowVisible(win) != 0 {
                            if msg == WM_LBUTTONUP {
                                PostMessageW(win, WM_LBUTTONDOWN, 0, (40 << 16) | 40);
                            }
                            PostMessageW(win, msg, key, (220 << 16) | 360);
                            return rx.recv_timeout(Duration::from_secs(5)).unwrap();
                        }
                    }
                }
                assert!(Instant::now() < deadline, "picker window did not open");
                thread::sleep(Duration::from_millis(10));
            }
        }
        const PICKER: &str = "QuickClipperPick";
        assert!(drive(PICKER, WM_KEYDOWN, VK_ESCAPE as usize, select).is_none());
        let region = drive(PICKER, WM_LBUTTONUP, 0, select).expect("mouse release should accept");
        assert_eq!((region.width, region.height), (321, 181));
    }

    #[test]
    fn selection_includes_last_pixel_and_stays_on_left_monitor() {
        let monitor = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let mut p = Picker {
            start: POINT { x: -160, y: 950 },
            dragging: true,
            monitor,
            ..Default::default()
        };
        layout(&mut p, POINT { x: 30, y: 1100 });
        assert_eq!(
            (p.rect.left, p.rect.top, p.rect.right, p.rect.bottom),
            (-160, 950, 0, 1080)
        );
        assert!(valid_area(p.rect));
        layout(&mut p, POINT { x: -160, y: 950 });
        assert!(!valid_area(p.rect));
        layout(&mut p, POINT { x: -320, y: 700 });
        assert_eq!(
            (p.rect.left, p.rect.top, p.rect.right, p.rect.bottom),
            (-320, 700, -159, 951)
        );
    }
}
