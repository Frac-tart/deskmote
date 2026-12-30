use crate::fast_media::Media;
use crate::{
    audio, fast::*, feature_logic::SendQueue, focus, input, protocol::*, transfers::Transfers,
    video, window_capture,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    io::{ErrorKind, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    os::windows::io::{AsRawSocket, FromRawSocket},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock, mpsc::*},
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::*,
    NetworkManagement::IpHelper::*,
    Networking::WinSock::*,
    Security::Cryptography::*,
    System::{SystemInformation::GetTickCount64, Threading::*},
};

pub const APP: &str = "Deskmote Host";
#[derive(Default)]
pub struct Options {
    pub test: bool,
    local: bool,
    memory: bool,
    #[cfg(debug_assertions)]
    pair_log: Option<PathBuf>,
    #[cfg(debug_assertions)]
    pair_accept: bool,
    #[cfg(debug_assertions)]
    pub log: Option<fs::File>,
}
impl Options {
    fn parse() -> Self {
        #[cfg(debug_assertions)]
        {
            let a: Vec<_> = std::env::args().collect();
            let has = |s: &str| a.iter().any(|x| x == s);
            let val = |s: &str| a.windows(2).find(|v| v[0] == s).map(|v| v[1].clone());
            let test = has("--test-source");
            Self {
                test,
                local: has("--loopback"),
                memory: has("--ephemeral"),
                pair_log: val("--pair-log").map(PathBuf::from),
                pair_accept: has("--pair-accept"),
                log: val("--input-log").filter(|_| test).and_then(|p| {
                    fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(p)
                        .ok()
                }),
            }
        }
        #[cfg(not(debug_assertions))]
        Self::default()
    }
}
fn protect(mut data: Vec<u8>, encrypt: bool) -> Option<Vec<u8>> {
    let src = CRYPT_INTEGER_BLOB {
        cbData: data.len().try_into().ok()?,
        pbData: data.as_mut_ptr(),
    };
    let mut dst = CRYPT_INTEGER_BLOB::default();
    unsafe {
        if encrypt {
            CryptProtectData(
                &src,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut dst,
            )
        } else {
            CryptUnprotectData(
                &src,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut dst,
            )
        }
        .ok()?;
        if dst.pbData.is_null() {
            return None;
        }
        let v = std::slice::from_raw_parts(dst.pbData, dst.cbData as usize).to_vec();
        LocalFree(Some(HLOCAL(dst.pbData.cast())));
        Some(v)
    }
}
#[derive(Serialize, Deserialize, Clone)]
struct Store {
    id: String,
    phones: Phones,
    #[serde(default)]
    version: i64,
    wheel: bool,
    #[serde(default = "enabled")]
    clipboard: bool,
    #[serde(default = "enabled")]
    files: bool,
    #[serde(skip)]
    path: Option<PathBuf>,
}
fn enabled() -> bool {
    true
}
impl Store {
    fn load(memory: bool) -> Option<Self> {
        let mut db = Self {
            id: random()[..16].iter().map(|n| format!("{n:02x}")).collect(),
            phones: Phones::new(),
            version: VERSION,
            wheel: false,
            clipboard: true,
            files: true,
            path: None,
        };
        if !memory {
            let dir = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join(APP);
            fs::create_dir_all(&dir).ok()?;
            let p = dir.join("devices.bin");
            if p.try_exists().ok()? {
                db = serde_json::from_slice(&protect(fs::read(&p).ok()?, false)?).ok()?;
                db.path = Some(p);
                match db.version {
                    VERSION if valid_label(&db.id, 256) => {}
                    0 if valid_label(&db.id, 256) => {
                        // Protocol 1 sent its registration keys in plaintext.
                        db.phones.clear();
                        db.version = VERSION;
                        db.save()?;
                    }
                    _ => return None,
                }
            } else {
                db.path = Some(p);
                db.save()?
            }
        }
        Some(db)
    }
    fn save(&self) -> Option<()> {
        if let Some(p) = &self.path {
            let temp = p.with_extension("tmp");
            let bytes = protect(serde_json::to_vec(self).ok()?, true)?;
            fs::write(&temp, bytes).ok()?;
            fs::rename(temp, p).ok()?
        }
        Some(())
    }
}
fn addresses() -> Option<(Vec<Ipv4Addr>, Vec<Ipv4Addr>)> {
    let mut ips = vec![];
    let mut local = vec![];
    let mut len = 16384;
    unsafe {
        for _ in 0..3 {
            let mut buf = vec![0u64; (len as usize).div_ceil(8)];
            let mut a = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
            let status = GetAdaptersAddresses(
                AF_INET.0 as _,
                GAA_FLAG_SKIP_DNS_SERVER,
                None,
                Some(a),
                &mut len,
            );
            if status == ERROR_BUFFER_OVERFLOW.0 {
                continue;
            }
            if status == ERROR_NO_DATA.0 {
                return Some((ips, local));
            }
            if status != 0 {
                return None;
            }
            while let Some(item) = a.as_ref() {
                a = item.Next;
                let tailscale = item.OperStatus.0 == 1
                    && [item.Description, item.FriendlyName].iter().any(|s| {
                        !s.is_null()
                            && s.to_string().is_ok_and(|n| {
                                n.to_ascii_lowercase().split_whitespace().next()
                                    == Some("tailscale")
                            })
                    });
                let mut u = item.FirstUnicastAddress;
                while let Some(unicast) = u.as_ref() {
                    u = unicast.Next;
                    if let Some(addr) = unicast.Address.lpSockaddr.cast::<SOCKADDR_IN>().as_ref()
                        && addr.sin_family == AF_INET
                    {
                        let ip = Ipv4Addr::from(addr.sin_addr.S_un.S_addr.to_ne_bytes());
                        local.push(ip);
                        if tailscale && u32::from(ip) & 0xffc00000 == 0x64400000 {
                            ips.push(ip)
                        }
                    }
                }
            }
            return Some((ips, local));
        }
    }
    None
}

