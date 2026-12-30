use base64::{Engine, engine::general_purpose::STANDARD};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, aead::AeadInPlace};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, net::Ipv4Addr};
use subtle::ConstantTimeEq;
use x25519_dalek::{PublicKey, StaticSecret};

pub const VERSION: i64 = 2;
pub const HANDSHAKE_MAX: usize = 4 * 1024;
pub const CONTROL_MAX: usize = 64 * 1024;
pub const FRAME_MAX: usize = 16 * 1024 * 1024;
pub type Key = [u8; 32];
pub type Phones = BTreeMap<String, (String, Key)>;

pub fn random() -> Key {
    let mut key = [0; 32];
    getrandom::fill(&mut key).expect("random");
    key
}
pub fn b64(data: &[u8]) -> String {
    STANDARD.encode(data)
}
pub fn decode(s: &str) -> Option<Key> {
    STANDARD.decode(s).ok()?.try_into().ok()
}

#[derive(Deserialize, Serialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    Auth,
    Pair,
}
pub fn commit(host: &Key, client: &Key, nonce: &Key) -> Key {
    let mut hash = Sha256::new();
    hash.update(b"deskmote-2 commit");
    hash.update(host);
    hash.update(client);
    hash.update(nonce);
    hash.finalize().into()
}
pub struct Secrets {
    transcript: Key,
    pub client_to_host: Key,
    pub host_to_client: Key,
    pub registration: Key,
    pub udp: crate::fast::UdpKeys,
    pub code: String,
}
impl Secrets {
    pub fn host(
        secret: &StaticSecret,
        client: &Key,
        mode: Mode,
        nc: &Key,
        nh: &Key,
    ) -> Result<Self, ()> {
        let host = PublicKey::from(secret).to_bytes();
        let shared = secret.diffie_hellman(&PublicKey::from(*client));
        if !shared.was_contributory() {
            return Err(());
        }

        let mut hash = Sha256::new();
        hash.update(b"deskmote-2 transcript");
        hash.update([VERSION as u8, if mode == Mode::Auth { 1 } else { 2 }]);
        hash.update(client);
        hash.update(host);
        hash.update(nc);
        hash.update(nh);
        let transcript: Key = hash.finalize().into();
        let hkdf = Hkdf::<Sha256>::new(Some(&transcript), shared.as_bytes());
        let mut client_to_host = [0; 32];
        let mut host_to_client = [0; 32];
        let mut registration = [0; 32];
        let mut number = [0; 8];
        hkdf.expand(b"deskmote-2 c2h", &mut client_to_host)
            .map_err(|_| ())?;
        hkdf.expand(b"deskmote-2 h2c", &mut host_to_client)
            .map_err(|_| ())?;
        hkdf.expand(b"deskmote-2 register", &mut registration)
            .map_err(|_| ())?;
        hkdf.expand(b"deskmote-2 code", &mut number)
            .map_err(|_| ())?;
        Ok(Self {
            transcript,
            client_to_host,
            host_to_client,
            registration,
            udp: crate::fast::UdpKeys::derive(&hkdf)?,
            code: format!("{:06}", u64::from_be_bytes(number) % 1_000_000),
        })
    }
    fn proof_mac(&self, key: &Key, host: bool) -> Hmac<Sha256> {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).unwrap();
        mac.update(if host {
            b"deskmote-2 host"
        } else {
            b"deskmote-2 client"
        });
        mac.update(&self.transcript);
        mac
    }
    pub fn proof(&self, key: &Key, host: bool) -> Key {
        self.proof_mac(key, host).finalize().into_bytes().into()
    }
    pub fn authenticated_key(&self, phones: &Phones, id: &str, supplied: &str) -> Option<Key> {
        let stored = phones.get(id);
        let dummy = [0; 32];
        let key = stored.map_or(&dummy, |(_, key)| key);
        let supplied = decode(supplied)?;
        let verified = self.proof_mac(key, false).verify_slice(&supplied).is_ok();
        (verified && stored.is_some()).then_some(*key)
    }
    pub fn register(&self, phones: &mut Phones, id: String, name: String) {
        phones.insert(id, (name, self.registration));
    }
    pub fn accepts_code(&self, code: &str) -> bool {
        self.code.as_bytes().ct_eq(code.as_bytes()).into()
    }
    pub fn welcome(&self, key: &Key, id: &str, name: &str) -> Value {
        json!({"welcome":{"hostID":id,"hostName":name,"platform":"windows","mac":b64(&self.proof(key,true))}})
    }
}

