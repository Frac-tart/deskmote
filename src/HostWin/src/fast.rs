use crate::protocol::{Key, Msg, Phase};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Tag, aead::AeadInPlace};
use hkdf::Hkdf;
use sha2::Sha256;

pub const MTU: usize = 1200;
pub const BODY_MAX: usize = MTU - 32;

pub struct UdpKeys {
    id: [u8; 8],
    client: Key,
    host: Key,
}

impl UdpKeys {
    pub fn derive(hkdf: &Hkdf<Sha256>) -> Result<Self, ()> {
        let mut keys = Self {
            id: [0; 8],
            client: [0; 32],
            host: [0; 32],
        };
        for (label, bytes) in [
            (&b"deskmote-2 udp id"[..], &mut keys.id[..]),
            (b"deskmote-2 udp c2h", &mut keys.client),
            (b"deskmote-2 udp h2c", &mut keys.host),
        ] {
            hkdf.expand(label, bytes).map_err(|_| ())?;
        }
        Ok(keys)
    }
}

pub struct Channel {
    id: [u8; 8],
    tx: ChaCha20Poly1305,
    rx: ChaCha20Poly1305,
    pub sent: u64,
    highest: u64,
    seen: [u64; 1024],
}

fn nonce(sequence: u64) -> [u8; 12] {
    let mut nonce = [0; 12];
    nonce[4..].copy_from_slice(&sequence.to_be_bytes());
    nonce
}

impl Channel {
    pub fn new(keys: &UdpKeys, client: bool) -> Self {
        let (tx, rx) = if client {
            (&keys.client, &keys.host)
        } else {
            (&keys.host, &keys.client)
        };
        Self {
            id: keys.id,
            tx: ChaCha20Poly1305::new(tx.into()),
            rx: ChaCha20Poly1305::new(rx.into()),
            sent: 0,
            highest: 0,
            seen: [0; 1024],
        }
    }

    pub fn seal(&mut self, data: &[u8]) -> Option<Vec<u8>> {
        if !(1..=BODY_MAX).contains(&data.len()) {
            return None;
        }
        self.sent = self.sent.checked_add(1)?;
        let mut output = Vec::with_capacity(data.len() + 32);
        output.extend(self.id);
        output.extend(self.sent.to_be_bytes());
        output.extend(data);
        let (header, body) = output.split_at_mut(16);
        let tag = self
            .tx
            .encrypt_in_place_detached((&nonce(self.sent)).into(), header, body)
            .ok()?;
        output.extend(tag);
        Some(output)
    }

    pub fn open(&mut self, packet: &[u8]) -> Option<(u64, bool, Vec<u8>)> {
        if !(33..=MTU).contains(&packet.len()) || packet[..8] != self.id {
            return None;
        }
        let n = u64::from_be_bytes(packet[8..16].try_into().ok()?);
        let index = (n & 1023) as usize;
        if n == 0 || self.highest.saturating_sub(n) >= 1024 || self.seen[index] == n {
            return None;
        }
        let end = packet.len() - 16;
        let mut body = packet[16..end].to_vec();
        self.rx
            .decrypt_in_place_detached(
                (&nonce(n)).into(),
                &packet[..16],
                &mut body,
                Tag::from_slice(&packet[end..]),
            )
            .ok()?;
        let newest = n > self.highest;
        self.highest = self.highest.max(n);
        self.seen[index] = n;
        Some((n, newest, body))
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, size: usize) -> Result<&'a [u8], ()> {
        let (value, rest) = self.0.split_at_checked(size).ok_or(())?;
        self.0 = rest;
        Ok(value)
    }

    fn bytes<const N: usize>(&mut self) -> Result<[u8; N], ()> {
        Ok(self.take(N)?.try_into().unwrap())
    }

    fn byte(&mut self) -> Result<u8, ()> {
        Ok(self.bytes::<1>()?[0])
    }

    fn point(&mut self) -> Result<[f64; 2], ()> {
        let point = [
            f64::from_be_bytes(self.bytes()?),
            f64::from_be_bytes(self.bytes()?),
        ];
        point
            .iter()
            .all(|v| v.is_finite())
            .then_some(point)
            .ok_or(())
    }
}

