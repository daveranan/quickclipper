//! Keep recording shortcuts registered across editor reloads and settings edits.
use super::AppSettings;
use std::{collections::HashMap, sync::Mutex};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

#[cfg(windows)]
mod windows;

const EVENTS: [&str; 4] = [
    "record-area",
    "tray-record-toggle",
    "tray-record-reset",
    "tray-record-toggle",
];
const LABELS: [&str; 4] = ["Area", "Picker", "Reset", "Alternate picker"];

fn shortcuts(settings: &AppSettings) -> [&str; 4] {
    [
        &settings.record_hotkey,
        &settings.picker_hotkey,
        &settings.reset_hotkey,
        &settings.alternate_picker_hotkey,
    ]
}

#[derive(Default, Clone, serde::Serialize)]
pub struct Status {
    active: [String; 4],
    errors: Vec<String>,
}

#[derive(Default)]
pub struct Hotkeys {
    bindings: Mutex<HashMap<Shortcut, usize>>,
    status: Mutex<Status>,
    #[cfg(windows)]
    fallback: Mutex<Option<windows::Worker>>,
}

fn parse(text: &str) -> Result<Shortcut, String> {
    let normalized = text
        .split('+')
        .map(|part| match part.trim() {
            key if key.eq_ignore_ascii_case("win") || key.eq_ignore_ascii_case("windows") => {
                "Super"
            }
            key => key,
        })
        .collect::<Vec<_>>()
        .join("+");
    normalized
        .parse()
        .map_err(|_| format!("Invalid shortcut {text}"))
}

fn dispatch(app: &AppHandle, shortcut: Shortcut) {
    let state = app.state::<Hotkeys>();
    let action = state.bindings.lock().unwrap().get(&shortcut).copied();
    if let Some(index) = action {
        let _ = app.emit_to("main", EVENTS[index], ());
    }
}

#[tauri::command]
pub fn hotkey_status(state: tauri::State<'_, Hotkeys>) -> Status {
    state.status.lock().unwrap().clone()
}

// Called on the main thread. Register additions first so a conflict or failed
// settings write leaves the previous bindings intact. Startup is best effort.
pub fn configure(
    app: &AppHandle,
    settings: &AppSettings,
    save: Option<impl FnOnce() -> Result<(), String>>,
) -> Result<Status, String> {
    let state = app.state::<Hotkeys>();
    let manager = app.global_shortcut();
    let old = state.bindings.lock().unwrap().clone();
    let mut next = HashMap::new();
    let mut status = Status::default();
    let mut added = Vec::new();
    #[cfg(windows)]
    let mut mask = 0;
    for (index, text) in shortcuts(settings).into_iter().enumerate() {
        let text = text.trim();
        if text.is_empty() || (matches!(index, 1 | 3) && !cfg!(windows)) {
            continue;
        }
        let key = match parse(text) {
            Ok(key) => key,
            Err(error) => {
                status.errors.push(error);
                continue;
            }
        };
        if let Some(&other) = next.get(&key) {
            status.errors.push(format!(
                "{} and {} both use {text}",
                LABELS[other], LABELS[index]
            ));
            continue;
        }
        if !manager.is_registered(key) {
            match manager.on_shortcut(key, |app, key, event| {
                if event.state == ShortcutState::Pressed {
                    dispatch(app, *key);
                }
            }) {
                Ok(()) => added.push(key),
                Err(error) => {
                    #[cfg(windows)]
                    if let Some(bit) = windows::reserved_bit(key) {
                        let mut worker = state.fallback.lock().unwrap();
                        if worker.is_none() {
                            match windows::Worker::start(app.clone()) {
                                Ok(new) => *worker = Some(new),
                                Err(e) => {
                                    status.errors.push(format!("{text} unavailable ({e})"));
                                    continue;
                                }
                            }
                        }
                        mask |= bit;
                        next.insert(key, index);
                        status.active[index] = text.into();
                        continue;
                    }
                    status.errors.push(format!(
                        "{} shortcut {text} unavailable ({error})",
                        LABELS[index]
                    ));
                    continue;
                }
            }
        }
        next.insert(key, index);
        status.active[index] = text.into();
    }
    if let Some(save) = save {
        let result = if status.errors.is_empty() {
            save()
        } else {
            Err(status.errors.join(". "))
        };
        if let Err(error) = result {
            for key in added {
                let _ = manager.unregister(key);
            }
            #[cfg(windows)]
            if windows::inactive() {
                state.fallback.lock().unwrap().take();
            }
            return Err(error);
        }
    }
    for key in old.keys() {
        if !next.contains_key(key) && manager.is_registered(*key) {
            let _ = manager.unregister(*key);
        }
    }
    *state.bindings.lock().unwrap() = next;
    #[cfg(windows)]
    {
        windows::activate(mask);
        if mask == 0 {
            state.fallback.lock().unwrap().take();
        }
    }
    *state.status.lock().unwrap() = status.clone();
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    #[test]
    fn both_picker_shortcuts_toggle_capture_and_area_stays_separate() {
        use tauri_plugin_global_shortcut::{Code, Modifiers};
        let settings = AppSettings::default();
        let bindings = shortcuts(&settings)
            .into_iter()
            .map(|text| parse(text).unwrap())
            .zip(EVENTS)
            .collect::<HashMap<_, _>>();
        assert_eq!(bindings.len(), 4);
        for modifier in [Modifiers::CONTROL, Modifiers::SUPER] {
            let key = Shortcut::new(Some(modifier | Modifiers::SHIFT), Code::Digit3);
            assert_eq!(bindings[&key], "tray-record-toggle");
        }
        assert_eq!(bindings[&parse("Win+Shift+R").unwrap()], "record-area");
        assert_eq!(bindings[&parse("Win+Shift+4").unwrap()], "tray-record-reset");
    }

    #[test]
    fn hotkey_labels_parse_as_the_same_shortcut() {
        assert_eq!(parse("Win + Shift + 3"), parse("Super+Shift+Digit3"));
        assert!(parse("Windows+Shift+R").is_ok());
        assert!(parse("Super+Shift+").is_err());
    }
}
