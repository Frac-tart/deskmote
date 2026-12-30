use crate::{feature_logic::Region, protocol::Source};
use serde_json::{Value, json};
use windows::{
    Graphics::{
        Capture::*,
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        SizeInt32,
    },
    Win32::{
        Foundation::*,
        Graphics::{Direct3D::*, Direct3D11::*, Dwm::*, Dxgi::IDXGIDevice, Gdi::*},
        System::{
            Threading::*,
            WinRT::{
                Direct3D11::*, Graphics::Capture::*, RO_INIT_MULTITHREADED, RoInitialize,
                RoUninitialize,
            },
        },
        UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
    },
    core::{Interface, PCWSTR, PWSTR, Result, factory},
};

pub fn supported() -> bool {
    unsafe {
        if RoInitialize(RO_INIT_MULTITHREADED).is_err() {
            return false;
        }
        let value = GraphicsCaptureSession::IsSupported().unwrap_or(false)
            && factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().is_ok();
        RoUninitialize();
        value
    }
}

fn pid(window: HWND) -> u32 {
    let mut process = 0;
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut process));
    }
    process
}

fn bounds(window: HWND) -> Option<RECT> {
    unsafe {
        if !IsWindow(Some(window)).as_bool()
            || !IsWindowVisible(window).as_bool()
            || IsIconic(window).as_bool()
        {
            return None;
        }
        let mut rect = RECT::default();
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(window, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4);
        if cloaked != 0 {
            return None;
        }
        if DwmGetWindowAttribute(
            window,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            size_of::<RECT>() as u32,
        )
        .is_err()
        {
            GetWindowRect(window, &mut rect).ok()?;
        }
        (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
    }
}

fn title(window: HWND) -> String {
    let mut buffer = [0u16; 401];
    let count = unsafe { GetWindowTextW(window, &mut buffer) };
    String::from_utf16_lossy(&buffer[..count.max(0) as usize])
        .chars()
        .take(200)
        .collect()
}

fn app_name(process: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process).ok()?;
        let mut buffer = [0u16; 1024];
        let mut len = buffer.len() as u32;
        let result = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(handle);
        result.ok()?;
        let path = String::from_utf16_lossy(&buffer[..len as usize]);
        Some(
            path.rsplit('\\')
                .next()?
                .trim_end_matches(".exe")
                .chars()
                .take(200)
                .collect(),
        )
    }
}

fn enumerate(mut visit: impl FnMut(HWND) -> bool) {
    unsafe extern "system" fn callback<F: FnMut(HWND) -> bool>(
        window: HWND,
        param: LPARAM,
    ) -> windows::core::BOOL {
        unsafe { (&mut *(param.0 as *mut F))(window).into() }
    }
    fn invoke<F: FnMut(HWND) -> bool>(visit: &mut F) {
        unsafe {
            let _ = EnumWindows(Some(callback::<F>), LPARAM(visit as *mut F as isize));
        }
    }
    invoke(&mut visit);
}

fn eligible(window: HWND) -> bool {
    unsafe {
        let style = GetWindowLongPtrW(window, GWL_EXSTYLE) as u32;
        pid(window) != GetCurrentProcessId()
            && style & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) == 0
            && GetWindow(window, GW_OWNER).is_err()
            && bounds(window).is_some()
            && !title(window).is_empty()
    }
}

pub fn list() -> Vec<Value> {
    let mut result = Vec::new();
    enumerate(|window| {
        if eligible(window)
            && let Some(rect) = bounds(window)
        {
            let scale = dpi(window);
            let app = app_name(pid(window)).unwrap_or_default();
            result.push(json!({"id": window.0 as usize as u32, "app": app, "title": title(window),
                "width": f64::from(rect.right - rect.left)/scale, "height": f64::from(rect.bottom - rect.top)/scale}));
        }
        result.len() < 100
    });
    result
}

fn dpi(window: HWND) -> f64 {
    unsafe { f64::from(GetDpiForWindow(window).max(96)) / 96. }
}

