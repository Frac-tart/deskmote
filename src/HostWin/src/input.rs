use crate::{geometry::*, protocol::*};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::*,
        UI::{
            Controls::*,
            HiDpi::*,
            Input::{KeyboardAndMouse::*, Pointer::*},
            WindowsAndMessaging::*,
        },
    },
    core::{s, w},
};
pub fn scale() -> f64 {
    unsafe {
        let mut x = 96;
        let mut y = 96;
        let _ = GetDpiForMonitor(
            MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY),
            MDT_EFFECTIVE_DPI,
            &mut x,
            &mut y,
        );
        x.max(1) as f64 / 96.
    }
}
pub fn cursor() -> POINT {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    p
}
fn mouse(flags: MOUSE_EVENT_FLAGS, data: i32, x: i32, y: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: x,
                dy: y,
                mouseData: data as u32,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}
fn key(v: u16, unicode: bool, up: bool) -> INPUT {
    let mut flags = if unicode {
        KEYEVENTF_UNICODE
    } else if matches!(v, 33..=40 | 45 | 46 | 91 | 111 | 163 | 165) {
        KEYEVENTF_EXTENDEDKEY
    } else {
        KEYBD_EVENT_FLAGS(0)
    };
    if up {
        flags |= KEYEVENTF_KEYUP
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(if unicode { 0 } else { v }),
                wScan: if unicode { v } else { 0 },
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}
fn emit(events: &[INPUT]) -> usize {
    unsafe { SendInput(events, size_of::<INPUT>() as i32) as usize }
}
fn press(keys: &[u16], extra: Option<INPUT>) {
    let events: Vec<_> = keys
        .iter()
        .map(|&v| key(v, false, false))
        .chain(extra)
        .chain(keys.iter().rev().map(|&v| key(v, false, true)))
        .collect();
    if !events.is_empty() && emit(&events) < events.len() {
        for &v in keys.iter().rev() {
            emit(&[key(v, false, true)]);
        }
    }
}
#[repr(C)]
struct Params {
    kind: POINTER_INPUT_TYPE,
    count: u32,
    feedback: POINTER_FEEDBACK_MODE,
    monitor: HMONITOR,
    width: u32,
    height: u32,
    options: u32,
}
type Inject = unsafe extern "system" fn(
    HSYNTHETICPOINTERDEVICE,
    *const POINTER_TYPE_INFO,
    u32,
) -> windows::core::BOOL;
type Destroy = unsafe extern "system" fn(HSYNTHETICPOINTERDEVICE);
struct Pad {
    inject_input: Inject,
    destroy: Destroy,
    handle: HSYNTHETICPOINTERDEVICE,
    f: Fingers,
    active: bool,
}
impl Pad {
    fn create() -> Option<Self> {
        unsafe {
            let lib = GetModuleHandleW(w!("user32.dll")).ok()?;
            let ptr = GetProcAddress(lib, s!("CreateSyntheticPointerDevice2"))?;
            let create: unsafe extern "system" fn(*const Params) -> HSYNTHETICPOINTERDEVICE =
                std::mem::transmute(ptr);
            let inject_input: Inject =
                std::mem::transmute(GetProcAddress(lib, s!("InjectSyntheticPointerInput"))?);
            let destroy: Destroy =
                std::mem::transmute(GetProcAddress(lib, s!("DestroySyntheticPointerDevice"))?);
            let handle = create(&Params {
                kind: PT_TOUCHPAD,
                count: 2,
                feedback: POINTER_FEEDBACK_NONE,
                monitor: HMONITOR::default(),
                width: 12000,
                height: 8000,
                options: 1, // SDCO_PHYSICAL_SIZE, units of 0.01 mm
            });
            (!handle.0.is_null()).then(|| Self {
                handle,
                inject_input,
                destroy,
                f: Fingers::default(),
                active: false,
            })
        }
    }
    fn inject(&self, flags: POINTER_FLAGS) -> bool {
        let mut contacts = [POINTER_TYPE_INFO::default(); 2];
        for (i, (x, y)) in self.f.points().into_iter().enumerate() {
            contacts[i].r#type = PT_TOUCHPAD;
            contacts[i].Anonymous.touchInfo = POINTER_TOUCH_INFO {
                pointerInfo: POINTER_INFO {
                    pointerType: PT_TOUCHPAD,
                    pointerId: i as u32 + 1,
                    pointerFlags: flags,
                    ptHimetricLocation: POINT { x, y },
                    ..Default::default()
                },
                ..Default::default()
            };
        }
        unsafe { (self.inject_input)(self.handle, contacts.as_ptr(), 2).as_bool() }
    }
    fn up(&mut self) -> bool {
        if !self.active {
            return true;
        }
        self.active = false;
        self.inject(POINTER_FLAG_UP)
    }
    fn gesture(&mut self, phase: Phase, dx: f64, dy: f64, z: f64) -> bool {
        if matches!(phase, Phase::Ended | Phase::Cancelled) {
            return self.up();
        }
        if phase == Phase::Began && !self.up() {
            return false;
        }
        let touch = POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT;
        if !self.active {
            self.f = Fingers::default();
            if !self.inject(touch | POINTER_FLAG_DOWN) {
                return false;
            }
            self.active = true;
        }
        self.f.update(dx, dy, z);
        self.inject(touch | POINTER_FLAG_UPDATE)
    }
}
impl Drop for Pad {
    fn drop(&mut self) {
        self.up();
        unsafe { (self.destroy)(self.handle) }
    }
}
#[derive(Default)]
pub struct Input {
    buttons: [bool; 2],
    pad: Option<Pad>,
    fallback: bool,
    remainder: [f64; 3],
    #[cfg(debug_assertions)]
    point: Option<(f64, f64)>,
}
impl Drop for Input {
    fn drop(&mut self) {
        for (i, b) in self.buttons.iter().enumerate() {
            if *b {
                emit(&[mouse([MOUSEEVENTF_LEFTUP, MOUSEEVENTF_RIGHTUP][i], 0, 0, 0)]);
            }
        }
    }
}
impl Input {
    fn gesture(&mut self, wheel: bool, phase: Phase, delta: [f64; 3], momentum: bool) {
        let [dx, dy, z] = delta;
        if wheel {
            self.pad = None
        } else if !self.fallback {
            if self.pad.is_none() {
                self.pad = Pad::create()
            }
            if let Some(p) = &mut self.pad
                && (momentum || p.gesture(phase, dx, dy, z))
            {
                return;
            }
            self.pad = None;
            self.fallback = true
        }
        for (i, v) in [-dx * 3., dy * 3., z * 1200.].into_iter().enumerate() {
            let v = v + self.remainder[i];
            self.remainder[i] = v.fract();
            if v.trunc() == 0. {
                continue;
            }
            let event = mouse(
                if i == 0 {
                    MOUSEEVENTF_HWHEEL
                } else {
                    MOUSEEVENTF_WHEEL
                },
                v as i32,
                0,
                0,
            );
            if i == 2 {
                press(&[17], Some(event))
            } else {
                emit(&[event]);
            }
        }
    }
    pub fn send(&mut self, m: &Msg, wheel: bool, region: Option<crate::feature_logic::Region>) {
        match *m {
            Msg::Move { dx: x, dy: y } | Msg::MoveTo { x, y } => {
                let d = scale();
                let p = cursor();
                let relative = matches!(m, Msg::Move { .. });
                unsafe {
                    if let Some(region) = region {
                        let (px, py) = region.local(p.x, p.y);
                        let (x, y) = if relative { (x + px, y + py) } else { (x, y) };
                        let (x, y) = region.point(x, y);
                        emit(&[mouse(
                            MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | MOUSEEVENTF_MOVE,
                            0,
                            absolute(
                                f64::from(x - GetSystemMetrics(SM_XVIRTUALSCREEN)),
                                1.,
                                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                            ),
                            absolute(
                                f64::from(y - GetSystemMetrics(SM_YVIRTUALSCREEN)),
                                1.,
                                GetSystemMetrics(SM_CYVIRTUALSCREEN),
                            ),
                        )]);
                    } else {
                        let (x, y) = if relative {
                            (x + p.x as f64 / d, y + p.y as f64 / d)
                        } else {
                            (x, y)
                        };
                        emit(&[mouse(
                            MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE,
                            0,
                            absolute(x, d, GetSystemMetrics(SM_CXSCREEN)),
                            absolute(y, d, GetSystemMetrics(SM_CYSCREEN)),
                        )]);
                    }
                }
            }
            Msg::Button { _0: b, down, .. } => {
                let i = (b == Button::Right) as usize;
                let flag = if down {
                    [MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_RIGHTDOWN][i]
                } else {
                    [MOUSEEVENTF_LEFTUP, MOUSEEVENTF_RIGHTUP][i]
                };
                if emit(&[mouse(flag, 0, 0, 0)]) == 1 {
                    self.buttons[i] = down
                }
            }
            Msg::Scroll {
                dx,
                dy,
                phase,
                momentum,
            } => self.gesture(wheel, phase, [dx, dy, 0.], momentum),
            Msg::Magnify { delta, phase } => self.gesture(wheel, phase, [0., 0., delta], false),
            Msg::Key { code, modifiers } => press(&chord(code, modifiers), None),
            Msg::System { _0: a } => press(
                match a {
                    Action::MissionControl | Action::AppWindows => &[91, 9],
                    Action::SpaceLeft => &[17, 91, 37],
                    Action::SpaceRight => &[17, 91, 39],
                    Action::Spotlight => &[91, 83],
                    Action::AppSwitcher => &[18, 9],
                },
                None,
            ),
            Msg::Text { _0: ref s } => {
                let events: Vec<_> = s
                    .replace("\r\n", "\n")
                    .encode_utf16()
                    .flat_map(|v| {
                        let unicode = !matches!(v, 10 | 13);
                        let code = if unicode { v } else { 13 };
                        [key(code, unicode, false), key(code, unicode, true)]
                    })
                    .collect();
                for part in events.chunks(128) {
                    let n = emit(part);
                    if n % 2 == 1 {
                        emit(&[part[n]]);
                    }
                }
            }
            _ => {}
        }
    }
    #[cfg(debug_assertions)]
    pub fn simulate(
        &mut self,
        m: Msg,
        opt: &mut crate::host::Options,
    ) -> Option<serde_json::Value> {
        use serde_json::json;
        use std::io::Write;
        if let Some(f) = &mut opt.log {
            let line = match &m {
                Msg::Text { .. } => json!({"text":{}}),
                Msg::Key { .. } => json!({"key":{}}),
                _ => serde_json::to_value(&m).ok()?,
            };
            let _ = writeln!(f, "{line}");
        }
        let (x, y) = self.point.unwrap_or((960., 540.));
        let (x, y) = match m {
            Msg::Move { dx, dy } => (x + dx, y + dy),
            Msg::MoveTo { x, y } => (x, y),
            Msg::Button {
                _0: Button::Left,
                down: false,
                ..
            } => return Some(json!({"focus":{"editable":y<540.,"secure":false,"byClick":true}})),
            _ => return None,
        };
        let (x, y) = (x.clamp(0., 1919.), y.clamp(0., 1079.));
        self.point = Some((x, y));
        Some(json!({"cursor":{"x":x,"y":y}}))
    }
}