fn bind_exclusive<T: FromRawSocket>(
    ip: Ipv4Addr,
    kind: WINSOCK_SOCKET_TYPE,
    protocol: i32,
) -> Option<(SOCKET, T)> {
    unsafe {
        let raw = socket(AF_INET.0.into(), kind, protocol).ok()?;
        let listener = T::from_raw_socket(raw.0 as _);
        if setsockopt(
            raw,
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            Some(&1i32.to_ne_bytes()),
        ) != 0
        {
            return None;
        }
        let addr = SOCKADDR_IN {
            sin_family: AF_INET,
            sin_port: 47600u16.to_be(),
            sin_addr: IN_ADDR {
                S_un: IN_ADDR_0 {
                    S_addr: u32::from_ne_bytes(ip.octets()),
                },
            },
            ..Default::default()
        };
        if bind(
            raw,
            (&addr as *const SOCKADDR_IN).cast(),
            size_of::<SOCKADDR_IN>() as i32,
        ) != 0
        {
            return None;
        }
        Some((raw, listener))
    }
}

fn listen_exclusive(ip: Ipv4Addr) -> Option<TcpListener> {
    let (raw, listener) = bind_exclusive::<TcpListener>(ip, SOCK_STREAM, IPPROTO_TCP.0)?;
    if unsafe { listen(raw, SOMAXCONN as i32) } != 0 {
        return None;
    }
    listener.set_nonblocking(true).ok()?;
    Some(listener)
}

fn udp_exclusive(ip: Ipv4Addr) -> Option<UdpSocket> {
    let (_, socket) = bind_exclusive::<UdpSocket>(ip, SOCK_DGRAM, IPPROTO_UDP.0)?;
    socket.set_nonblocking(true).ok()?;
    Some(socket)
}

fn seconds() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

pub(crate) struct PollTimer(HANDLE);
impl PollTimer {
    pub(crate) fn new() -> Option<Self> {
        unsafe {
            CreateWaitableTimerExW(
                None,
                windows::core::PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .ok()
            .map(Self)
        }
    }

    pub(crate) fn wait(&self, duration: Duration) {
        let due = -((duration.as_nanos() / 100) as i64).max(1);
        unsafe {
            if SetWaitableTimer(self.0, &due, 0, None, None, false).is_ok() {
                WaitForSingleObject(self.0, 25);
            } else {
                thread::sleep(duration);
            }
        }
    }
}
impl Drop for PollTimer {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn ticks() -> u64 {
    // GetTickCount64 includes suspended time.
    unsafe { GetTickCount64() }
}

#[derive(Clone, PartialEq)]
pub struct Prompt {
    pub peer: u64,
    pub name: String,
    pub replacing: bool,
}

#[derive(Default, Clone)]
pub struct View {
    pub devices: Vec<(String, String)>,
    pub active: Option<String>,
    pub ready: bool,
    pub error: bool,
    pub bind_error: bool,
    pub store_loaded: bool,
    pub pair: Option<u64>,
    pub prompt: Option<Prompt>,
    pub registered: Option<String>,
    pub wrong_code: bool,
    pub wheel: bool,
    pub clipboard: bool,
    pub files: bool,
}
pub enum Command {
    Pair,
    Submit(u64, String),
    Revoke(String),
    Disconnect,
    Wheel(bool),
    Clipboard(bool),
    Files(bool),
    Quit,
}
pub type Shared = Arc<Mutex<View>>;
struct Peer {
    socket: TcpStream,
    number: u64,
    local: Ipv4Addr,
    source: Ipv4Addr,
    buf: Vec<u8>,
    out: VecDeque<Vec<u8>>,
    offset: usize,
    writing_video: bool,
    queue: SendQueue,
    deadline: u64,
    stage: Stage,
    offer: Option<Offer>,
    secure: Option<Secure>,
    pending: Option<Pending>,
    session: Option<Session>,
    closing: bool,
}
struct Offer {
    secret: x25519_dalek::StaticSecret,
    client: Key,
    nonce: Key,
}
struct Secure {
    secrets: Secrets,
    recv: Sealed,
    send: Sealed,
}
struct Pending {
    id: String,
    prompt: Prompt,
}
struct Session {
    id: String,
    input: input::Input,
    tx: SyncSender<video::Control>,
    rx: Receiver<Vec<u8>>,
    click: SyncSender<(Instant, bool)>,
    transfers: Transfers,
    audio: audio::Audio,
    audio_available: bool,
    region: video::SharedRegion,
    windows: bool,
    receiver: InputReceiver,
    fast: FastSession,
    tcp_refresh_pending: bool,
    tcp_rate: Rate,
    position: (f64, f64),
    motion: [f64; 2],
    config: Config,
    blocked: video::SharedTuning,
}
#[derive(Default)]
struct FastSession {
    channel: Option<Channel>,
    destination: Option<SocketAddr>,
    last_udp: Option<f64>,
    last_feedback: u64,
    last_refresh: Option<f64>,
    last_state: f64,
    refresh_pending: bool,
    rate: Rate,
    pacer: Pacer,
    media: Option<Media>,
    prior_audio: Vec<u8>,
}
impl FastSession {
    fn active(&self) -> bool {
        self.last_udp.is_some()
    }

    fn state(&mut self, done: u32, motion: [f64; 2], position: (f64, f64), now: f64) {
        self.last_state = now;
        self.pacer.enqueue(
            pointer_state(done, motion, position.0, position.1),
            Priority::State,
        );
    }

    fn reset_video(&mut self) {
        self.pacer.clear(Priority::Video);
        self.pacer.clear(Priority::Repair);
        if let Some(media) = &mut self.media {
            media.reset();
        }
        self.refresh_pending = true;
    }