pub struct Sealed {
    cipher: ChaCha20Poly1305,
    counter: u64,
}
impl Sealed {
    pub fn new(key: &Key) -> Self {
        Self {
            cipher: ChaCha20Poly1305::new(key.into()),
            counter: 0,
        }
    }
    fn nonce(&mut self) -> Result<[u8; 12], ()> {
        let mut nonce = [0; 12];
        nonce[4..].copy_from_slice(&self.counter.to_be_bytes());
        self.counter = self.counter.checked_add(1).ok_or(())?;
        Ok(nonce)
    }
    pub fn seal(&mut self, plain_frame: &[u8], max: usize) -> Result<Vec<u8>, ()> {
        let mut plain = plain_frame.get(4..).ok_or(())?.to_vec();
        let len = plain.len() + 17;
        if plain.is_empty() || len > max {
            return Err(());
        }
        let mut out = (len as u32).to_be_bytes().to_vec();
        out.push(3);
        let nonce = self.nonce()?;
        let tag = self
            .cipher
            .encrypt_in_place_detached((&nonce).into(), &out, &mut plain)
            .map_err(|_| ())?;
        out.extend(plain);
        out.extend(tag);
        Ok(out)
    }
    pub fn open(&mut self, sealed: &[u8]) -> Result<Vec<u8>, ()> {
        if sealed.len() < 22 || sealed[4] != 3 {
            return Err(());
        }
        let end = sealed.len() - 16;
        let mut plain = sealed[5..end].to_vec();
        let nonce = self.nonce()?;
        self.cipher
            .decrypt_in_place_detached(
                (&nonce).into(),
                &sealed[..5],
                &mut plain,
                chacha20poly1305::Tag::from_slice(&sealed[end..]),
            )
            .map_err(|_| ())?;
        let mut out = (plain.len() as u32).to_be_bytes().to_vec();
        out.extend(plain);
        Ok(out)
    }
}

pub enum Stage {
    Hello,
    Reveal(Mode),
    Auth,
    Pair,
    Confirm,
    Active,
}
impl Stage {
    pub fn read(&self, frame: &[u8]) -> Result<Msg, Option<&'static str>> {
        if matches!(self, Self::Hello) {
            if frame.get(4) != Some(&1) {
                return Err(None);
            }
            let value: Value = serde_json::from_slice(&frame[5..]).map_err(|_| None)?;
            let version = value["hello"]["version"].as_i64().ok_or(None)?;
            if version != VERSION {
                return Err(Some("version"));
            }
        }
        let msg = message(frame).map_err(|_| None)?;
        match (self, &msg) {
            (Self::Hello, Msg::Hello { .. })
            | (Self::Reveal(_), Msg::Reveal { .. })
            | (Self::Auth, Msg::Auth { .. })
            | (Self::Pair, Msg::Pair { .. }) => Ok(msg),
            (Self::Active, m)
                if !matches!(
                    m,
                    Msg::Hello { .. } | Msg::Reveal { .. } | Msg::Auth { .. } | Msg::Pair { .. }
                ) =>
            {
                Ok(msg)
            }
            _ => Err(None),
        }
    }
}

