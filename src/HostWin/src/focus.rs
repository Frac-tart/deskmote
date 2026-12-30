use crate::{
    input::{cursor, scale},
    protocol::json_frame,
    video::SharedRegion,
};
use serde_json::json;
use std::{
    sync::mpsc::*,
    time::{Duration, Instant},
};
use windows::Win32::{System::Com::*, UI::Accessibility::*};
pub fn watch(rx: Receiver<(Instant, bool)>, out: SyncSender<Vec<u8>>, region: SharedRegion) {
    unsafe {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
            return;
        }
        if let Ok(ui) =
            CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
        {
            let mut previous = None;
            let mut state = None;
            let mut click = None;
            let mut point = None;
            loop {
                let recent =
                    |t: Option<Instant>| t.is_some_and(|v| v.elapsed() <= Duration::from_secs(1));
                match rx.recv_timeout(Duration::from_millis(if recent(click) { 50 } else { 250 })) {
                    Ok((when, down)) => {
                        click = Some(when);
                        point = (!down).then(cursor)
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                    _ => {}
                }
                let Ok(e) = ui.GetFocusedElement() else {
                    continue;
                };
                let secure = e.CurrentIsPassword().unwrap_or_default().as_bool();
                let role = e.CurrentControlType().unwrap_or_default();
                let writable = e
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .and_then(|v| v.CurrentIsReadOnly())
                    .ok()
                    .map(|v| !v.as_bool());
                let edit = secure
                    || writable.unwrap_or_else(|| {
                        role == UIA_EditControlTypeId
                            || role == UIA_DocumentControlTypeId
                            || e.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                                .is_ok()
                    });
                let changed = previous.as_ref().is_none_or(|old: &IUIAutomationElement| {
                    !ui.CompareElements(old, &e).unwrap_or_default().as_bool()
                });
                previous = Some(e.clone());
                let mut data = json!({"editable":edit,"secure":secure});
                let mut again = false;
                if edit && let Ok(r) = e.CurrentBoundingRectangle() {
                    let source = *region.lock().unwrap();
                    let d = source.map_or_else(scale, |source| source.scale);
                    let (x, y) = source.map_or((r.left as f64 / d, r.top as f64 / d), |source| {
                        source.local(r.left, r.top)
                    });
                    data["rect"] = json!({"x":x,"y":y,"width":(r.right as f64-r.left as f64)/d,"height":(r.bottom as f64-r.top as f64)/d});
                    again = recent(click)
                        && click.unwrap().elapsed() >= Duration::from_millis(100)
                        && point.is_some_and(|p| {
                            p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
                        })
                }
                if !changed && !again && state.as_ref() == Some(&data) {
                    continue;
                }
                match rx.try_recv() {
                    Ok((when, down)) => {
                        click = Some(when);
                        point = (!down).then(cursor);
                        continue;
                    }
                    Err(TryRecvError::Disconnected) => break,
                    _ => {}
                }
                point = None;
                state = Some(data.clone());
                data["byClick"] = json!(recent(click));
                if out.send(json_frame(json!({"focus":data}))).is_err() {
                    break;
                }
            }
        }
        CoUninitialize()
    }
}