    fn video(&mut self, mut data: Vec<u8>) -> bool {
        let keyframe = data[25] & 1 != 0;
        if self.refresh_pending && !keyframe {
            return true;
        }
        self.refresh_pending = false;
        self.media
            .as_mut()
            .is_some_and(|media| media.video(data.split_off(5), self.rate.loss))
    }

    fn collect_video(&mut self) {
        let Some(media) = &mut self.media else { return };
        while let Some(batch) = media.receive() {
            let priority = if let Some(payload) = batch.payload {
                self.rate
                    .encoded(payload, batch.packets.iter().map(|p| p.len() + 32).sum());
                Priority::Video
            } else {
                Priority::Repair
            };
            for packet in batch.packets {
                self.pacer.enqueue(packet, priority);
            }
        }
    }

    fn audio(&mut self, frame: Vec<u8>) {
        let data = &frame[9..];
        if data.len() > BODY_MAX - 9 {
            self.prior_audio.clear();
            return;
        }
        let previous = if data.len() + self.prior_audio.len() <= BODY_MAX - 9 {
            &self.prior_audio[..]
        } else {
            &[]
        };
        let mut body = vec![3];
        body.extend(&frame[5..9]);
        body.extend((data.len() as u16).to_be_bytes());
        body.extend(data);
        body.extend((previous.len() as u16).to_be_bytes());
        body.extend(previous);
        self.prior_audio = data.to_vec();
        self.pacer.enqueue(body, Priority::Audio);
    }

    fn drain(&mut self, socket: &UdpSocket, now: f64) {
        let (Some(destination), Some(channel)) = (self.destination, &mut self.channel) else {
            return;
        };
        for _ in 0..4 {
            if self.pacer.empty()
                && let Some(data) = self.rate.padding(now)
            {
                self.pacer.enqueue(data, Priority::Video);
            }
            let Some(body) = self.pacer.pop(now, self.rate.pacing()) else {
                break;
            };
            let Some(packet) = channel.seal(&body) else {
                break;
            };
            if socket.send_to(&packet, destination).is_ok() {
                self.rate.sent(channel.sent, packet.len(), now);
            }
        }
    }
}

impl Session {
    fn new(id: String, test: bool, owner: isize, channel: Option<Channel>) -> Self {
        let region = video::SharedRegion::default();
        let windows = !test && window_capture::supported();
        let (to, rx) = sync_channel(32);
        let (tx, commands) = sync_channel(64);
        let (click, events) = sync_channel(16);
        if !test {
            let output = to.clone();
            let region = region.clone();
            thread::spawn(move || focus::watch(events, output, region));
        }
        let capture_region = region.clone();
        let blocked = video::SharedTuning::default();
        let tuning = blocked.clone();
        thread::spawn(move || video::run(test, commands, to, capture_region, tuning));
        Self {
            id,
            input: input::Input::default(),
            tx,
            rx,
            click,
            transfers: Transfers::new(owner),
            audio: audio::Audio::default(),
            audio_available: !test && audio::supported(),
            region,
            windows,
            receiver: InputReceiver::default(),
            fast: FastSession {
                media: channel.as_ref().map(|_| Media::new()),
                channel,
                ..Default::default()
            },
            tcp_rate: Rate::default(),
            tcp_refresh_pending: true,
            motion: [0.; 2],
            position: if test { (960., 540.) } else { (0., 0.) },
            config: Config::default(),
            blocked,
        }
    }
    fn handle(&mut self, m: Msg, opt: &mut Options, wheel: bool) -> Result<Option<Value>, ()> {
        use video::Control::*;
        let cmd = match m {
            Msg::Ping { _0: n } => return Ok(Some(json!({"pong":{"_0":n}}))),
            Msg::Stream { _0: v } => {
                self.config = v.bounded();
                self.fast.rate.limit = self.config.bitrate as f64;
                self.tcp_rate.limit = self.config.bitrate as f64;
                Stream(self.config)
            }
            Msg::Viewport { _0 } => Viewport(_0),
            Msg::Targets { .. } | Msg::ReadText {} | Msg::ReplaceText { .. } => return Ok(None),
            Msg::Source { _0: source } => {
                if !self.windows || matches!(source, crate::protocol::Source::VirtualDisplay { .. })
                {
                    return Ok(None);
                }
                Source(source)
            }
            Msg::RequestKeyframe {} => Restart,
            Msg::Ack { sequence } => {
                if self.fast.active() {
                    return Ok(None);
                }
                self.tcp_rate.ack(sequence, seconds());
                Ack(sequence)
            }
            _ if m.valid_input() => {
                if let Msg::Move { dx, dy } = m {
                    self.motion[0] += dx;
                    self.motion[1] += dy;
                }
                #[cfg(debug_assertions)]
                if opt.test {
                    return Ok(self.input.simulate(m, opt));
                }
                if !opt.test {
                    self.input.send(&m, wheel, *self.region.lock().unwrap());
                    if let Msg::Button {
                        _0: Button::Left,
                        down,
                        ..
                    } = m
                    {
                        let _ = self.click.try_send((Instant::now(), down));
                    }
                }
                return Ok(None);
            }
            _ => return Err(()),
        };
        self.tx.try_send(cmd).map_err(|_| ())?;
        Ok(None)
    }
    fn cursor(&mut self, opt: &Options) {
        if !opt.test {
            let p = input::cursor();
            let region = *self.region.lock().unwrap();
            let scale = input::scale();
            self.position = region.map_or((f64::from(p.x) / scale, f64::from(p.y) / scale), |r| {
                r.local(p.x, p.y)
            });
        }
    }

    fn cursor_message(&self) -> Value {
        let (x, y) = self.position;
        let [mx, my] = self.motion;
        json!({"cursor":{"x":x,"y":y,"mx":mx,"my":my}})
    }