pub fn valid_label(s: &str, max: usize) -> bool {
    (1..=max).contains(&s.len()) && !s.chars().any(|c|
        c.is_control() || matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
}

pub struct PairWindow {
    pub until: u64,
    owner: Option<u64>,
    opened: bool,
}
impl PairWindow {
    pub fn new(now: u64) -> Self {
        Self {
            until: now + 180_000,
            owner: None,
            opened: false,
        }
    }
    pub fn reserve(&mut self, id: u64, now: u64) -> bool {
        if now >= self.until || self.owner.is_some() || self.opened {
            return false;
        }
        self.owner = Some(id);
        true
    }
    pub fn reveal(&mut self, id: u64, now: u64) -> bool {
        if now >= self.until || self.owner != Some(id) || self.opened {
            return false;
        }
        self.opened = true;
        true
    }
    pub fn owns(&self, id: u64) -> bool {
        self.owner == Some(id)
    }
    pub fn protected(&self, id: u64) -> bool {
        self.opened && self.owns(id)
    }
    // Returns true when the entire window must be closed.
    pub fn ended(&mut self, id: u64) -> bool {
        if !self.owns(id) {
            return false;
        }
        self.owner = None;
        self.opened
    }
}

pub fn evict(
    mut peers: impl Iterator<Item = (usize, Ipv4Addr, bool)> + Clone,
    ip: Ipv4Addr,
) -> Result<Option<usize>, ()> {
    let same = peers.clone().filter(|(_, source, _)| *source == ip);
    let candidate = if same.clone().count() >= 2 {
        same.clone().find(|(_, _, protected)| !protected)
    } else if peers.clone().count() >= 8 {
        peers.find(|(_, _, protected)| !protected)
    } else {
        return Ok(None);
    };
    candidate.map(|(index, _, _)| Some(index)).ok_or(())
}

#[derive(Deserialize, Serialize, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub max_width: i64,
    pub fps: i64,
    pub bitrate: i64,
}
impl Config {
    pub fn bounded(self) -> Self {
        Self {
            max_width: self.max_width.clamp(320, 4096),
            fps: self.fps.clamp(1, 120),
            bitrate: self.bitrate.clamp(250000, 40000000),
        }
    }
}
impl Default for Config {
    fn default() -> Self {
        Self {
            max_width: 2560,
            fps: 30,
            bitrate: 8000000,
        }
    }
}
#[derive(Deserialize, Serialize, Copy, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    Began,
    Changed,
    Ended,
    Cancelled,
}
#[derive(Deserialize, Serialize, Copy, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum Button {
    Left,
    Right,
}
#[derive(Deserialize, Serialize, Copy, Clone)]
#[serde(rename_all = "camelCase")]
pub enum Action {
    MissionControl,
    AppWindows,
    SpaceLeft,
    SpaceRight,
    Spotlight,
    AppSwitcher,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Msg {
    Hello {
        version: i64,
        mode: Mode,
        key: String,
    },
    Reveal {
        nonce: String,
    },
    Pair {
        #[serde(rename = "deviceID")]
        id: String,
        #[serde(rename = "deviceName")]
        name: String,
    },
    Auth {
        #[serde(rename = "deviceID")]
        id: String,
        mac: String,
    },
    Move {
        dx: f64,
        dy: f64,
    },
    MoveTo {
        x: f64,
        y: f64,
    },
    Button {
        _0: Button,
        down: bool,
        #[serde(rename = "clickCount")]
        count: u8,
    },
    Scroll {
        dx: f64,
        dy: f64,
        phase: Phase,
        momentum: bool,
    },
    Magnify {
        delta: f64,
        phase: Phase,
    },
    System {
        _0: Action,
    },
    Text {
        _0: String,
    },
    Key {
        code: u16,
        modifiers: u8,
    },
    Stream {
        _0: Config,
    },
    RequestKeyframe {},
    Audio {
        _0: bool,
    },
    ListWindows {},
    Source {
        _0: Source,
    },
    RequestClipboard {},
    Transfer {
        _0: Transfer,
    },
    TransferReply {
        id: u32,
        _1: TransferReply,
    },
    Ack {
        sequence: u32,
    },
    Input {
        _0: String,
    },
    Viewport {
        _0: Viewport,
    },
    Targets {
        _0: bool,
    },
    ReadText {},
    ReplaceText {
        id: u32,
        text: String,
    },
    Ping {
        _0: u64,
    },
}
#[derive(Deserialize, Serialize, Clone, Copy, Debug)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Deserialize, Serialize, Clone, Copy)]
#[serde(rename_all = "camelCase")]
pub struct Viewport {
    pub rect: Rect,
    pub pixel_width: i64,
    pub pixel_height: i64,
}

#[derive(Deserialize, Serialize, Clone, Copy)]
#[serde(rename_all = "camelCase")]
pub enum Source {
    Display {},
    Window { id: u32 },
    VirtualDisplay { width: i64, height: i64, scale: i64 },
}

#[derive(Deserialize, Serialize)]
pub struct Transfer {
    pub id: u32,
    pub content: Content,
    pub size: i64,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Content {
    File {
        name: String,
    },
    ClipboardText {},
    #[serde(rename = "clipboardPNG")]
    ClipboardPng {},
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TransferReply {
    Received { _0: u64 },
    Done {},
    Failed { _0: String },
    Cancelled {},
}

pub fn identified_frame(kind: u8, id: u32, data: &[u8]) -> Vec<u8> {
    let mut body = id.to_be_bytes().to_vec();
    body.extend(data);
    frame(kind, &body)
}

impl Msg {
    pub fn valid_input(&self) -> bool {
        match self {
            Self::Move { dx: x, dy: y } | Self::MoveTo { x, y } => x.abs() <= 1e5 && y.abs() <= 1e5,
            Self::Scroll { dx, dy, .. } => dx.abs() <= 1e4 && dy.abs() <= 1e4,
            Self::Magnify { delta, .. } => delta.abs() <= 2.,
            Self::Button { count, .. } => (1..=3).contains(count),
            Self::Key { code, modifiers } => *code < 128 && *modifiers < 16,
            Self::Text { _0: s } => s.len() <= 8192,
            Self::System { .. } => true,
            _ => false,
        }
    }
}
pub fn frame(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut out = ((data.len() + 1) as u32).to_be_bytes().to_vec();
    out.push(kind);
    out.extend(data);
    out
}
pub fn json_frame(v: Value) -> Vec<u8> {
    frame(1, v.to_string().as_bytes())
}
pub fn next(buf: &mut Vec<u8>, max: usize) -> Result<Option<Vec<u8>>, ()> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let n = u32::from_be_bytes(buf[..4].try_into().unwrap()) as usize;
    if !(1..=max).contains(&n) {
        return Err(());
    }
    if buf.len() < 4 + n {
        return Ok(None);
    }
    Ok(Some(buf.drain(..4 + n).collect()))
}

pub fn message(frame: &[u8]) -> Result<Msg, ()> {
    if frame.get(4) != Some(&1) {
        return Err(());
    }
    serde_json::from_slice(&frame[5..]).map_err(|_| ())
}

#[derive(Default)]
pub struct Window {
    seq: u32,
    sent: Vec<u32>,
}
impl Window {
    #[cfg(test)]
    pub fn ready(&self) -> bool {
        self.ready_at(30)
    }
    pub fn ready_at(&self, fps: u32) -> bool {
        self.sent.len() < ((fps.clamp(1, 120) * 13).div_ceil(100)).clamp(4, 16) as usize
    }
    pub fn cancel(&mut self, seq: u32) {
        if self.sent.last() == Some(&seq) {
            self.sent.pop();
            self.seq = self.seq.wrapping_sub(1);
        }
    }
    pub fn restart(&mut self) {
        self.sent.clear()
    }
    pub fn ack(&mut self, s: u32) {
        if let Some(i) = self.sent.iter().position(|v| *v == s) {
            self.sent.drain(..=i);
        }
    }
    pub fn send(&mut self) -> u32 {
        assert!(self.ready_at(120));
        self.seq = self.seq.wrapping_add(1);
        self.sent.push(self.seq);
        self.seq
    }
}
fn nal(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u32).to_be_bytes());
    out.extend(bytes)
}
pub fn packet(seq: u32, flags: u8, sets: &[&[u8]], data: &[u8]) -> Vec<u8> {
    let mut out = vec![0; 16];
    out.extend(seq.to_be_bytes());
    out.extend([flags, sets.len() as u8]);
    for p in sets {
        nal(&mut out, p)
    }
    out.extend(data);
    frame(2, &out)
}
#[derive(Default)]
pub struct Avc {
    sps: Vec<u8>,
    pps: Vec<u8>,
}
impl Avc {
    pub fn convert(&mut self, seq: u32, bytes: &[u8]) -> Option<Vec<u8>> {
        let mut data = vec![];
        let mut idr = false;
        let mut picture = false;
        for unit in annex_b(bytes) {
            match unit[0] & 31 {
                7 => self.sps = unit.to_vec(),
                8 => self.pps = unit.to_vec(),
                kind => {
                    idr |= kind == 5;
                    picture |= matches!(kind, 1 | 5);
                    nal(&mut data, unit)
                }
            }
        }
        if !picture {
            return None;
        }
        if idr {
            if self.sps.is_empty() || self.pps.is_empty() {
                return None;
            }
            Some(packet(seq, 3, &[&self.sps, &self.pps], &data))
        } else {
            Some(packet(seq, 2, &[], &data))
        }
    }
}
fn annex_b(b: &[u8]) -> Vec<&[u8]> {
    let mut units = vec![];
    let mut start = None;
    let mut zeros = 0;
    for (i, &v) in b.iter().enumerate() {
        if v == 0 {
            zeros += 1;
            continue;
        }
        if v == 1 && zeros >= 2 {
            if let Some(s) = start
                && s < i - zeros
            {
                units.push(&b[s..i - zeros])
            }
            start = Some(i + 1)
        }
        zeros = 0;
    }
    if let Some(s) = start
        && s < b.len() - zeros
    {
        units.push(&b[s..b.len() - zeros])
    }
    units
}
#[cfg(test)]
#[path = "../../../tests/HostWin/protocol.rs"]
mod tests;