pub fn refresh_rate(window: Option<HWND>) -> i64 {
    unsafe {
        let monitor = MonitorFromWindow(window.unwrap_or_default(), MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(monitor, &raw mut info.monitorInfo).as_bool() {
            return 60;
        }
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if EnumDisplaySettingsW(
            PCWSTR(info.szDevice.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
        )
        .as_bool()
            && mode.dmDisplayFrequency > 1
        {
            return i64::from(mode.dmDisplayFrequency).min(120);
        }
        60
    }
}

const PIXEL_FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

pub struct Capture {
    pub window: HWND,
    id: u32,
    process: u32,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    interop_device: IDirect3DDevice,
    stage: Option<(u32, u32, ID3D11Texture2D)>,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: SizeInt32,
}
impl Capture {
    pub fn open(id: u32) -> Result<Self> {
        let mut found = None;
        enumerate(|window| {
            if window.0 as usize as u32 == id && eligible(window) {
                found = Some(window);
                return false;
            }
            true
        });
        let window = found.ok_or(E_FAIL)?;
        unsafe {
            if !SetForegroundWindow(window).as_bool() {
                let _ = SetWindowPos(window, Some(HWND_TOP), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            }
            let item = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?
                .CreateForWindow::<GraphicsCaptureItem>(window)?;
            let size = item.Size()?;
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device = device.ok_or(E_FAIL)?;
            let interop_device: IDirect3DDevice =
                CreateDirect3D11DeviceFromDXGIDevice(&device.cast::<IDXGIDevice>()?)?.cast()?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &interop_device,
                PIXEL_FORMAT,
                2,
                size,
            )?;
            let session = pool.CreateCaptureSession(&item)?;
            session.SetIsCursorCaptureEnabled(true)?;
            session.StartCapture()?;
            Ok(Self {
                window,
                id,
                process: pid(window),
                device,
                context: context.ok_or(E_FAIL)?,
                interop_device,
                stage: None,
                pool,
                session,
                size,
            })
        }
    }

    pub fn source(&self) -> Source {
        Source::Window { id: self.id }
    }

    pub fn read(&mut self, pixels: &mut Vec<u8>) -> Result<Option<(Region, bool)>> {
        let rect = bounds(self.window)
            .filter(|_| pid(self.window) == self.process)
            .ok_or(E_FAIL)?;
        let mut combined = rect;
        let mut popup = false;
        // Owned dialogs and menus can be separate compositor surfaces.
        enumerate(|other| {
            if other != self.window && pid(other) == self.process {
                let owned = unsafe { GetAncestor(other, GA_ROOTOWNER) == self.window };
                let mut class = [0u16; 16];
                let menu = unsafe { GetClassNameW(other, &mut class) == 6 }
                    && class[..6] == [35, 51, 50, 55, 54, 56]
                    && unsafe { GetAncestor(GetForegroundWindow(), GA_ROOTOWNER) == self.window };
                if (owned || menu)
                    && let Some(b) = bounds(other)
                {
                    popup = true;
                    combined.left = combined.left.min(b.left);
                    combined.top = combined.top.min(b.top);
                    combined.right = combined.right.max(b.right);
                    combined.bottom = combined.bottom.max(b.bottom);
                }
            }
            true
        });
        let scale = dpi(self.window);
        if popup && unsafe { GetAncestor(GetForegroundWindow(), GA_ROOTOWNER) == self.window } {
            let region = region(combined, scale);
            let latest = crop(region)?;
            let changed = *pixels != latest;
            *pixels = latest;
            return Ok(Some((region, changed)));
        }

        unsafe {
            let Ok(frame) = self.pool.TryGetNextFrame() else {
                return Ok(None);
            };
            let size = frame.ContentSize()?;
            if size.Width <= 0 || size.Height <= 0 {
                return Ok(None);
            }
            if size.Width != self.size.Width || size.Height != self.size.Height {
                drop(frame);
                self.pool
                    .Recreate(&self.interop_device, PIXEL_FORMAT, 2, size)?;
                self.size = size;
                return Ok(None);
            }
            let texture: ID3D11Texture2D = frame
                .Surface()?
                .cast::<IDirect3DDxgiInterfaceAccess>()?
                .GetInterface()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            let w = (size.Width as u32).min(desc.Width);
            let h = (size.Height as u32).min(desc.Height);
            if self
                .stage
                .as_ref()
                .is_none_or(|(w, h, _)| *w != desc.Width || *h != desc.Height)
            {
                desc.Usage = D3D11_USAGE_STAGING;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                desc.BindFlags = 0;
                desc.MiscFlags = 0;
                let mut stage = None;
                self.device.CreateTexture2D(&desc, None, Some(&mut stage))?;
                self.stage = Some((desc.Width, desc.Height, stage.ok_or(E_FAIL)?));
            }
            let stage = &self.stage.as_ref().ok_or(E_FAIL)?.2;
            self.context.CopyResource(stage, &texture);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(stage, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let stride = map.RowPitch as usize;
            let data = std::slice::from_raw_parts(map.pData.cast::<u8>(), stride * h as usize);
            let row_bytes = w as usize * 4;
            let len = row_bytes * h as usize;
            let mut changed = pixels.len() != len;
            pixels.resize(len, 0);
            for (row, src) in pixels
                .chunks_exact_mut(row_bytes)
                .zip(data.chunks_exact(stride))
            {
                let src = &src[..row_bytes];
                changed |= row != src;
                row.copy_from_slice(src);
            }
            self.context.Unmap(stage, 0);
            Ok(Some((
                Region {
                    w: w as i32,
                    h: h as i32,
                    ..region(rect, scale)
                },
                changed,
            )))
        }
    }

    pub fn current_region(&self, old: Region) -> Region {
        bounds(self.window).map_or(old, |rect| Region {
            scale: dpi(self.window),
            ..region(rect, old.scale)
        })
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
fn region(rect: RECT, scale: f64) -> Region {
    Region {
        x: rect.left,
        y: rect.top,
        w: rect.right - rect.left,
        h: rect.bottom - rect.top,
        scale,
    }
}
fn crop(r: Region) -> Result<Vec<u8>> {
    let len = r.w as usize * r.h as usize * 4;
    if len > 128 * 1024 * 1024 {
        return Err(E_FAIL.into());
    }
    unsafe {
        let screen = GetDC(None);
        let memory = CreateCompatibleDC(Some(screen));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: r.w,
                biHeight: -r.h,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let result = CreateDIBSection(Some(memory), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            .and_then(|bitmap| {
                let old = SelectObject(memory, bitmap.into());
                let captured = BitBlt(
                    memory,
                    0,
                    0,
                    r.w,
                    r.h,
                    Some(screen),
                    r.x,
                    r.y,
                    SRCCOPY | CAPTUREBLT,
                );
                let pixels = captured.map(|()| {
                    let _ = GdiFlush();
                    let mut cursor = CURSORINFO {
                        cbSize: size_of::<CURSORINFO>() as u32,
                        ..Default::default()
                    };
                    if GetCursorInfo(&mut cursor).is_ok() && cursor.flags == CURSOR_SHOWING {
                        let mut icon = ICONINFO::default();
                        if GetIconInfo(HICON(cursor.hCursor.0), &mut icon).is_ok() {
                            let _ = DrawIconEx(
                                memory,
                                cursor.ptScreenPos.x - r.x - icon.xHotspot as i32,
                                cursor.ptScreenPos.y - r.y - icon.yHotspot as i32,
                                HICON(cursor.hCursor.0),
                                0,
                                0,
                                0,
                                None,
                                DI_NORMAL,
                            );
                            let _ = DeleteObject(icon.hbmMask.into());
                            let _ = DeleteObject(icon.hbmColor.into());
                        }
                    }
                    let _ = GdiFlush();
                    std::slice::from_raw_parts(bits.cast::<u8>(), len).to_vec()
                });
                SelectObject(memory, old);
                let _ = DeleteObject(bitmap.into());
                pixels
            });
        let _ = DeleteDC(memory);
        ReleaseDC(None, screen);
        result
    }
}
