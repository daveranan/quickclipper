//! Standalone, capture-excluded picker spanning the Windows virtual desktop.
use serde_json::Value;
use std::sync::Mutex;
use tauri::async_runtime::Sender;
use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, WebviewWindow, WindowEvent};

#[derive(Default)]
pub struct PickerState(Mutex<Option<(String, Sender<Value>)>>);

impl PickerState {
    fn complete(&self, label: &str, choice: Value) {
        if let Ok(mut pending) = self.0.lock() {
            if pending.as_ref().is_some_and(|(id, _)| id == label) {
                if let Some((_, sender)) = pending.take() {
                    let _ = sender.try_send(choice);
                }
            }
        }
    }
}

#[tauri::command]
pub fn finish_recording_picker(window: WebviewWindow, choice: Value) {
    window
        .state::<PickerState>()
        .complete(window.label(), choice);
}

#[tauri::command]
pub async fn open_recording_picker(
    app: AppHandle,
    fps: u32,
    shortcut: String,
) -> Result<Value, String> {
    let monitors = app.available_monitors().map_err(|e| e.to_string())?;
    let cursor = app.cursor_position().ok();
    let primary = monitors.first().ok_or("No connected display.")?;
    let mut focus = primary;
    let (mut left, mut top) = (i32::MAX, i32::MAX);
    let (mut right, mut bottom) = (i32::MIN, i32::MIN);
    for monitor in &monitors {
        let pos = monitor.position();
        let size = monitor.size();
        let x2 = pos.x + size.width as i32;
        let y2 = pos.y + size.height as i32;
        left = left.min(pos.x);
        top = top.min(pos.y);
        right = right.max(x2);
        bottom = bottom.max(y2);
        if cursor.is_some_and(|p| {
            p.x >= pos.x as f64 && p.x < x2 as f64 && p.y >= pos.y as f64 && p.y < y2 as f64
        }) {
            focus = monitor;
        }
    }
    let width = (right - left) as u32;
    let height = (bottom - top) as u32;
    // Percentages keep the card on the pointer's monitor across mixed DPI layouts.
    let x =
        100. * ((focus.position().x - left) as f64 + focus.size().width as f64 / 2.) / width as f64;
    let y = 100. * ((focus.position().y - top) as f64 + focus.size().height as f64 / 2.)
        / height as f64;
    let mut query = tauri::Url::parse("https://localhost/index.html").unwrap();
    query
        .query_pairs_mut()
        .append_pair("picker", "1")
        .append_pair("x", &x.to_string())
        .append_pair("y", &y.to_string())
        .append_pair("fps", &fps.to_string())
        .append_pair("shortcut", &shortcut);
    let url = format!("index.html?{}", query.query().unwrap());
    let label = format!("source-picker-{}", uuid::Uuid::new_v4());
    let (sender, mut receiver) = tauri::async_runtime::channel(1);
    let state = app.state::<PickerState>();
    {
        let mut pending = state.0.lock().map_err(|_| "Picker lock failed")?;
        if pending.is_some() {
            return Err("The picker is already open.".into());
        }
        *pending = Some((label.clone(), sender));
    }
    let result = tauri::WebviewWindowBuilder::new(&app, &label, tauri::WebviewUrl::App(url.into()))
        .title("Choose what to record")
        .transparent(true)
        .visible(false)
        .decorations(false)
        .resizable(false)
        .shadow(false)
        .skip_taskbar(true)
        .always_on_top(true)
        .content_protected(true)
        .build();
    let window = result.map_err(|e| {
        state.complete(&label, Value::Null);
        e.to_string()
    })?;
    let handle = app.clone();
    let id = label.clone();
    window.on_window_event(move |event| {
        if matches!(
            event,
            WindowEvent::Destroyed | WindowEvent::CloseRequested { .. }
        ) {
            handle.state::<PickerState>().complete(&id, Value::Null);
        }
    });
    let show = window
        .set_position(PhysicalPosition::new(left, top))
        .and_then(|_| window.set_size(PhysicalSize::new(width, height)))
        .and_then(|_| window.show())
        .and_then(|_| window.set_focus());
    let choice = match show {
        Ok(()) => Ok(receiver.recv().await.unwrap_or(Value::Null)),
        Err(e) => {
            state.complete(&label, Value::Null);
            Err(e.to_string())
        }
    };
    let _ = window.hide();
    let _ = window.destroy();
    choice
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_picker_cannot_finish_a_new_selection() {
        let (send, mut receive) = tauri::async_runtime::channel(1);
        let state = PickerState(Mutex::new(Some(("current".into(), send))));
        state.complete("previous", Value::Null);
        state.complete("current", Value::from("area"));
        assert_eq!(receive.try_recv().unwrap(), "area");
    }
}