    fn bundle(
        &mut self,
        body: &[u8],
        sequence: Option<u64>,
        opt: &mut Options,
        wheel: bool,
        queue: &mut SendQueue,
    ) -> Result<bool, ()> {
        let Ok(actions) = self.receiver.receive(body, sequence) else {
            return Ok(false);
        };
        for action in actions {
            if matches!(action, Msg::Source { .. }) {
                queue.clear_video();
                self.tcp_refresh_pending = true;
                self.fast.reset_video();
                self.tx.try_send(video::Control::Restart).map_err(|_| ())?;
            }
            if let Some(value) = self.handle(action, opt, wheel)?
                && !self.update_position(&value)
            {
                queue.push(json_frame(value));
            }
        }
        self.cursor(opt);
        Ok(true)
    }

    fn update_position(&mut self, value: &Value) -> bool {
        if let Some(cursor) = value.get("cursor")
            && let (Some(x), Some(y)) = (cursor["x"].as_f64(), cursor["y"].as_f64())
        {
            self.position = (x, y);
            return true;
        }
        false
    }

    fn route(&mut self, now: Option<f64>, queue: &mut SendQueue) -> Result<(), ()> {
        self.fast.last_udp = now;
        self.tcp_refresh_pending = now.is_none();
        queue.clear_audio();
        queue.clear_video();
        self.fast.pacer = Pacer::default();
        self.fast.prior_audio.clear();
        self.fast.reset_video();
        self.update_tuning(false);
        self.tx.try_send(video::Control::Restart).map_err(|_| ())
    }

