//! Live desktop selection and recording indicator. Only the four thin
//! edges and the label move. The desktop-sized tint is painted once.
use super::RecordingRegion;
use std::{
    cell::Cell,
    mem::size_of,
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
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

const DIM_ALPHA: u8 = 64; // 25% black over the live desktop.
const DRAG_COLOR: u32 = 0xfa_d2_5a;
const REC_COLOR: u32 = 0x4d_48_e5;
const START_COLOR: u32 = 0x41_bb_ff;
const LABEL: usize = 4;
const PAINT_INTERVAL: Duration = Duration::from_millis(7);

fn register_class(name: *const u16, proc: WNDPROC, background: HBRUSH) -> Result<(), u32> {
    unsafe {
        let class = WNDCLASSW {
            lpfnWndProc: proc,
            hInstance: GetModuleHandleW(null()),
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
    cursor: POINT,
    snap: bool,
    rect: RECT,
    monitor: RECT,
    dragging: bool,
    accepted: bool,
    frame: Frame,
    last_draw: Option<Instant>,
    dirty: bool,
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

#[derive(Clone, Copy, Default)]
struct Frame([HWND; 5]);

impl Frame {
    unsafe fn create(owner: HWND) -> Option<Self> {
        let class = w!("QuickClipperOutline");
        register_class(class, Some(frame_proc), null_mut()).ok()?;
        let mut frame = Self::default();
        for i in 0..5 {
            let win = CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_NOACTIVATE,
                class,
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                owner,
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            frame.0[i] = win;
            if win.is_null()
                || SetLayeredWindowAttributes(win, 0, 255, LWA_ALPHA) == 0
                || (owner.is_null() && SetWindowDisplayAffinity(win, WDA_EXCLUDEFROMCAPTURE) == 0)
            {
                frame.destroy();
                return None;
            }
        }
        Some(frame)
    }

    unsafe fn destroy(self) {
        for win in self.0 {
            if !win.is_null() {
                DestroyWindow(win);
            }
        }
    }

    unsafe fn hide(self) {
        for win in self.0 {
            ShowWindow(win, SW_HIDE);
        }
    }

    unsafe fn label(self, text: &str) {
        let title: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let win = self.0[LABEL];
        SetWindowTextW(win, title.as_ptr());
        InvalidateRect(win, null(), 0);
        UpdateWindow(win);
    }

    unsafe fn show(self, r: RECT, m: RECT, color: u32, label: &str) {
        let w = r.right - r.left;
        let h = r.bottom - r.top;
        let lw = if color == DRAG_COLOR { 376 } else { 124 };
        let lx = r.left.clamp(m.left, (m.right - lw).max(m.left));
        let ly = if r.top >= m.top + 32 {
            r.top - 32
        } else if r.bottom + 32 <= m.bottom {
            r.bottom + 6
        } else {
            m.top + 6
        };
        let positions = [
            (r.left - 2, (r.top - 2).max(m.top), w + 4, 2),
            (r.left - 2, r.bottom.min(m.bottom - 2), w + 4, 2),
            ((r.left - 2).max(m.left), r.top, 2, h),
            (r.right.min(m.right - 2), r.top, 2, h),
            (lx, ly, lw, 26),
        ];
        let mut batch = BeginDeferWindowPos(5);
        for (i, (x, y, width, height)) in positions.into_iter().enumerate() {
            let win = self.0[i];
            let tint = if i == LABEL { 0 } else { color };
            if GetWindowLongPtrW(win, GWLP_USERDATA) != tint as isize {
                SetWindowLongPtrW(win, GWLP_USERDATA, tint as isize);
                InvalidateRect(win, null(), 0);
            }
            if batch.is_null() {
                return;
            }
            batch = DeferWindowPos(
                batch,
                win,
                null_mut(),
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW | SWP_NOCOPYBITS,
            );
        }
        if !batch.is_null() {
            EndDeferWindowPos(batch);
        }
        self.label(label);
    }
}

unsafe extern "system" fn frame_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCHITTEST {
        return HTTRANSPARENT as isize;
    }
    if msg != WM_PAINT {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let mut ps = PAINTSTRUCT::default();
    let dc = BeginPaint(hwnd, &mut ps);
    let tint = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u32;
    let brush = GetStockObject(DC_BRUSH);
    SetDCBrushColor(dc, if tint == 0 { 0x26_20_19 } else { tint });
    FillRect(dc, &ps.rcPaint, brush);
    if tint == 0 {
        let mut text = [0u16; 100];
        let len = GetWindowTextW(hwnd, text.as_mut_ptr(), text.len() as i32);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, 0xf8_f4_f0);
        SelectObject(dc, GetStockObject(DEFAULT_GUI_FONT));
        TextOutW(dc, 8, 6, text.as_ptr(), len);
    }
    EndPaint(hwnd, &ps);
    0
}

fn clip_window(r: RECT, m: RECT) -> RECT {
    RECT {
        left: r.left.max(m.left),
        top: r.top.max(m.top),
        right: r.right.min(m.right),
        bottom: r.bottom.min(m.bottom),
    }
}

// Selection is still an area. Never silently fall back to the old rectangle
// when the hovered window has disappeared or the cursor is on the desktop.
fn resolve_rect(p: &mut Picker) -> RECT {
    let at = p.cursor;
    if p.snap {
        let bounds = monitor(at, MONITOR_DEFAULTTONEAREST).unwrap_or(p.monitor);
        p.rect = super::sources::window_at(at)
            .map(|r| clip_window(r, bounds))
            .unwrap_or_default();
        bounds
    } else {
        layout(p, at);
        p.monitor
    }
}

fn draw_pending(state: &Cell<Picker>) {
    let mut p = state.get();
    if (!p.dragging && !p.snap)
        || !p.dirty
        || p.last_draw
            .is_some_and(|when| when.elapsed() < PAINT_INTERVAL)
    {
        return;
    }
    let previous = p.rect;
    let same_mode = p.last_draw.is_some();
    let bounds = resolve_rect(&mut p);
    p.last_draw = Some(Instant::now());
    p.dirty = false;
    state.set(p);
    let r = p.rect;
    if p.snap && !valid_area(r) {
        unsafe {
            for edge in &p.frame.0[..LABEL] {
                ShowWindow(*edge, SW_HIDE);
            }
            SetWindowPos(
                p.frame.0[LABEL],
                null_mut(),
                (p.cursor.x + 16).clamp(bounds.left, (bounds.right - 280).max(bounds.left)),
                (p.cursor.y + 16).min(bounds.bottom - 26),
                280,
                26,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
            );
            p.frame.label("Hover a window   |   Space: freehand");
        }
        return;
    }
    if p.snap
        && same_mode
        && (r.left, r.top, r.right, r.bottom)
            == (previous.left, previous.top, previous.right, previous.bottom)
    {
        return;
    }
    let action = if p.dragging { "Release" } else { "Click" };
    let mode = if p.snap { "freehand" } else { "window" };
    let hint = format!(
        "{} x {}   |   {action} to record   |   Space: {mode}   |   Esc: cancel",
        (r.right - r.left) & !1,
        (r.bottom - r.top) & !1
    );
    unsafe {
        p.frame.show(r, bounds, DRAG_COLOR, &hint);
    }
}

unsafe extern "system" fn picker_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        SetWindowLongPtrW(
            hwnd,
            GWLP_USERDATA,
            (*(lp as *const CREATESTRUCTW)).lpCreateParams as isize,
        );
    }
    let Some(state) = (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Cell<Picker>).as_ref()
    else {
        return DefWindowProcW(hwnd, msg, wp, lp);
    };
    let mut p = state.get();
    match msg {
        WM_DESTROY => {
            UnregisterHotKey(hwnd, 1);
            UnregisterHotKey(hwnd, 2);
            return 0;
        }
        WM_SETFOCUS => {
            // Some games leave a cursor constraint behind when deactivated.
            // Release it only while we own the foreground.
            if GetForegroundWindow() == hwnd {
                ClipCursor(null());
            }
            return 0;
        }
        WM_TIMER => {
            draw_pending(state);
            return 0;
        }
        // Losing capture is not a user cancellation. The tint still receives
        // mouse messages across all displays and a new press restarts the drag.
        WM_CANCELMODE | WM_CAPTURECHANGED => return 0,
        WM_HOTKEY | WM_KEYDOWN
            if (msg == WM_HOTKEY && wp == 2) || (msg == WM_KEYDOWN && wp == VK_SPACE as usize) =>
        {
            if msg == WM_KEYDOWN && (lp & (1 << 30)) != 0 {
                return 0;
            }
            p.snap = !p.snap;
            if !p.dragging {
                GetCursorPos(&mut p.cursor);
            }
            p.last_draw = None;
            p.dirty = true;
            state.set(p);
            if !p.snap && !p.dragging {
                p.frame.hide();
            } else {
                draw_pending(state);
            }
            return 0;
        }
        WM_RBUTTONDOWN | WM_HOTKEY | WM_KEYDOWN
            if msg == WM_RBUTTONDOWN
                || (msg == WM_HOTKEY && wp == 1)
                || (msg == WM_KEYDOWN && wp == VK_ESCAPE as usize) =>
        {
            p.dragging = false;
            state.set(p);
            DestroyWindow(hwnd);
            return 0;
        }
        WM_LBUTTONDOWN | WM_MOUSEMOVE | WM_LBUTTONUP => {}
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    if !p.dragging && msg != WM_LBUTTONDOWN && !(p.snap && msg == WM_MOUSEMOVE) {
        return 0;
    }
    let mut at = POINT {
        x: lp as i16 as i32,
        y: (lp >> 16) as i16 as i32,
    };
    ClientToScreen(hwnd, &mut at);
    // Moving an overlay can itself generate WM_MOUSEMOVE under a stationary
    // cursor. Don't let these messages create a continuous repaint loop.
    if msg == WM_MOUSEMOVE && at.x == p.cursor.x && at.y == p.cursor.y {
        return 0;
    }
    if msg == WM_LBUTTONDOWN {
        let Some(bounds) = monitor(at, MONITOR_DEFAULTTONEAREST) else {
            return 0;
        };
        p.start = at;
        p.monitor = bounds;
        p.dragging = true;
        p.last_draw = None;
        SetCapture(hwnd);
    }
    // Always accept the actual button-up coordinates, even between paints.
    p.cursor = at;
    if msg == WM_LBUTTONUP {
        resolve_rect(&mut p);
        p.dragging = false;
        p.accepted = valid_area(p.rect);
        p.dirty = false;
        if !p.accepted {
            p.snap = false;
        }
        state.set(p);
        if GetCapture() == hwnd {
            ReleaseCapture();
        }
        if p.accepted {
            DestroyWindow(hwnd);
        } else {
            p.frame.hide();
        }
    } else {
        p.dirty = true;
        state.set(p);
        draw_pending(state);
    }
    0
}

pub fn select() -> Option<RecordingRegion> {
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let name = w!("QuickClipperPick");
        register_class(name, Some(picker_proc), GetStockObject(BLACK_BRUSH)).ok()?;
        let state = Cell::new(Picker::default());
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
            name,
            w!("Select recording area"),
            WS_POPUP,
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            std::ptr::addr_of!(state).cast(),
        );
        if hwnd.is_null() {
            return None;
        }
        let Some(frame) = Frame::create(hwnd) else {
            DestroyWindow(hwnd);
            return None;
        };
        state.set(Picker {
            frame,
            ..state.get()
        });
        if SetLayeredWindowAttributes(hwnd, 0, DIM_ALPHA, LWA_ALPHA) == 0 {
            DestroyWindow(hwnd);
            return None;
        }
        // Games can recenter the pointer every frame while active. Take focus
        // for selection only. Keep the hotkeys if Windows denies activation.
        SetTimer(hwnd, 1, 10, None);
        RegisterHotKey(hwnd, 1, MOD_NOREPEAT, VK_ESCAPE as u32);
        RegisterHotKey(hwnd, 2, MOD_NOREPEAT, VK_SPACE as u32);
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

// All five windows live on their own message loop. Dropping the owner also
// tears down a pending indicator if capture fails or a reset interrupts it.
pub struct Indicator {
    thread_id: u32,
    first_frame: Arc<OnceLock<Arc<AtomicBool>>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Indicator {
    pub fn start(x: i32, y: i32, width: u32, height: u32) -> Option<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let first_frame = Arc::new(OnceLock::<Arc<AtomicBool>>::new());
        let signal = first_frame.clone();
        let worker = std::thread::Builder::new()
            .name("area-indicator".into())
            .spawn(move || unsafe {
                use windows_sys::Win32::System::Threading::GetCurrentThreadId;
                SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                let Some(m) = monitor(POINT { x, y }, MONITOR_DEFAULTTONEAREST) else {
                    return;
                };
                let r = RECT {
                    left: x,
                    top: y,
                    right: x + width as i32,
                    bottom: y + height as i32,
                };
                let Some(frame) = Frame::create(null_mut()) else {
                    return;
                };
                frame.show(r, m, START_COLOR, "Starting...");
                if tx.send(GetCurrentThreadId()).is_err() {
                    frame.destroy();
                    return;
                }
                let mut msg = MSG::default();
                let mut start: Option<Instant> = None;
                // FFmpeg can be alive while the display hasn't supplied a frame.
                // Do not turn red until the recording log reports a written frame.
                SetTimer(frame.0[LABEL], 1, 25, None);
                while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                    match msg.message {
                        WM_TIMER => {
                            if let Some(at) = start {
                                let secs = at.elapsed().as_secs();
                                let text = if secs >= 3600 {
                                    format!(
                                        "REC   {:02}:{:02}:{:02}",
                                        secs / 3600,
                                        secs / 60 % 60,
                                        secs % 60
                                    )
                                } else {
                                    format!("REC   {:02}:{:02}", secs / 60, secs % 60)
                                };
                                frame.label(&text);
                            } else if signal
                                .get()
                                .is_some_and(|seen| seen.load(Ordering::Acquire))
                            {
                                start = Some(Instant::now());
                                frame.show(r, m, REC_COLOR, "REC   00:00");
                                SetTimer(frame.0[LABEL], 1, 1000, None);
                            }
                        }
                        _ => {
                            DispatchMessageW(&msg);
                        }
                    }
                }
                frame.destroy();
            })
            .ok()?;
        let thread_id = rx.recv_timeout(Duration::from_secs(1)).ok()?;
        Some(Self {
            thread_id,
            first_frame,
            worker: Some(worker),
        })
    }

    pub fn watch(&self, seen: Arc<AtomicBool>) {
        let _ = self.first_frame.set(seen);
    }
}

impl Drop for Indicator {
    fn drop(&mut self) {
        unsafe {
            PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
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
                            // Visibility can precede activation during ShowWindow.
                            if GetForegroundWindow() != win && Instant::now() < deadline {
                                break;
                            }
                            let foreground = GetForegroundWindow();
                            let mut alpha = 0;
                            let read = GetLayeredWindowAttributes(win, null_mut(), &mut alpha, null_mut());
                            if msg == WM_LBUTTONUP {
                                // An accidental click should allow another drag. System
                                // capture notifications must not cancel the second one.
                                PostMessageW(win, WM_LBUTTONDOWN, 0, (20 << 16) | 20);
                                PostMessageW(win, WM_LBUTTONUP, 0, (21 << 16) | 21);
                                PostMessageW(win, WM_LBUTTONDOWN, 0, (40 << 16) | 40);
                                PostMessageW(win, WM_MOUSEMOVE, 1, (45 << 16) | 45);
                                PostMessageW(win, WM_HOTKEY, 2, 0);
                                PostMessageW(win, WM_HOTKEY, 2, 0);
                                PostMessageW(win, WM_CAPTURECHANGED, 0, 0);
                                PostMessageW(win, WM_CANCELMODE, 0, 0);
                            }
                            PostMessageW(win, msg, key, (220 << 16) | 360);
                            assert_eq!(foreground, win, "picker must take focus before dragging");
                            assert_ne!(read, 0);
                            assert_eq!(alpha, 64);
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
        assert!(drive(PICKER, WM_HOTKEY, 1, select).is_none());
        assert!(drive(PICKER, WM_RBUTTONDOWN, 0, select).is_none());
        let region = drive(PICKER, WM_LBUTTONUP, 0, select).expect("mouse release should accept");
        assert_eq!((region.width, region.height), (321, 181));
    }

    #[test]
    #[ignore = "Displays the native recording indicator without recording"]
    fn indicator_waits_for_the_first_frame_and_closes_on_stop() {
        let indicator = Indicator::start(120, 100, 1280, 720).unwrap();
        let seen = Arc::new(AtomicBool::new(false));
        indicator.watch(seen.clone());
        let visible = |title: *const u16| unsafe {
            let win = FindWindowW(w!("QuickClipperOutline"), title);
            !win.is_null() && IsWindowVisible(win) != 0
        };
        std::thread::sleep(Duration::from_millis(75));
        assert!(visible(w!("Starting...")));
        seen.store(true, Ordering::Release);
        let until = Instant::now() + Duration::from_millis(800);
        while !visible(w!("REC   00:00")) {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(indicator);
        assert!(!visible(w!("REC   00:00")));
    }

    #[test]
    fn snapped_area_is_limited_to_the_display_under_the_pointer() {
        let display = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let r = clip_window(
            RECT {
                left: -750,
                top: -8,
                right: 800,
                bottom: 810,
            },
            display,
        );
        assert_eq!((r.left, r.top, r.right, r.bottom), (-750, 0, 0, 810));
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
