//! Explorer reserves Win+Shift+number for taskbar launches. Only intercept
//! the configured QuickClipper defaults which RegisterHotKey could not claim.
//! No text or unrelated key events are stored or forwarded.
use super::{dispatch, AppHandle, Shortcut};
use std::{
    cell::Cell,
    ptr::null_mut,
    sync::{
        atomic::{AtomicU8, Ordering},
        mpsc,
    },
    thread,
};
use tauri_plugin_global_shortcut::{Code, Modifiers};
use windows_sys::Win32::{
    Foundation::{LPARAM, LRESULT, WPARAM},
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

const KEYS: [(u16, Code); 3] = [
    (VK_3, Code::Digit3),
    (VK_4, Code::Digit4),
    (VK_R, Code::KeyR),
];
const TRIGGER: u32 = WM_APP + 1;
static ENABLED: AtomicU8 = AtomicU8::new(0);
thread_local! { static HELD: Cell<u8> = const { Cell::new(0) }; }

pub fn activate(mask: u8) {
    ENABLED.store(mask, Ordering::Release);
}
pub fn inactive() -> bool {
    ENABLED.load(Ordering::Acquire) == 0
}

pub fn reserved_bit(key: Shortcut) -> Option<u8> {
    if key.mods != Modifiers::SUPER | Modifiers::SHIFT {
        return None;
    }
    KEYS.iter()
        .position(|&(_, code)| key.key == code)
        .map(|i| 1 << i)
}

unsafe extern "system" fn shortcut_proc(code: i32, msg: WPARAM, data: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let event = &*(data as *const KBDLLHOOKSTRUCT);
        if let Some(index) = KEYS.iter().position(|&(vk, _)| vk as u32 == event.vkCode) {
            let bit = 1 << index;
            let held = HELD.with(Cell::get);
            if held & bit != 0 {
                if event.flags & LLKHF_UP != 0 {
                    HELD.with(|v| v.set(held & !bit));
                }
                return 1;
            }
            let down = |vk: u16| GetAsyncKeyState(vk as i32) < 0;
            if ENABLED.load(Ordering::Acquire) & bit != 0
                && event.flags & LLKHF_UP == 0
                && (down(VK_LWIN) || down(VK_RWIN))
                && down(VK_SHIFT)
                && !down(VK_CONTROL)
                && !down(VK_MENU)
                && PostThreadMessageW(GetCurrentThreadId(), TRIGGER, index, 0) != 0
            {
                HELD.with(|v| v.set(held | bit));
                return 1;
            }
        }
    }
    CallNextHookEx(null_mut(), code, msg, data)
}

pub struct Worker {
    id: u32,
}

impl Worker {
    pub fn start(app: AppHandle) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("record-shortcuts".into())
            .spawn(move || unsafe {
                let mut msg = MSG::default();
                PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE);
                let hook = SetWindowsHookExW(
                    WH_KEYBOARD_LL,
                    Some(shortcut_proc),
                    GetModuleHandleW(std::ptr::null()),
                    0,
                );
                if hook.is_null() {
                    let _ = tx.send(Err(std::io::Error::last_os_error().to_string()));
                    return;
                }
                let _ = tx.send(Ok(GetCurrentThreadId()));
                while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                    if msg.message == TRIGGER
                        && msg.wParam < KEYS.len()
                        && ENABLED.load(Ordering::Acquire) & (1 << msg.wParam) != 0
                    {
                        if let Some(&(_, key)) = KEYS.get(msg.wParam) {
                            dispatch(
                                &app,
                                Shortcut::new(Some(Modifiers::SUPER | Modifiers::SHIFT), key),
                            );
                        }
                    }
                }
                UnhookWindowsHookEx(hook);
            })
            .map_err(|e| e.to_string())?;
        let id = rx.recv().map_err(|e| e.to_string())??;
        Ok(Self { id })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        unsafe {
            PostThreadMessageW(self.id, WM_QUIT, 0, 0);
        }
    }
}

#[test]
fn only_recording_defaults_can_override_windows_bindings() {
    for combo in ["Win+Shift+3", "Win+Shift+4", "Win+Shift+R"] {
        assert!(reserved_bit(super::parse(combo).unwrap()).is_some());
    }
    for combo in ["Win+3", "Win+Shift+5", "Ctrl+Shift+3", "R"] {
        assert!(reserved_bit(super::parse(combo).unwrap()).is_none());
    }
}