    fn update_tuning(&mut self, blocked: bool) {
        let rate = if self.fast.active() {
            &self.fast.rate
        } else {
            &self.tcp_rate
        };
        self.audio.bitrate(rate.audio_rate() as u32);
        self.blocked
            .store(rate.video(), blocked, self.fast.active());
    }
}
struct Server {
    opt: Options,
    db: Option<Store>,
    pair: Option<PairWindow>,
    active: Option<String>,
    issue: bool,
    name: String,
    owner: isize,
    registered: Option<String>,
    wrong_code: bool,
    local_addresses: Vec<Ipv4Addr>,
}
impl Server {
    fn end_peer(&mut self, id: u64) {
        if self.pair.as_mut().is_some_and(|pair| pair.ended(id)) {
            self.pair = None;
        }
    }
    fn save(&mut self, db: Store) -> Result<(), ()> {
        self.issue = db.save().is_none();
        if self.issue {
            return Err(());
        }
        self.db = Some(db);
        Ok(())
    }
}
impl Peer {
    fn new(socket: TcpStream, number: u64, local: Ipv4Addr, source: Ipv4Addr) -> Option<Self> {
        socket.set_nonblocking(true).ok()?;
        socket.set_nodelay(true).ok()?;
        unsafe {
            for (option, value) in [
                (SO_KEEPALIVE, 1i32),
                (TCP_KEEPIDLE, 15),
                (TCP_KEEPINTVL, 5),
                (TCP_KEEPCNT, 3),
            ] {
                let level = if option == SO_KEEPALIVE {
                    SOL_SOCKET
                } else {
                    IPPROTO_TCP.0
                };
                let _ = setsockopt(
                    SOCKET(socket.as_raw_socket() as usize),
                    level,
                    option,
                    Some(&value.to_ne_bytes()),
                );
            }
        }
        Some(Self {
            socket,
            number,
            local,
            source,
            buf: vec![],
            out: VecDeque::new(),
            offset: 0,
            writing_video: false,
            queue: SendQueue::default(),
            deadline: ticks() + 10_000,
            stage: Stage::Hello,
            offer: None,
            secure: None,
            pending: None,
            session: None,
            closing: false,
        })
    }
    fn enqueue(&mut self, frame: Vec<u8>, max: usize) -> Result<(), ()> {
        let data = if let Some(secure) = &mut self.secure {
            secure.send.seal(&frame, max)?
        } else {
            frame
        };
        self.out.push_back(data);
        Ok(())
    }
    fn reply(&mut self, value: Value) -> Result<(), ()> {
        self.enqueue(json_frame(value), HANDSHAKE_MAX)
    }
    fn deny(&mut self, why: &str) -> Result<(), ()> {
        self.session = None;
        self.queue = SendQueue::default();
        self.pending = None;
        self.closing = true;
        self.deadline = ticks() + 1_000;
        self.reply(json!({"denied":{"_0":why}}))
    }
    fn welcome(&mut self, id: String, key: &Key, s: &Server) -> Result<Option<String>, ()> {
        let secrets = &self.secure.as_ref().ok_or(())?.secrets;
        let db = s.db.as_ref().ok_or(())?;
        self.reply(secrets.welcome(key, &db.id, &s.name))?;
        Ok(Some(id))
    }
    fn handshake(&mut self, m: Msg, s: &mut Server) -> Result<Option<String>, ()> {
        let now = ticks();
        match m {
            Msg::Hello { mode, key, .. } => {
                let client = decode(&key).ok_or(())?;
                if mode == Mode::Pair
                    && !s.pair.as_mut().is_some_and(|p| p.reserve(self.number, now))
                {
                    self.deny(if s.db.is_none() {
                        "unavailable"
                    } else {
                        "pairingClosed"
                    })?;
                    return Ok(None);
                }
                let secret = x25519_dalek::StaticSecret::from(random());
                let host = x25519_dalek::PublicKey::from(&secret).to_bytes();
                let nonce = random();
                self.reply(json!({"offer":{"version":VERSION,"key":b64(&host),"commit":b64(&commit(&host,&client,&nonce))}}))?;
                self.offer = Some(Offer {
                    secret,
                    client,
                    nonce,
                });
                self.stage = Stage::Reveal(mode);
            }
            Msg::Reveal { nonce } => {
                let Stage::Reveal(mode) = self.stage else {
                    return Err(());
                };
                let Offer {
                    secret,
                    client,
                    nonce: nh,
                } = self.offer.take().ok_or(())?;
                let secrets =
                    Secrets::host(&secret, &client, mode, &decode(&nonce).ok_or(())?, &nh)?;
                if mode == Mode::Pair
                    && !s.pair.as_mut().is_some_and(|p| p.reveal(self.number, now))
                {
                    return Err(());
                }
                self.reply(json!({"open":{"nonce":b64(&nh)}}))?;
                self.secure = Some(Secure {
                    recv: Sealed::new(&secrets.client_to_host),
                    send: Sealed::new(&secrets.host_to_client),
                    secrets,
                });
                self.stage = if mode == Mode::Pair {
                    Stage::Pair
                } else {
                    Stage::Auth
                };
            }
            Msg::Auth { id, mac } => {
                if !valid_label(&id, 128) {
                    return Err(());
                }
                let Some(db) = s.db.as_ref() else {
                    self.deny("unavailable")?;
                    return Ok(None);
                };
                let secrets = &self.secure.as_ref().ok_or(())?.secrets;
                match secrets.authenticated_key(&db.phones, &id, &mac) {
                    Some(key) if !busy(s, &id) => return self.welcome(id, &key, s),
                    Some(_) => self.deny("busy")?,
                    None => self.deny("badKey")?,
                }
            }
            Msg::Pair { id, name } => {
                if !valid_label(&id, 128) || !valid_label(&name, 256) {
                    return Err(());
                }
                let Some(db) = s.db.as_ref() else {
                    self.deny("unavailable")?;
                    return Ok(None);
                };
                if busy(s, &id) {
                    self.deny("busy")?;
                    return Ok(None);
                }
                let pair = s
                    .pair
                    .as_ref()
                    .filter(|p| p.protected(self.number) && now < p.until)
                    .ok_or(())?;
                self.deadline = pair.until;
                let replacing = db.phones.contains_key(&id);
                self.reply(json!({"confirm":{"hostName":s.name,"platform":"windows"}}))?;
                self.pending = Some(Pending {
                    id,
                    prompt: Prompt {
                        peer: self.number,
                        name,
                        replacing,
                    },
                });
                self.stage = Stage::Confirm;
                #[cfg(debug_assertions)]
                if let Some(log) = &s.opt.pair_log {
                    let code = &self.secure.as_ref().ok_or(())?.secrets.code;
                    let _ = fs::write(log, format!("{code}\n"));
                }
            }
            _ => return Err(()),
        }
        Ok(None)
    }
    fn submit(&mut self, s: &mut Server, code: &str) -> Result<Option<String>, ()> {
        let now = ticks();
        let pending = self.pending.take().ok_or(())?;
        if !self.buf.is_empty()
            || now >= self.deadline
            || !s
                .pair
                .as_ref()
                .is_some_and(|p| p.protected(self.number) && now < p.until)
        {
            return Err(());
        }
        s.pair = None;
        let secrets = &self.secure.as_ref().ok_or(())?.secrets;
        if !secrets.accepts_code(code) {
            s.wrong_code = true;
            self.deny("wrongCode")?;
            return Ok(None);
        }
        if busy(s, &pending.id) {
            self.deny("busy")?;
            return Ok(None);
        }
        let key = secrets.registration;
        let mut db = s.db.clone().ok_or(())?;
        secrets.register(
            &mut db.phones,
            pending.id.clone(),
            pending.prompt.name.clone(),
        );
        if s.save(db).is_err() {
            self.deny("unavailable")?;
            return Ok(None);
        }
        let result = self.welcome(pending.id, &key, s)?;
        s.registered = Some(pending.prompt.name);
        Ok(result)
    }
    fn datagrams(&mut self, socket: &UdpSocket, s: &mut Server) -> Result<(), ()> {
        let Some(session) = &mut self.session else {
            return Ok(());
        };
        let wheel = s.db.as_ref().ok_or(())?.wheel;
        let now = seconds();
        if session.fast.last_udp.is_some_and(|last| now - last >= 2.) {
            session.route(None, &mut self.queue)?;
            self.queue.push(json_frame(session.cursor_message()));
        }

        let mut packet = [0; MTU + 1];
        for _ in 0..64 {
            let Ok((size, addr)) = socket.recv_from(&mut packet) else {
                break;
            };
            let SocketAddr::V4(from) = addr else { continue };
            let source = from.ip();
            if source.is_loopback()
                || u32::from(*source) & 0xffc00000 != 0x64400000
                || (*source != self.source && s.local_addresses.contains(source))
            {
                continue;
            }
            let Some((sequence, newest, data)) = session
                .fast
                .channel
                .as_mut()
                .and_then(|channel| channel.open(&packet[..size]))
            else {
                continue;
            };
            let feedback = Feedback::parse(&data).ok();
            if data != [1] && data.first() != Some(&2) && feedback.is_none() {
                continue;
            }
            if !newest && !session.fast.active() {
                continue;
            }
            if data[0] == 2
                && !session.bundle(
                    &data[1..],
                    Some(sequence),
                    &mut s.opt,
                    wheel,
                    &mut self.queue,
                )?
            {
                continue;
            }
            if newest {
                session.fast.destination = Some(addr);
            }
            if session.fast.destination.is_none() {
                continue;
            }
            if !session.fast.active() {
                session.route(Some(now), &mut self.queue)?;
            }
            session.fast.last_udp = Some(now);
            if let Some(f) = feedback
                && sequence > session.fast.last_feedback
                && f.highest <= session.fast.channel.as_ref().unwrap().sent
            {
                session.fast.last_feedback = sequence;
                session.fast.rate.feedback(&f, now);
                session
                    .tx
                    .try_send(video::Control::Ack(f.decoded))
                    .map_err(|_| ())?;
                if f.refresh
                    && session
                        .fast
                        .last_refresh
                        .is_none_or(|time| now - time > session.fast.rate.refresh_interval())
                {
                    session.fast.last_refresh = Some(now);
                    session.fast.reset_video();
                    session
                        .tx
                        .try_send(video::Control::Restart)
                        .map_err(|_| ())?;
                } else if let Some(media) = &session.fast.media {
                    media.repair(f.requests);
                }
            }
            if data[0] != 3 || now - session.fast.last_state >= 0.45 {
                session.cursor(&s.opt);
                session
                    .fast
                    .state(session.receiver.done, session.motion, session.position, now);
            }
        }
        Ok(())
    }

