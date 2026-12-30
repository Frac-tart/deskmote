use crate::{
    encoder::Encoder,
    fast::set_rect,
    geometry::*,
    host::PollTimer,
    input::{cursor, scale},
    protocol::*,
    video_scale::Scaler,
};
use crate::{feature_logic::Region, window_capture};
use serde_json::json;
use std::{
    sync::{Arc, Mutex, mpsc::*},
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{
            Direct3D::*,
            Direct3D11::*,
            Dxgi::{Common::DXGI_FORMAT_B8G8R8A8_UNORM, *},
        },
        Media::MediaFoundation::*,
        System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
    },
    core::{Interface, Result},
};
pub enum Control {
    Stream(Config),
    Ack(u32),
    Restart,
    Source(Source),
    Viewport(Viewport),
}
pub type SharedRegion = Arc<Mutex<Option<Region>>>;

#[derive(Clone)]
pub struct SharedTuning(Arc<Mutex<Tuning>>);
#[derive(Clone, Copy)]
struct Tuning {
    budget: i64,
    blocked: bool,
    fast: bool,
}
impl Default for SharedTuning {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Tuning {
            budget: 1_270_000,
            blocked: false,
            fast: false,
        })))
    }
}
impl SharedTuning {
    pub fn store(&self, budget: i64, blocked: bool, fast: bool) {
        *self.0.lock().unwrap() = Tuning {
            budget,
            blocked,
            fast,
        };
    }
}

const LEVELS: [usize; 6] = [640, 960, 1280, 1600, 1920, 2560];

struct Layout {
    rect: [f32; 4],
    crop: RECT,
    size: (usize, usize),
}

impl Screen {
    fn layout(&self, viewport: Option<Viewport>, width: i64, level: usize) -> Layout {
        let scale = self.scale;
        let (sw, sh) = (self.w as f64 / scale, self.h as f64 / scale);
        let mut bounds = [0., 0., sw, sh];
        let mut limit = scale;
        if let Some(viewport) = viewport {
            let Rect {
                x,
                y,
                width,
                height,
            } = viewport.rect;
            if width > 0.
                && height > 0.
                && width <= 100000.
                && height <= 100000.
                && viewport.pixel_width > 0
                && viewport.pixel_height > 0
                && (x + width).min(sw) - x.max(0.) >= 1.
                && (y + height).min(sh) - y.max(0.) >= 1.
            {
                bounds = [
                    (x - width * 0.15).max(0.),
                    (y - height * 0.15).max(0.),
                    (x + width * 1.15).min(sw),
                    (y + height * 1.15).min(sh),
                ];
                limit = limit
                    .min(viewport.pixel_width as f64 / width)
                    .min(viewport.pixel_height as f64 / height);
            }
        }
        let [x, y, right, bottom] = bounds;
        let crop = RECT {
            left: (x * scale).floor() as i32,
            top: (y * scale).floor() as i32,
            right: ((right * scale).ceil() as i32).min(self.w as i32),
            bottom: ((bottom * scale).ceil() as i32).min(self.h as i32),
        };
        let x = f64::from(crop.left) / scale;
        let y = f64::from(crop.top) / scale;
        let w = f64::from(crop.right - crop.left) / scale;
        let h = f64::from(crop.bottom - crop.top) / scale;
        let ratio = limit.min((width as f64).min(LEVELS[level] as f64) / w.max(h));
        let even = |v: f64| ((v as usize) & !1).max(2);
        Layout {
            rect: [x as f32, y as f32, w as f32, h as f32],
            crop,
            size: (even(w * ratio), even(h * ratio)),
        }
    }
}

pub fn refresh_rate() -> i64 {
    window_capture::refresh_rate(None)
}

