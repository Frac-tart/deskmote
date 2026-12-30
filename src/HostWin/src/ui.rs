use crate::host::*;
use std::{sync::mpsc::channel, thread};
use windows::{
    Win32::{
        Foundation::*,
        Globalization::*,
        Graphics::Gdi::*,
        System::{LibraryLoader::*, Registry::*, Threading::*},
        UI::{
            Controls::EM_SETLIMITTEXT,
            HiDpi::*,
            Input::KeyboardAndMouse::{EnableWindow, SetFocus},
            Shell::*,
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, Result, w},
};
const TRAY: u32 = WM_APP + 1;
const ACTION: u32 = WM_APP + 2;
const RESIZE: u32 = WM_APP + 3;
fn tr(ja: &'static str, en: &'static str) -> &'static str {
    if unsafe { GetUserDefaultUILanguage() } & 1023 == 17 {
        ja
    } else {
        en
    }
}
fn login(change: Option<bool>) -> Result<bool> {
    unsafe {
        let path = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
        let name = HSTRING::from(APP);
        let mut key = HKEY::default();
        let exe = std::env::current_exe().map_err(|_| E_FAIL)?;
        let value: Vec<u8> = format!("\"{}\"\0", exe.display())
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            path,
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
        .ok()?;
        let result = match change {
            Some(true) => RegSetValueExW(key, &name, None, REG_SZ, Some(&value))
                .ok()
                .map(|_| true),
            Some(false) => RegDeleteValueW(key, &name).ok().map(|_| false),
            None => Ok(RegQueryValueExW(key, &name, None, None, None, None).is_ok()),
        };
        let _ = RegCloseKey(key);
        result
    }
}
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_CLOSE => {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            WM_COMMAND => {
                let _ = PostMessageW(Some(hwnd), ACTION, w, l);
            }
            TRAY if matches!(l.0 as u32, WM_LBUTTONUP | WM_RBUTTONUP) => {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
            }
            WM_DPICHANGED => {
                let r = *(l.0 as *const RECT);
                let _ = MoveWindow(
                    hwnd,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    true,
                );
                let _ = PostMessageW(Some(hwnd), RESIZE, WPARAM(0), LPARAM(0));
            }
            WM_DESTROY => PostQuitMessage(0),
            _ => return DefWindowProcW(hwnd, msg, w, l),
        }
        LRESULT(0)
    }
}
fn msg(h: HWND, m: u32, w: usize, l: isize) -> isize {
    unsafe { SendMessageW(h, m, Some(WPARAM(w)), Some(LPARAM(l))).0 }
}
fn text(h: HWND, s: &str) {
    unsafe {
        let _ = SetWindowTextW(h, &HSTRING::from(s));
    }
}
pub fn run() {
    if settings().is_err() {
        unsafe {
            MessageBoxW(
                None,
                &HSTRING::from(tr("設定を開けません。", "Cannot open settings.")),
                &HSTRING::from(APP),
                MB_ICONERROR,
            );
        }
    }
}
fn settings() -> Result<()> {
    unsafe {
        let user = GetModuleHandleW(w!("user32.dll"))?;
        if let Some(ptr) = GetProcAddress(user, windows::core::s!("SetProcessDpiAwarenessContext"))
        {
            let set: unsafe extern "system" fn(DPI_AWARENESS_CONTEXT) -> windows::core::BOOL =
                std::mem::transmute(ptr);
            if !set(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).as_bool() {
                let _ = set(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE);
            }
        } else {
            let _ = SetProcessDPIAware();
        }
        let name = HSTRING::from(APP);
        let _single = CreateMutexW(None, false, &name)?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(h) = FindWindowW(&name, None) {
                let _ = ShowWindow(h, SW_RESTORE);
                let _ = SetForegroundWindow(h);
            }
            return Ok(());
        }
        #[cfg(debug_assertions)]
        if std::env::args().any(|x| x == "--test-source")
            && std::env::args().any(|x| x == "--loopback")
        {
            let (_keep_alive, rx) = channel();
            run_server(Shared::default(), rx, 0);
            return Ok(());
        }
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let icon = LoadIconW(None, IDI_APPLICATION)?;
        let class = WNDCLASSW {
            hInstance: instance,
            lpszClassName: windows::core::PCWSTR(name.as_ptr()),
            lpfnWndProc: Some(proc),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: icon,
            hbrBackground: GetSysColorBrush(COLOR_BTNFACE),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err(E_FAIL.into());
        }
        let win = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            &name,
            &name,
            WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            500,
            450,
            None,
            None,
            Some(instance),
            None,
        )?;
        let mut tray = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as _,
            hWnd: win,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: TRAY,
            hIcon: icon,
            ..Default::default()
        };
        tray.szTip[..name.len()].copy_from_slice(&name);
        Shell_NotifyIconW(NIM_ADD, &tray).ok()?;
        let restart = RegisterWindowMessageW(w!("TaskbarCreated"));
        let items = [
            (w!("STATIC"), "", [20, 16, 300, 44], 0),
            (
                w!("BUTTON"),
                tr("接続を切る", "Disconnect"),
                [328, 16, 132, 34],
                0,
            ),
            (
                w!("BUTTON"),
                tr("iPhone を追加", "Add iPhone"),
                [20, 66, 156, 38],
                0,
            ),
            (w!("STATIC"), "", [190, 70, 270, 36], 0),
            (
                w!("STATIC"),
                tr("登録済みの iPhone", "Paired iPhones"),
                [20, 214, 300, 24],
                0,
            ),
            (
                w!("LISTBOX"),
                "",
                [20, 242, 300, 108],
                WS_BORDER.0 | WS_VSCROLL.0 | LBS_NOINTEGRALHEIGHT as u32,
            ),
            (
                w!("BUTTON"),
                tr("登録を解除", "Remove"),
                [328, 242, 132, 34],
                0,
            ),
            (
                w!("BUTTON"),
                tr("ログイン時に起動", "Start at sign-in"),
                [20, 362, 244, 32],
                BS_AUTOCHECKBOX as u32,
            ),
            (
                w!("BUTTON"),
                tr(
                    "スクロールとピンチにホイールを使う",
                    "Use the mouse wheel for scrolling and zooming",
                ),
                [20, 398, 440, 32],
                BS_AUTOCHECKBOX as u32,
            ),
            (w!("BUTTON"), tr("終了", "Quit"), [328, 446, 132, 34], 0),
            (w!("STATIC"), "", [20, 114, 440, 44], 0),
            (
                w!("STATIC"),
                tr("iPhone の6桁の番号", "6-digit code on iPhone"),
                [20, 170, 180, 30],
                0,
            ),
            (
                w!("EDIT"),
                "",
                [204, 166, 108, 32],
                WS_BORDER.0 | ES_NUMBER as u32,
            ),
            (w!("BUTTON"), tr("登録", "Pair"), [328, 164, 132, 36], 0),
            (
                w!("BUTTON"),
                tr("クリップボード", "Clipboard"),
                [272, 362, 188, 32],
                BS_AUTOCHECKBOX as u32,
            ),
            (
                w!("BUTTON"),
                tr("ファイルの受け取り", "Receive files"),
                [20, 434, 300, 32],
                BS_AUTOCHECKBOX as u32,
            ),
        ];
        let mut h = vec![];
        for (id, (kind, label, _, style)) in items.iter().enumerate() {
            let tab = if matches!(id, 0 | 3 | 4 | 10 | 11) {
                WINDOW_STYLE(0)
            } else {
                WS_TABSTOP
            };
            h.push(CreateWindowExW(
                WINDOW_EX_STYLE(0),
                *kind,
                &HSTRING::from(*label),
                WS_CHILD
                    | tab
                    | WINDOW_STYLE(*style)
                    | if !(10..14).contains(&id) {
                        WS_VISIBLE
                    } else {
                        WINDOW_STYLE(0)
                    },
                0,
                0,
                1,
                1,
                Some(win),
                Some(HMENU((100 + id) as *mut _)),
                Some(instance),
                None,
            )?)
        }
        let mut font = HFONT::default();
        let mut layout = || {
            let dpi = if let Some(ptr) = GetProcAddress(user, windows::core::s!("GetDpiForWindow"))
            {
                let get: unsafe extern "system" fn(HWND) -> u32 = std::mem::transmute(ptr);
                get(win) as i32
            } else {
                (crate::input::scale() * 96.) as i32
            };
            let px = |x: i32| x * dpi / 96;
            let old = font;
            font = CreateFontW(
                -px(16),
                0,
                0,
                0,
                400,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                w!("Segoe UI"),
            );
            let _ = SetWindowPos(win, None, 0, 0, px(500), px(540), SWP_NOMOVE | SWP_NOZORDER);
            for (handle, (_, _, [x, y, w, height], _)) in h.iter().zip(items) {
                msg(*handle, WM_SETFONT, font.0 as usize, 1);
                let _ = MoveWindow(*handle, px(x), px(y), px(w), px(height), true);
            }
            if !old.0.is_null() {
                let _ = DeleteObject(old.into());
            }
        };
        layout();
        msg(h[12], EM_SETLIMITTEXT, 7, 0);
        msg(h[7], BM_SETCHECK, login(None).unwrap_or(false) as usize, 0);
        let _ = ShowWindow(win, SW_SHOW);
        SetTimer(Some(win), 1, 200, None);
        let view = Shared::default();
        let (tx, rx) = channel();
        let v = view.clone();
        let owner = win.0 as isize;
        let worker = thread::spawn(move || run_server(v, rx, owner));
        let mut previous = View::default();
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            match message.message {
                WM_TIMER => {
                    let v = view.lock().unwrap().clone();
                    for (index, checked) in [(14, v.clipboard), (15, v.files)] {
                        let _ = EnableWindow(h[index], v.store_loaded);
                        msg(h[index], BM_SETCHECK, checked as usize, 0);
                    }
                    let status = if v.bind_error {
                        tr("ポート 47600 を使えません", "Port 47600 is unavailable").into()
                    } else if v.error {
                        tr(
                            "登録情報を保存または読込できません",
                            "Cannot access saved devices",
                        )
                        .into()
                    } else if let Some(n) = &v.active {
                        format!("{}  {}", tr("接続中", "Connected"), n.replace('&', "&&"))
                    } else if v.ready {
                        tr("接続待ち", "Ready to connect").into()
                    } else {
                        tr("Tailscale の接続待ち", "Waiting for Tailscale").into()
                    };
                    text(h[0], &status);
                    let _ = EnableWindow(h[1], v.active.is_some());
                    let _ = EnableWindow(h[2], v.store_loaded || v.pair.is_some());
                    if previous.pair != v.pair {
                        text(
                            h[2],
                            if v.pair.is_some() {
                                tr("キャンセル", "Cancel")
                            } else {
                                items[2].1
                            },
                        );
                        text(
                            h[3],
                            &v.pair
                                .as_ref()
                                .map(|t| {
                                    format!(
                                        "{}  {:02}:{:02}",
                                        tr("受付中", "Pairing open"),
                                        t / 60,
                                        t % 60
                                    )
                                })
                                .unwrap_or_default(),
                        );
                    }
                    if v.prompt != previous.prompt
                        || v.registered != previous.registered
                        || v.wrong_code != previous.wrong_code
                    {
                        let label = if let Some(prompt) = &v.prompt {
                            let name = prompt.name.replace('&', "&&");
                            if prompt.replacing {
                                if tr("ja", "en") == "ja" {
                                    format!("登録済みの {name} を置き換えます")
                                } else {
                                    format!("Replace the pairing for {name}")
                                }
                            } else {
                                format!("{}  {name}", tr("登録する端末", "Device to pair"))
                            }
                        } else if let Some(device) = &v.registered {
                            let name = device.replace('&', "&&");
                            if tr("ja", "en") == "ja" {
                                format!("{name} を登録しました")
                            } else {
                                format!("Paired {name}")
                            }
                        } else if v.wrong_code {
                            tr(
                                "番号が違います。「iPhone を追加」でやり直してください。",
                                "Incorrect code. Select Add iPhone to try again.",
                            )
                            .into()
                        } else {
                            String::new()
                        };
                        text(h[10], &label);
                        let _ = ShowWindow(h[10], if label.is_empty() { SW_HIDE } else { SW_SHOW });
                        for handle in &h[11..=13] {
                            let _ = ShowWindow(
                                *handle,
                                if v.prompt.is_some() { SW_SHOW } else { SW_HIDE },
                            );
                        }
                        text(h[12], "");
                        let _ = EnableWindow(h[13], v.prompt.is_some());
                        if v.prompt.is_some() && v.prompt != previous.prompt {
                            let _ = ShowWindow(win, SW_RESTORE);
                            if !SetForegroundWindow(win).as_bool() {
                                let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
                                let _ = SetWindowPos(win, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
                                let _ = SetWindowPos(win, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags);
                                let _ = FlashWindow(win, true);
                            }
                            let _ = SetFocus(Some(h[12]));
                        }
                    }
                    if v.devices != previous.devices {
                        msg(h[5], LB_RESETCONTENT, 0, 0);
                        for (_, n) in &v.devices {
                            let name = HSTRING::from(n);
                            msg(h[5], LB_ADDSTRING, 0, name.as_ptr() as isize);
                        }
                    }
                    let _ = EnableWindow(h[6], msg(h[5], LB_GETCURSEL, 0, 0) >= 0);
                    msg(h[8], BM_SETCHECK, v.wheel as usize, 0);
                    previous = v;
                }
                ACTION if message.wParam.0 >> 16 == 0 => match message.wParam.0 {
                    101 => {
                        let _ = tx.send(Command::Disconnect);
                    }
                    102 => {
                        let _ = tx.send(Command::Pair);
                    }
                    106 => {
                        if let Some((id, n)) =
                            previous.devices.get(msg(h[5], LB_GETCURSEL, 0, 0) as usize)
                            && MessageBoxW(
                                Some(win),
                                &HSTRING::from(format!(
                                    "{}\n{}",
                                    tr("登録を解除しますか？", "Remove this iPhone?"),
                                    n
                                )),
                                &name,
                                MB_YESNO | MB_DEFBUTTON2,
                            ) == IDYES
                        {
                            let _ = tx.send(Command::Revoke(id.clone()));
                        }
                    }
                    107 => {
                        if login(Some(msg(h[7], BM_GETCHECK, 0, 0) == 1)).is_err() {
                            msg(h[7], BM_SETCHECK, login(None).unwrap_or(false) as usize, 0);
                            MessageBoxW(
                                Some(win),
                                &HSTRING::from(tr(
                                    "設定を保存できません。",
                                    "Cannot save setting.",
                                )),
                                &name,
                                MB_ICONERROR,
                            );
                        }
                    }
                    108 => {
                        let _ = tx.send(Command::Wheel(msg(h[8], BM_GETCHECK, 0, 0) == 1));
                    }
                    114 => {
                        let _ = tx.send(Command::Clipboard(msg(h[14], BM_GETCHECK, 0, 0) == 1));
                    }
                    115 => {
                        let _ = tx.send(Command::Files(msg(h[15], BM_GETCHECK, 0, 0) == 1));
                    }
                    109 => break,
                    113 => {
                        if let Some(prompt) = &previous.prompt {
                            let mut buf = [0; 8];
                            let len = GetWindowTextW(h[12], &mut buf) as usize;
                            let code = String::from_utf16_lossy(&buf[..len]);
                            let _ = EnableWindow(h[13], false);
                            let _ = tx.send(Command::Submit(prompt.peer, code));
                        }
                    }
                    _ => {}
                },
                RESIZE => layout(),
                m if m == restart => {
                    let _ = Shell_NotifyIconW(NIM_ADD, &tray);
                }
                _ => {
                    if !IsDialogMessageW(win, &message).as_bool() {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
            }
        }
        let _ = tx.send(Command::Quit);
        let _ = worker.join();
        let _ = Shell_NotifyIconW(NIM_DELETE, &tray);
        let _ = DestroyWindow(win);
        let _ = DeleteObject(font.into());
        Ok(())
    }
}
use crate::host::run as run_server;
