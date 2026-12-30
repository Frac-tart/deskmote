use std::collections::VecDeque;

pub const CHUNK: usize = 32 * 1024;
pub const CREDIT: usize = 4 * CHUNK;
pub const MAX_CLIPBOARD: usize = 8 * 1024 * 1024;
pub const MAX_FILE: u64 = 4 * 1024 * 1024 * 1024;
// Nine AAC frames are 192 ms at 48 kHz.
const AUDIO_LIMIT: usize = 9;

pub fn filename(raw: &str, ordinal: u32) -> String {
    let tail = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = tail
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(c, ':' | '<' | '>' | '"' | '|' | '?' | '*' | '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    let mut base = cleaned
        .trim()
        .trim_start_matches(['.', ' '])
        .trim_end_matches(['.', ' ']);
    let stem = base
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let reserved_port = ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|v| {
            matches!(
                v,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    if base.is_empty()
        || reserved_port
        || matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
    {
        base = "ファイル";
    }
    let suffix = if ordinal < 2 {
        String::new()
    } else {
        format!(" {ordinal}")
    };
    let (stem, extension) = if ordinal >= 2 {
        base.rsplit_once('.')
            .filter(|(stem, ext)| !stem.is_empty() && !ext.is_empty() && ext.len() <= 64)
            .map_or((base, ""), |(stem, ext)| {
                (stem, &base[base.len() - ext.len() - 1..])
            })
    } else {
        (base, "")
    };
    let stem = &stem[..stem.floor_char_boundary(255 - suffix.len() - extension.len())];
    format!("{}{suffix}{extension}", stem.trim_end_matches(['.', ' ']))
}

pub struct Incoming {
    pub id: u32,
    pub size: u64,
    pub received: u64,
}
impl Incoming {
    pub fn append(&mut self, len: usize) -> Result<u64, ()> {
        let end = self.received + len as u64;
        if len == 0 || len > CHUNK || end > self.size {
            return Err(());
        }
        self.received = end;
        Ok(end)
    }
}

pub struct Outgoing {
    pub id: u32,
    pub bytes: Vec<u8>,
    pub sent: usize,
    pub confirmed: Option<usize>,
}
impl Outgoing {
    pub fn confirm(&mut self, received: u64) -> bool {
        if received > self.sent as u64
            || self.confirmed.is_none() && received != 0
            || self.confirmed.is_some_and(|old| received < old as u64)
        {
            return false;
        }
        self.confirmed = Some(received as usize);
        true
    }

    pub fn next_chunk(&mut self) -> Option<&[u8]> {
        let end = self
            .bytes
            .len()
            .min(self.sent + CHUNK)
            .min(self.confirmed? + CREDIT);
        if end <= self.sent {
            return None;
        }
        let start = self.sent;
        self.sent = end;
        Some(&self.bytes[start..end])
    }
}

#[derive(Default)]
pub struct SendQueue {
    queues: [VecDeque<Vec<u8>>; 4],
}
impl SendQueue {
    pub fn push(&mut self, frame: Vec<u8>) {
        let index = match frame[4] {
            4 => 1,
            2 => 2,
            5 => 3,
            _ => 0,
        };
        let queue = &mut self.queues[index];
        // Both messages are cumulative. A pending newer value supersedes the old one.
        if index == 0 {
            for prefix in [b"{\"cursor\":".as_slice(), b"{\"inputDone\":".as_slice()] {
                if frame[5..].starts_with(prefix) {
                    queue.retain(|old| !old[5..].starts_with(prefix));
                    break;
                }
            }
        }
        if index == 1 && queue.len() >= AUDIO_LIMIT {
            queue.pop_front();
        }
        queue.push_back(frame);
    }

    pub fn pop(&mut self) -> Option<Vec<u8>> {
        self.queues.iter_mut().find_map(VecDeque::pop_front)
    }

    pub fn len(&self) -> usize {
        self.queues.iter().map(VecDeque::len).sum()
    }

    pub fn clear_audio(&mut self) {
        self.queues[1].clear();
    }

    #[cfg(windows)]
    pub fn video_pending(&self) -> bool {
        !self.queues[2].is_empty()
    }

    pub fn clear_video(&mut self) {
        self.queues[2].clear();
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Region {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub scale: f64,
}
impl Region {
    pub fn local(self, x: i32, y: i32) -> (f64, f64) {
        (
            (x - self.x) as f64 / self.scale,
            (y - self.y) as f64 / self.scale,
        )
    }

    pub fn point(self, x: f64, y: f64) -> (i32, i32) {
        let offset = |point: f64, extent: i32| {
            (point * self.scale)
                .round()
                .clamp(0., f64::from((extent - 1).max(0))) as i32
        };
        (self.x + offset(x, self.w), self.y + offset(y, self.h))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::identified_frame;

    #[test]
    fn safe_windows_names() {
        assert_eq!(filename("../dir\\ ..x:\u{202e}.txt. ", 1), "x.txt");
        assert_eq!(filename("COM².txt", 1), "ファイル");
        assert_eq!(filename("nul .png", 2), "ファイル 2");
        assert_eq!(filename("資料.pdf", 2), "資料 2.pdf");
        assert!(filename(&"表".repeat(200), 2).len() <= 255);
    }

    #[test]
    fn transfer_checks_size_and_credit() {
        let mut incoming = Incoming {
            id: 1,
            size: 8,
            received: 0,
        };
        assert_eq!(incoming.append(3), Ok(3));
        assert!(incoming.append(6).is_err());
        assert_eq!(incoming.append(5), Ok(8));
        let mut outgoing = Outgoing {
            id: 1,
            bytes: vec![0; CREDIT * 2],
            sent: 0,
            confirmed: None,
        };
        assert!(outgoing.next_chunk().is_none());
        assert!(!outgoing.confirm(1));
        assert!(outgoing.confirm(0));
        for _ in 0..4 {
            assert_eq!(outgoing.next_chunk().unwrap().len(), CHUNK);
        }
        assert!(outgoing.next_chunk().is_none());
        assert!(outgoing.confirm(CHUNK as u64));
        assert!(!outgoing.confirm(0));
        assert_eq!(outgoing.next_chunk().unwrap().len(), CHUNK);
    }

    #[test]
    fn priority_and_audio_expiry() {
        let mut queue = SendQueue::default();
        for kind in [5, 2, 1] {
            queue.push(identified_frame(kind, 0, &[0]));
        }
        for sequence in 0..12 {
            queue.push(identified_frame(4, sequence, &[0]));
        }
        assert_eq!(queue.pop().unwrap()[4], 1);
        assert_eq!(queue.pop().unwrap()[8], 3);
        for _ in 1..AUDIO_LIMIT {
            assert_eq!(queue.pop().unwrap()[4], 4);
        }
        assert_eq!(queue.pop().unwrap()[4], 2);
        assert_eq!(queue.pop().unwrap()[4], 5);
    }

    #[test]
    fn window_coordinates() {
        let r = Region {
            x: -600,
            y: 12,
            w: 300,
            h: 200,
            scale: 1.5,
        };
        assert_eq!(r.point(25., 40.), (-562, 72));
        assert_eq!(r.point(999., -4.), (-301, 12));
        assert_eq!(r.local(-570, 42), (20., 20.));
    }
}