type Output = SyncSender<Vec<u8>>;
fn send(to: &Output, v: serde_json::Value) -> Result<()> {
    to.send(json_frame(v)).map_err(|_| E_ABORT.into())
}
struct Desktop {
    dup: IDXGIOutputDuplication,
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    stage: Option<ID3D11Texture2D>,
    texture: Option<ID3D11Texture2D>,
    rotation: i32,
    shape: Option<(DXGI_OUTDUPL_POINTER_SHAPE_INFO, Vec<u8>)>,
    visible: bool,
}
struct Screen {
    w: usize,
    h: usize,
    scale: f64,
    pixels: Vec<u8>,
    dirty: bool,
    position: Option<(f64, f64)>,
    last: Vec<u8>,
}
impl Desktop {
    fn open() -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            for i in 0.. {
                let adapter = factory.EnumAdapters1(i)?;
                let mut j = 0;
                while let Ok(o) = adapter.EnumOutputs(j) {
                    j += 1;
                    let desc = o.GetDesc()?;
                    if !desc.AttachedToDesktop.as_bool()
                        || desc.DesktopCoordinates.left != 0
                        || desc.DesktopCoordinates.top != 0
                    {
                        continue;
                    }
                    let mut dev = None;
                    let mut ctx = None;
                    D3D11CreateDevice(
                        &adapter,
                        D3D_DRIVER_TYPE_UNKNOWN,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut dev),
                        None,
                        Some(&mut ctx),
                    )?;
                    let device = dev.ok_or(E_FAIL)?;
                    let dup = o.cast::<IDXGIOutput1>()?.DuplicateOutput(&device)?;
                    return Ok(Self {
                        dup,
                        device,
                        ctx: ctx.ok_or(E_FAIL)?,
                        stage: None,
                        texture: None,
                        rotation: desc.Rotation.0,
                        shape: None,
                        visible: false,
                    });
                }
            }
            Err(E_FAIL.into())
        }
    }
    fn read(&mut self, screen: &mut Screen) -> Result<()> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res = None;
            if let Err(e) = self.dup.AcquireNextFrame(0, &mut info, &mut res) {
                return if e.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    Ok(())
                } else {
                    Err(e)
                };
            }
            let result = self.copy(screen, info, res);
            self.dup.ReleaseFrame()?;
            result
        }
    }
    fn copy(
        &mut self,
        s: &mut Screen,
        info: DXGI_OUTDUPL_FRAME_INFO,
        res: Option<IDXGIResource>,
    ) -> Result<()> {
        unsafe {
            if info.LastMouseUpdateTime != 0 {
                self.visible = info.PointerPosition.Visible.as_bool()
            }
            if info.PointerShapeBufferSize > 0 {
                let mut bytes = vec![0; info.PointerShapeBufferSize as usize];
                let mut shape = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
                self.dup.GetFramePointerShape(
                    info.PointerShapeBufferSize,
                    bytes.as_mut_ptr().cast(),
                    &mut 0,
                    &mut shape,
                )?;
                self.shape = Some((shape, bytes))
            }
            if info.LastPresentTime == 0 && !s.pixels.is_empty() {
                return Ok(());
            }
            let tex = res.ok_or(E_FAIL)?.cast::<ID3D11Texture2D>()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            if self.rotation <= 1 && desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM {
                if self.texture.is_none() {
                    let capture = D3D11_TEXTURE2D_DESC {
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: 0,
                        CPUAccessFlags: 0,
                        MiscFlags: 0,
                        ..desc
                    };
                    self.device
                        .CreateTexture2D(&capture, None, Some(&mut self.texture))?;
                }
                self.ctx
                    .CopyResource(self.texture.as_ref().ok_or(E_FAIL)?, &tex);
            }
            if self.stage.is_none() {
                desc.Usage = D3D11_USAGE_STAGING;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                desc.BindFlags = 0;
                desc.MiscFlags = 0;
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut self.stage))?
            }
            let staging = self.stage.as_ref().ok_or(E_FAIL)?;
            self.ctx.CopyResource(staging, &tex);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let (w, h) = (desc.Width as usize, desc.Height as usize);
            (s.w, s.h) = if matches!(self.rotation, 2 | 4) {
                (h, w)
            } else {
                (w, h)
            };
            let stride = map.RowPitch as usize;
            let raw = std::slice::from_raw_parts(map.pData.cast::<u8>(), stride * h);
            s.pixels.resize(w * h * 4, 0);
            for (y, row) in s.pixels.chunks_exact_mut(s.w * 4).enumerate() {
                if self.rotation <= 1 {
                    row.copy_from_slice(&raw[stride * y..stride * y + w * 4])
                } else {
                    for (x, p) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let (sx, sy) = source(x, y, w, h, self.rotation);
                        let i = sy * stride + sx * 4;
                        p.copy_from_slice(&raw[i..i + 4])
                    }
                }
            }
            self.ctx.Unmap(staging, 0);
            s.dirty = true;
            Ok(())
        }
    }
}
impl Screen {
    fn pointer(
        &mut self,
        desktop: Option<&Desktop>,
        region: Option<Region>,
        to: &Output,
    ) -> Result<()> {
        let p = if desktop.is_some() || region.is_some() {
            cursor()
        } else {
            POINT { x: 960, y: 540 }
        };
        let d = self.scale;
        let (x, y) = region.map_or((p.x as f64 / d, p.y as f64 / d), |r| r.local(p.x, p.y));
        if self.position != Some((x, y)) {
            send(to, json!({"cursor":{"x":x,"y":y}}))?;
            self.position = Some((x, y));
        }
        let (w, h, hot, bytes) = if let Some(desk) = desktop {
            if let Some((a, b)) = desk.shape.as_ref().filter(|_| desk.visible) {
                let w = a.Width as usize;
                let h = a.Height as usize / if a.Type == 1 { 2 } else { 1 };
                let hot = a.HotSpot;
                let pixels = rgba(a.Type, w, h, a.Pitch as usize, b, |x, y| {
                    let x = (p.x - hot.x + x as i32).clamp(0, self.w as i32 - 1) as usize;
                    let y = (p.y - hot.y + y as i32).clamp(0, self.h as i32 - 1) as usize;
                    let i = 4 * (y * self.w + x);
                    [self.pixels[i + 2], self.pixels[i + 1], self.pixels[i]]
                })
                .ok_or(E_FAIL)?;
                (w, h, hot, pixels)
            } else {
                (1, 1, POINT::default(), vec![0; 4])
            }
        } else if region.is_some() {
            (1, 1, POINT::default(), vec![0; 4])
        } else {
            (8, 8, POINT::default(), vec![255; 256])
        };
        let mut signature = bytes.clone();
        signature.extend(hot.x.to_le_bytes());
        signature.extend(hot.y.to_le_bytes());
        signature.extend(w.to_le_bytes());
        signature.extend(d.to_le_bytes());
        if signature != self.last {
            let image = png(w as u32, h as u32, &bytes).ok_or(E_FAIL)?;
            send(
                to,
                json!({"cursorImage":{"png":b64(&image),"width":(w as f64/d).max(1.),"height":(h as f64/d).max(1.),"hotX":hot.x as f64/d,"hotY":hot.y as f64/d}}),
            )?;
            self.last = signature
        }
        Ok(())
    }
}
pub fn run(
    test: bool,
    rx: Receiver<Control>,
    to: Output,
    region: SharedRegion,
    tuning: SharedTuning,
) {
    unsafe {
        if RoInitialize(RO_INIT_MULTITHREADED).is_err() {
            return;
        }
        if MFStartup(MF_VERSION, MFSTARTUP_LITE).is_ok() {
            let mut window = Window::default();
            let mut config = Config::default();
            loop {
                match stream(test, &rx, &to, &mut window, &mut config, &region, &tuning) {
                    Ok(()) => break,
                    Err(e) if e.code() == E_ABORT => break,
                    _ => {
                        let was_window = region.lock().unwrap().take().is_some();
                        if was_window
                            && send(&to, json!({"source":{"_0":Source::Display {}}})).is_err()
                        {
                            break;
                        }
                        window.restart();
                        if send(
                            &to,
                            json!({"permission":{"screen":false,"accessibility":true}}),
                        )
                        .is_err()
                        {
                            break;
                        }
                        thread::sleep(Duration::from_secs(1))
                    }
                }
            }
            let _ = MFShutdown();
        } else {
            let _ = send(
                &to,
                json!({"permission":{"screen":false,"accessibility":true}}),
            );
        }
        RoUninitialize()
    }
}
fn stream(
    test: bool,
    rx: &Receiver<Control>,
    to: &Output,
    window: &mut Window,
    c: &mut Config,
    shared: &SharedRegion,
    tuning: &SharedTuning,
) -> Result<()> {
    let mut desktop = None;
    let mut screen = Screen {
        w: 1920,
        h: 1080,
        scale: 0.,
        pixels: vec![],
        dirty: true,
        position: None,
        last: vec![],
    };
    let mut encoder = None;
    let mut encoder_size = (0, 0);
    let mut scaler = None;
    let mut viewport = None;
    let mut force = true;
    let mut floor: f64 = 46.;
    let mut applied_floor = None;
    let mut applied_rate = 0;
    let mut level = LEVELS.len() - 1;
    let mut fallback = LEVELS.len() - 1;
    let mut spare = None;
    let mut average = 0.;
    let mut last_change = Instant::now();
    let mut refinement = 0;
    let mut actual = Config::default();
    let mut next = Instant::now();
    let mut tick = next;
    let mut refresh_at = next;
    let mut limit = if test { 120 } else { refresh_rate() };
    let mut selected: Option<window_capture::Capture> = None;
    let mut region: Option<Region> = None;
    let mut source_pending = false;
    let mut deadline = next;
    let mut display = None;
    *shared.lock().unwrap() = None;
    let timer = PollTimer::new();
    loop {
        loop {
            match rx.try_recv() {
                Ok(Control::Stream(v)) => *c = v,
                Ok(Control::Viewport(request)) => {
                    viewport = Some(request);
                    screen.dirty = true;
                }
                Ok(Control::Restart) => {
                    force = true;
                    screen.dirty = true;
                    window.restart();
                }
                Ok(Control::Ack(v)) => window.ack(v),
                Ok(Control::Source(source)) if !test => {
                    let replacement = match source {
                        Source::Window { id } => match window_capture::Capture::open(id) {
                            Ok(capture) => Some(capture),
                            Err(_) => {
                                let active = selected
                                    .as_ref()
                                    .map_or(Source::Display {}, |capture| capture.source());
                                send(to, json!({"source":{"_0":active}}))?;
                                continue;
                            }
                        },
                        Source::Display {} => None,
                        Source::VirtualDisplay { .. } => continue,
                    };
                    selected = replacement;
                    scaler = None;
                    viewport = None;
                    desktop = None;
                    source_pending = true;
                    deadline = Instant::now() + Duration::from_secs(2);
                    refresh_at = Instant::now();
                    screen.pixels.clear();
                    region = None;
                    display = None;
                    encoder = None;
                }
                Ok(_) => {}
                Err(TryRecvError::Disconnected) => return Ok(()),
                Err(TryRecvError::Empty) => break,
            }
        }
        let now = Instant::now();
        if !test && now >= refresh_at {
            limit = window_capture::refresh_rate(selected.as_ref().map(|c| c.window));
            refresh_at = now + Duration::from_secs(1);
        }
        let config = Config {
            fps: c.fps.min(limit),
            ..*c
        };
        if actual != config {
            if actual.fps != config.fps {
                encoder = None;
            }
            actual = config;
            fallback = LEVELS.len() - 1;
            screen.dirty = true;
        }
        if now >= tick {
            let was_dirty = screen.dirty;
            screen.dirty = false;
            tick += Duration::from_secs_f64(1. / config.fps as f64);
            if tick <= now {
                tick = now + Duration::from_secs_f64(1. / config.fps as f64);
            }
            if let Some(capture) = &mut selected {
                match capture.read(&mut screen.pixels) {
                    Ok(Some((r, changed))) => {
                        region = Some(r);
                        (screen.w, screen.h) = (r.w as usize, r.h as usize);
                        screen.dirty |= changed;
                    }
                    Ok(None) if !source_pending || now < deadline => {
                        if let Some(r) = region {
                            let moved = capture.current_region(r);
                            region = Some(Region {
                                x: moved.x,
                                y: moved.y,
                                scale: moved.scale,
                                ..r
                            });
                        }
                    }
                    _ => {
                        selected = None;
                        scaler = None;
                        region = None;
                        screen.pixels.clear();
                        display = None;
                        encoder = None;
                        source_pending = true;
                        refresh_at = now;
                    }
                }
            }
            if selected.is_none() && !test {
                if desktop.is_none() {
                    // Notify the client immediately if the selected window went away.
                    if source_pending {
                        send(to, json!({"source":{"_0":Source::Display {}}}))?;
                        source_pending = false;
                        *shared.lock().unwrap() = None;
                    }
                    desktop = Some(Desktop::open()?);
                }
                desktop.as_mut().ok_or(E_FAIL)?.read(&mut screen)?;
            }
            if !test && screen.pixels.is_empty() {
                thread::sleep(Duration::from_millis(2));
                continue;
            }
            let d = if test {
                1.
            } else {
                region.map_or_else(scale, |r| r.scale)
            };
            *shared.lock().unwrap() = region;
            if source_pending {
                let active = selected
                    .as_ref()
                    .map_or(Source::Display {}, |capture| capture.source());
                send(to, json!({"source":{"_0":active}}))?;
                source_pending = false;
                screen.dirty = true;
            }
            if display != Some((screen.w, screen.h, d)) {
                window.restart();
                screen.scale = d;
                display = Some((screen.w, screen.h, d));
                send(
                    to,
                    json!({"display":{"width":screen.w as f64/d,"height":screen.h as f64/d}}),
                )?;
                send(
                    to,
                    json!({"permission":{"screen":true,"accessibility":true}}),
                )?;
                screen.position = None;
                encoder = None;
                screen.dirty = true;
            }
            screen.pointer(desktop.as_ref(), region, to)?;
            if screen.dirty || test {
                last_change = now;
                refinement = 0;
            }
            screen.dirty |= was_dirty;
        }
        let tuning = *tuning.0.lock().unwrap();
        let budget = config.bitrate.min(tuning.budget);
        let still = now.saturating_duration_since(last_change);
        let refine = still >= Duration::from_millis(150 * (refinement + 1))
            && still <= Duration::from_secs(1)
            && refinement < 6;
        if display.is_some()
            && now >= next
            && !tuning.blocked
            && (tuning.fast || window.ready_at(config.fps as u32))
            && (test || screen.dirty || refine)
        {
            let period = Duration::from_secs_f64(1. / config.fps as f64);
            next += period;
            if next <= now {
                next = now + period;
            }
            let moving = LEVELS
                .iter()
                .rposition(|v| (*v * *v) as f64 * 1.3 <= budget as f64)
                .unwrap_or(0)
                .min(fallback);
            if moving < level {
                level = moving;
                spare = None;
            } else if moving > level {
                let since = spare.get_or_insert(now);
                if now.duration_since(*since) >= Duration::from_secs(5) {
                    level = moving;
                    spare = None;
                }
            } else {
                spare = None;
            }
            let Layout {
                rect,
                crop,
                size: (w, h),
            } = screen.layout(viewport, config.max_width, level);
            let target = if refine && !screen.dirty {
                config.bitrate.min(budget * 2)
            } else {
                budget
            };
            let cap = (target * 12 / 800).max(3000) as usize;
            if encoder_size != (w, h) {
                encoder = None;
                encoder_size = (w, h);
            }
            if force
                && let Some(active) = &encoder
                && !Encoder::keyframe(active)
            {
                encoder = None;
            }
            if encoder.is_none() {
                encoder = Some(Encoder::new(
                    w as _,
                    h as _,
                    Config {
                        bitrate: target,
                        ..config
                    },
                )?);
                applied_rate = target;
                applied_floor = None;
                force = true;
            }
            let active = encoder.as_mut().unwrap();
            if applied_rate != target {
                let supported = active.bitrate(target as u32);
                if !supported && target < applied_rate && level > 0 {
                    fallback = level - 1;
                    screen.dirty = true;
                    continue;
                }
                if supported {
                    applied_rate = target;
                }
            }
            let qp = floor as u32;
            if applied_floor.is_none_or(|(last, _)| last != qp) {
                applied_floor = Some((qp, active.floor(qp)));
            }
            let data = if test {
                Vec::new()
            } else {
                let sizes = [screen.w as u32, screen.h as u32, w as u32, h as u32];
                if scaler.as_ref().is_none_or(|s: &Scaler| !s.matches(sizes)) {
                    let device = desktop.as_ref().map(|d| (&d.device, &d.ctx));
                    scaler = Some(Scaler::new(sizes, device)?);
                }
                let texture = desktop.as_ref().and_then(|d| d.texture.as_ref());
                scaler
                    .as_ref()
                    .unwrap()
                    .scale(texture, &screen.pixels, crop)?
            };

            let seq = window.send();
            let result = if test {
                active.encode(seq, &pattern(w, h, seq))
            } else {
                active.encode(seq, &data)
            };
            if result.is_err() {
                window.cancel(seq);
            }
            let Some(mut frame) = result? else {
                window.cancel(seq);
                continue;
            };
            let bytes = frame.len() - 5;
            let over = 6. * (bytes as f64 / cap as f64).log2();
            let share = target as f64 / 8. / config.fps.min(30) as f64;
            average = 0.8 * average + 0.2 * bytes as f64;
            if over > 0. {
                floor = (floor + over).min(51.);
            } else if average > share * 1.1 {
                floor = (floor + 1.).min(51.);
            } else if over < -3. && average < share * 0.8 {
                floor = (floor - if refine { 6. } else { 2. }).max(16.);
            }
            if bytes > cap * 2 || force && frame[25] & 1 == 0 {
                if (floor >= 51. || applied_floor.is_some_and(|(_, ok)| !ok)) && level > 0 {
                    fallback = level - 1;
                }
                window.cancel(seq);
                force = true;
                screen.dirty = true;
                continue;
            }
            set_rect(&mut frame, rect);
            to.send(frame).map_err(|_| E_ABORT)?;
            if tuning.fast {
                // UDP backpressure comes from the pacer, independently of decoder ACK timing.
                window.restart();
            }
            force = false;
            if refine && !screen.dirty {
                refinement += 1;
            }
            screen.dirty = false;
        }
        let sleep = Duration::from_millis(1);
        if let Some(timer) = &timer {
            timer.wait(sleep);
        } else {
            thread::sleep(sleep);
        }
    }
}