fn operation(data: &[u8]) -> Result<Msg, ()> {
    fn phase(value: u8) -> Result<Phase, ()> {
        [Phase::Began, Phase::Changed, Phase::Ended, Phase::Cancelled]
            .get(usize::from(value))
            .copied()
            .ok_or(())
    }
    let mut r = Reader(data);
    let msg = match r.byte()? {
        1 if data.len() == 11 && data[10] <= 1 => Msg::Scroll {
            dx: f32::from_be_bytes(r.bytes()?).into(),
            dy: f32::from_be_bytes(r.bytes()?).into(),
            phase: phase(r.byte()?)?,
            momentum: r.byte()? != 0,
        },
        2 if data.len() == 6 => Msg::Magnify {
            delta: f32::from_be_bytes(r.bytes()?).into(),
            phase: phase(r.byte()?)?,
        },
        b'{' => match serde_json::from_slice(data).map_err(|_| ())? {
            msg @ (Msg::Button { .. }
            | Msg::Key { .. }
            | Msg::System { .. }
            | Msg::Text { .. }
            | Msg::Source { .. }
            | Msg::Stream { .. }
            | Msg::MoveTo { .. }
            | Msg::Viewport { .. }
            | Msg::Targets { .. }
            | Msg::ReadText {}
            | Msg::ReplaceText { .. }) => msg,
            _ => return Err(()),
        },
        _ => return Err(()),
    };
    if msg.valid_input()
        || matches!(
            msg,
            Msg::Source { .. }
                | Msg::Stream { .. }
                | Msg::Viewport { .. }
                | Msg::Targets { .. }
                | Msg::ReadText {}
                | Msg::ReplaceText { .. }
        )
    {
        Ok(msg)
    } else {
        Err(())
    }
}

#[derive(Default)]
pub struct InputReceiver {
    pub done: u32,
    pub point: [f64; 2],
    last: u64,
}

impl InputReceiver {
    pub fn receive(&mut self, body: &[u8], sequence: Option<u64>) -> Result<Vec<Msg>, ()> {
        if body.len() > 48500 {
            return Err(());
        }
        let mut r = Reader(body);
        let first = u32::from_be_bytes(r.bytes()?);
        let count = u32::from(r.byte()?);
        let end = first.checked_add(count).ok_or(())?;
        if first == 0 {
            return Err(());
        }
        let has_gap = first > self.done.saturating_add(1);
        let mut point = self.point;
        let mut out = Vec::new();
        fn update(out: &mut Vec<Msg>, point: &mut [f64; 2], next: [f64; 2]) -> Result<(), ()> {
            let [dx, dy] = [next[0] - point[0], next[1] - point[1]];
            if dx.abs() > 100000. || dy.abs() > 100000. {
                return Err(());
            }
            if *point != next {
                out.push(Msg::Move { dx, dy });
                *point = next;
            }
            Ok(())
        }
        for n in first..end {
            let position = r.point()?;
            let size = usize::from(u16::from_be_bytes(r.bytes()?));
            let data = r.take(size)?;
            if n > self.done {
                let operation = operation(data)?;
                if !has_gap {
                    update(&mut out, &mut point, position)?;
                    out.push(operation);
                }
            }
        }
        let last = r.point()?;
        if !r.0.is_empty() {
            return Err(());
        }
        if has_gap {
            return Ok(vec![]);
        }
        if end > self.done && sequence.is_none_or(|n| n > self.last) {
            update(&mut out, &mut point, last)?;
        }
        self.last = self.last.max(sequence.unwrap_or(0));
        self.point = point;
        self.done = self.done.max(end - 1);
        Ok(out)
    }
}

pub fn pointer_state(done: u32, point: [f64; 2], x: f64, y: f64) -> Vec<u8> {
    let mut body = vec![1];
    body.extend(done.to_be_bytes());
    body.extend((x as f32).to_be_bytes());
    body.extend((y as f32).to_be_bytes());
    for axis in point {
        body.extend(axis.to_be_bytes());
    }
    body
}

pub fn set_rect(frame: &mut [u8], rect: [f32; 4]) {
    for (field, value) in frame[5..21].as_chunks_mut::<4>().0.iter_mut().zip(rect) {
        field.copy_from_slice(&value.to_be_bytes());
    }
}

pub struct Feedback {
    pub highest: u64,
    mask: [u8; 32],
    clock: u32,
    delay: f64,
    pub decoded: u32,
    pub refresh: bool,
    pub requests: Vec<(u32, usize, usize)>,
}

impl Feedback {
    pub fn parse(body: &[u8]) -> Result<Self, ()> {
        let mut r = Reader(body);
        if r.byte()? != 3 {
            return Err(());
        }
        let highest = u64::from_be_bytes(r.bytes()?);
        let mask = r.bytes()?;
        let clock = u32::from_be_bytes(r.bytes()?);
        let delay = f64::from(u16::from_be_bytes(r.bytes()?)) / 10000.;
        let decoded = u32::from_be_bytes(r.bytes()?);
        let refresh = r.byte()?;
        let count = usize::from(r.byte()?);
        if refresh > 1 || count > 180 || r.0.len() != count * 6 {
            return Err(());
        }
        let mut requests = Vec::with_capacity(count);
        for _ in 0..count {
            let frame = u32::from_be_bytes(r.bytes()?);
            let block = usize::from(r.byte()?);
            let missing = usize::from(r.byte()?);
            if !(1..=64).contains(&missing) {
                return Err(());
            }
            requests.push((frame, block, missing));
        }
        Ok(Self {
            highest,
            mask,
            clock,
            delay,
            decoded,
            refresh: refresh != 0,
            requests,
        })
    }
}
mod fec;
pub use fec::FastFrame;
mod rate;
pub use rate::{Pacer, Priority, Rate};

#[cfg(test)]
#[path = "../../../tests/HostWin/fast.rs"]
mod tests;