    fn pump(
        &mut self,
        s: &mut Server,
        submission: Option<&str>,
        udp: Option<&UdpSocket>,
    ) -> Result<Option<String>, ()> {
        if self.session.is_none() && ticks() >= self.deadline {
            return Err(());
        }
        if !self.closing {
            let mut tmp = [0; 16384];
            match self.socket.read(&mut tmp) {
                Ok(0) => return Err(()),
                Ok(n) => self.buf.extend(&tmp[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                _ => return Err(()),
            }
            let max = if self.session.is_some() {
                CONTROL_MAX
            } else {
                HANDSHAKE_MAX
            };
            while let Some(frame) = next(&mut self.buf, max)? {
                if self.out.len() >= 256 {
                    return Err(());
                }
                let frame = if let Some(secure) = &mut self.secure {
                    secure.recv.open(&frame)?
                } else {
                    frame
                };
                if let Some(session) = &mut self.session
                    && frame.get(4) == Some(&5)
                {
                    let id =
                        u32::from_be_bytes(frame.get(5..9).ok_or(())?.try_into().map_err(|_| ())?);
                    let mut frame = frame;
                    let data = frame.split_off(9);
                    session.transfers.blob(id, data)?;
                    continue;
                }
                let msg = match self.stage.read(&frame) {
                    Ok(msg) => msg,
                    Err(Some(reason)) => {
                        self.deny(reason)?;
                        break;
                    }
                    Err(None) => return Err(()),
                };
                if let Some(session) = &mut self.session {
                    let db = s.db.as_ref().ok_or(())?;
                    let replies = match msg {
                        Msg::Input { _0 } => {
                            let Some(body) = (_0.len() <= 64700)
                                .then(|| STANDARD.decode(_0).ok())
                                .flatten()
                            else {
                                continue;
                            };
                            if !session.bundle(
                                &body,
                                None,
                                &mut s.opt,
                                db.wheel,
                                &mut self.queue,
                            )? {
                                continue;
                            }
                            if session.fast.active() {
                                session.fast.state(
                                    session.receiver.done,
                                    session.motion,
                                    session.position,
                                    seconds(),
                                );
                            } else {
                                self.queue.push(json_frame(session.cursor_message()));
                            }
                            vec![json!({"inputDone":{"sequence":session.receiver.done}})]
                        }
                        Msg::RequestKeyframe {} => {
                            self.queue.clear_video();
                            session.tcp_refresh_pending = true;
                            session.fast.reset_video();
                            session.handle(msg, &mut s.opt, db.wheel)?;
                            vec![]
                        }
                        Msg::Audio { _0 } => {
                            let enabled = _0 && session.audio_available;
                            session.audio.set(enabled);
                            session.fast.rate.audio = enabled;
                            session.tcp_rate.audio = enabled;
                            if !_0 {
                                self.queue.clear_audio();
                                session.fast.pacer.clear(Priority::Audio);
                                session.fast.prior_audio.clear();
                            }
                            vec![]
                        }
                        Msg::ListWindows {} => {
                            let items = if session.windows {
                                window_capture::list()
                            } else {
                                vec![]
                            };
                            vec![json!({"windows":{"_0":items}})]
                        }
                        Msg::Source { _0: source } => {
                            if session.windows && !matches!(source, Source::VirtualDisplay { .. }) {
                                self.queue.clear_video();
                                session.tcp_refresh_pending = true;
                                session.fast.reset_video();
                                session.handle(Msg::Source { _0: source }, &mut s.opt, db.wheel)?;
                                session
                                    .tx
                                    .try_send(video::Control::Restart)
                                    .map_err(|_| ())?;
                            }
                            vec![]
                        }
                        Msg::RequestClipboard {} => session
                            .transfers
                            .request(db.clipboard && !s.opt.test)?
                            .into_iter()
                            .collect(),
                        Msg::Transfer { _0 } => {
                            session.transfers.offer(
                                _0,
                                db.clipboard && !s.opt.test,
                                db.files && !s.opt.test,
                            )?;
                            vec![]
                        }
                        Msg::TransferReply { id, _1 } => {
                            session.transfers.response(id, _1)?.into_iter().collect()
                        }
                        msg => session
                            .handle(msg, &mut s.opt, db.wheel)?
                            .into_iter()
                            .collect(),
                    };
                    for value in replies {
                        if session.update_position(&value) {
                            if session.fast.active() {
                                session.fast.state(
                                    session.receiver.done,
                                    session.motion,
                                    session.position,
                                    seconds(),
                                );
                            } else {
                                self.queue.push(json_frame(session.cursor_message()));
                            }
                        } else {
                            self.queue.push(json_frame(value));
                        }
                    }
                } else {
                    let id = self.handshake(msg, s)?;
                    if id.is_some() {
                        return Ok(id);
                    }
                    if self.closing {
                        s.end_peer(self.number);
                        break;
                    }
                }
            }
            if self.pending.is_some() {
                if let Some(code) = submission {
                    return self.submit(s, code);
                }
                #[cfg(debug_assertions)]
                if s.opt.pair_accept && self.out.is_empty() {
                    let code = self.secure.as_ref().ok_or(())?.secrets.code.clone();
                    return self.submit(s, &code);
                }
            }
            if let Some(socket) = udp {
                self.datagrams(socket, s)?;
            }
            if let Some(session) = &mut self.session {
                let now = seconds();
                while let Ok(data) = session.rx.try_recv() {
                    if data
                        .get(4..)
                        .is_some_and(|body| body.starts_with(b"\x01{\"display\":"))
                    {
                        self.queue.clear_video();
                        session.tcp_refresh_pending = true;
                        session.fast.reset_video();
                    }
                    if data[4] == 2 && session.fast.active() {
                        if !session.fast.video(data) {
                            session.fast.reset_video();
                            session
                                .tx
                                .try_send(video::Control::Restart)
                                .map_err(|_| ())?;
                        }
                    } else if data[4] == 2 {
                        if !session.tcp_refresh_pending || data[25] & 1 != 0 {
                            session.tcp_refresh_pending = false;
                            self.queue.push(data);
                        }
                    } else if data[4] == 1 && data[5..].starts_with(b"{\"cursor\":") && !s.opt.test
                    {
                        session.cursor(&s.opt);
                        if session.fast.active() {
                            session.fast.state(
                                session.receiver.done,
                                session.motion,
                                session.position,
                                now,
                            );
                        } else {
                            self.queue.push(json_frame(session.cursor_message()));
                        }
                    } else if data[4] != 1 || !data[5..].starts_with(b"{\"cursor\":") {
                        self.queue.push(data);
                    }
                }
                for data in session
                    .transfers
                    .drain(s.db.as_ref().is_some_and(|db| db.clipboard))
                {
                    self.queue.push(data);
                }
                for data in session.audio.drain() {
                    if session.fast.active() {
                        session.fast.audio(data);
                    } else {
                        self.queue.push(data);
                    }
                }
                if let Some(socket) = udp
                    && session.fast.active()
                {
                    session.fast.rate.hungry = session.config.bitrate > session.fast.rate.video();
                    session.fast.collect_video();
                    session.fast.drain(socket, now);
                }
                let blocked = if session.fast.active() {
                    session.fast.pacer.backlog(session.fast.rate.pacing(), now) > 0.04
                        || session
                            .fast
                            .media
                            .as_ref()
                            .is_some_and(Media::pending_video)
                } else {
                    self.queue.video_pending() || self.writing_video
                };
                session.update_tuning(blocked);
            }
            if self.queue.len() >= 256 {
                return Err(());
            }
        }
        // Seal only the frame selected for the next write. A partially written
        // frame must finish before any other frame can enter the TCP stream.
        for _ in 0..32 {
            let mut transfer = false;
            if self.out.is_empty() {
                let frame = self
                    .queue
                    .pop()
                    .or_else(|| self.session.as_mut()?.transfers.chunk());
                let Some(frame) = frame else { break };
                transfer = frame[4] == 5;
                self.writing_video = frame[4] == 2;
                if frame[4] == 2
                    && let Some(session) = &mut self.session
                {
                    let sequence = u32::from_be_bytes(frame[21..25].try_into().unwrap());
                    session
                        .tcp_rate
                        .sent(u64::from(sequence), frame.len() + 17, seconds());
                }
                self.enqueue(frame, FRAME_MAX)?;
            }
            let data = self.out.front().ok_or(())?;
            match self.socket.write(&data[self.offset..]) {
                Ok(0) => return Err(()),
                Ok(n) => {
                    self.offset += n;
                    if self.offset == data.len() {
                        self.offset = 0;
                        self.out.pop_front();
                        self.writing_video = false;
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                _ => return Err(()),
            }
            if transfer {
                break;
            }
        }
        if self.closing && self.out.is_empty() {
            return Err(());
        }
        Ok(None)
    }
}

fn busy(s: &Server, id: &str) -> bool {
    s.active.as_deref().is_some_and(|active| active != id)
}

fn cancel_pair(s: &mut Server, peers: &mut Vec<Peer>) {
    if let Some(pair) = s.pair.take() {
        peers.retain(|p| !pair.owns(p.number));
    }
}

pub fn run(view: Shared, commands: Receiver<Command>, owner: isize) {
    let opt = Options::parse();
    let mut winsock = false;
    let name = std::env::var("COMPUTERNAME")
        .ok()
        .filter(|n| valid_label(n, 256))
        .unwrap_or_else(|| "PC".into());
    let mut s = Server {
        db: None,
        pair: None,
        opt,
        active: None,
        issue: false,
        name,
        owner,
        registered: None,
        wrong_code: false,
        local_addresses: Vec::new(),
    };
    #[cfg(debug_assertions)]
    let mut debug_pair = s.opt.pair_log.is_some() || s.opt.pair_accept;
    let timer = PollTimer::new();
    let mut peers: Vec<Peer> = vec![];
    let mut listeners = BTreeMap::new();
    let mut datagrams = BTreeMap::new();
    let mut refresh = 0;
    let mut update = 0;
    let mut bind_error = false;
    let mut number = 0;
    loop {
        let now = ticks();
        if now >= refresh {
            if !winsock {
                winsock = unsafe { WSAStartup(0x0202, &mut WSADATA::default()) } == 0;
            }
            if s.db.is_none() {
                s.db = Store::load(s.opt.memory);
            }
            #[cfg(debug_assertions)]
            if debug_pair && s.db.is_some() {
                s.pair = Some(PairWindow::new(now));
                debug_pair = false;
            }
            let (ips, local) = if s.opt.local {
                (vec![Ipv4Addr::LOCALHOST], vec![])
            } else {
                addresses().unwrap_or_default()
            };
            listeners.retain(|ip, _| ips.contains(ip));
            datagrams.retain(|ip, _| ips.contains(ip));
            peers.retain(|p| {
                let keep = ips.contains(&p.local)
                    && (s.opt.local || (!local.contains(&p.source) && !p.source.is_loopback()));
                if !keep {
                    s.end_peer(p.number);
                }
                keep
            });
            s.local_addresses = local;
            bind_error = !winsock;
            for ip in ips {
                if !winsock {
                    break;
                }
                if !s.opt.local
                    && let std::collections::btree_map::Entry::Vacant(slot) = datagrams.entry(ip)
                    && let Some(socket) = udp_exclusive(ip)
                {
                    slot.insert(socket);
                }
                if let std::collections::btree_map::Entry::Vacant(slot) = listeners.entry(ip) {
                    if let Some(listener) = listen_exclusive(ip) {
                        slot.insert(listener);
                    } else {
                        bind_error = true;
                    }
                }
            }
            refresh = now + 10_000;
        }
        if s.pair.as_ref().is_some_and(|p| now >= p.until) {
            cancel_pair(&mut s, &mut peers);
        }
        let mut submission = None;
        while let Ok(cmd) = commands.try_recv() {
            match cmd {
                Command::Quit => return,
                Command::Disconnect => peers.retain(|p| p.session.is_none()),
                Command::Pair => {
                    s.registered = None;
                    s.wrong_code = false;
                    if s.pair.is_some() {
                        cancel_pair(&mut s, &mut peers);
                    } else if s.db.is_some() {
                        s.pair = Some(PairWindow::new(now));
                    }
                }
                Command::Submit(peer, code) => {
                    if submission.is_none()
                        && peers
                            .iter()
                            .any(|p| p.number == peer && p.pending.is_some())
                    {
                        submission = Some((peer, code));
                    }
                }
                cmd => {
                    let Some(mut db) = s.db.clone() else {
                        continue;
                    };
                    if let Command::Revoke(id) = &cmd {
                        db.phones.remove(id);
                    } else {
                        match cmd {
                            Command::Wheel(value) => db.wheel = value,
                            Command::Clipboard(value) => db.clipboard = value,
                            Command::Files(value) => db.files = value,
                            _ => {}
                        }
                    }
                    if s.save(db).is_ok() {
                        let db = s.db.as_ref().unwrap();
                        for p in &mut peers {
                            if p.session
                                .as_ref()
                                .is_some_and(|sess| !db.phones.contains_key(&sess.id))
                            {
                                let _ = p.deny("revoked");
                            } else if let Some(session) = &mut p.session {
                                match session.transfers.changed(db.clipboard, db.files) {
                                    Ok(Some(value)) => p.queue.push(json_frame(value)),
                                    Ok(None) => {}
                                    Err(()) => {
                                        let _ = p.deny("unavailable");
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        for (&ip, listener) in &listeners {
            if let Ok((tcp, SocketAddr::V4(addr))) = listener.accept() {
                let source = *addr.ip();
                if !s.opt.local
                    && (source.is_loopback()
                        || !addresses()
                            .is_some_and(|(_, own)| own.contains(&ip) && !own.contains(&source)))
                {
                    continue;
                }
                let eligible = peers
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| p.session.is_none())
                    .map(|(index, p)| {
                        (
                            index,
                            p.source,
                            s.pair.as_ref().is_some_and(|pair| pair.protected(p.number)),
                        )
                    });
                let Ok(remove) = evict(eligible, source) else {
                    continue;
                };
                number += 1;
                if let Some(p) = Peer::new(tcp, number, ip, source) {
                    if let Some(index) = remove {
                        s.end_peer(peers.remove(index).number);
                    }
                    peers.push(p);
                }
            }
        }
        let mut i = 0;
        while i < peers.len() {
            s.active = peers
                .iter()
                .find_map(|p| Some(p.session.as_ref()?.id.clone()));
            let code = submission
                .as_ref()
                .filter(|(peer, _)| *peer == peers[i].number)
                .map(|(_, code)| code.as_str());
            let udp = datagrams.get(&peers[i].local);
            match peers[i].pump(&mut s, code, udp) {
                Err(()) => s.end_peer(peers.remove(i).number),
                Ok(Some(id)) => {
                    let mut p = peers.remove(i);
                    peers.retain(|q| q.session.is_none());
                    let channel = udp
                        .and(p.secure.as_ref())
                        .map(|secure| Channel::new(&secure.secrets.udp, false));
                    let session = Session::new(id, s.opt.test, s.owner, channel);
                    if let Some(db) = &s.db {
                        p.queue.push(json_frame(json!({"features":{"_0": {
                            "audio": session.audio_available,
                            "clipboard": db.clipboard && !s.opt.test,
                            "files": db.files && !s.opt.test,
                            "windows": session.windows,
                            "virtualDisplay": false,
                            "fast": session.fast.channel.is_some(),
                            "targets": false,
                            "textEdit": false,
                            "maxFPS": if s.opt.test { 120 } else { video::refresh_rate() }
                        }}})));
                    }
                    p.session = Some(session);
                    p.stage = Stage::Active;
                    peers.push(p);
                    break;
                }
                Ok(None) => i += 1,
            }
        }
        if now >= update {
            let mut next = View {
                ready: !listeners.is_empty(),
                bind_error,
                error: s.db.is_none() || s.issue,
                store_loaded: s.db.is_some(),
                pair: s
                    .pair
                    .as_ref()
                    .map(|p| p.until.saturating_sub(now).div_ceil(1000)),
                prompt: peers
                    .iter()
                    .find_map(|p| Some(p.pending.as_ref()?.prompt.clone())),
                registered: s.registered.clone(),
                wrong_code: s.wrong_code,
                ..View::default()
            };
            if let Some(db) = &s.db {
                next.active = peers
                    .iter()
                    .find_map(|p| Some(db.phones.get(&p.session.as_ref()?.id)?.0.clone()));
                next.devices = db
                    .phones
                    .iter()
                    .map(|(id, (name, _))| (id.clone(), name.clone()))
                    .collect();
                next.wheel = db.wheel;
                next.clipboard = db.clipboard;
                next.files = db.files;
            }
            *view.lock().unwrap() = next;
            update = now + 50;
        }
        if peers.is_empty() {
            thread::sleep(Duration::from_millis(25));
        } else if let Some(timer) = &timer {
            timer.wait(Duration::from_micros(500));
        } else {
            thread::sleep(Duration::from_millis(1));
        }
    }
}
