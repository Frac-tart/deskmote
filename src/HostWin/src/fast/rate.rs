use super::{BODY_MAX, Feedback};
use std::collections::{BTreeMap, VecDeque};

pub struct Rate {
    pub limit: f64,
    pub audio: bool,
    pub hungry: bool,
    pub loss: f64,
    estimate: f64,
    rtt: f64,
    queue: f64,
    history: BTreeMap<u64, (f64, usize)>,
    last: u64,
    loss_end: u64,
    last_clock: Option<u32>,
    clock: f64,
    minimum: f64,
    recent: VecDeque<f64>,
    changed: f64,
    previous: f64,
    start: Option<(f64, f64)>,
    bytes: usize,
    strikes: usize,
    overhead: f64,
    probe: Option<(u64, usize, usize)>,
    next_probe: f64,
    wait: f64,
    ceiling: (f64, f64),
}

impl Default for Rate {
    fn default() -> Self {
        Self {
            limit: 8e6,
            audio: false,
            hungry: false,
            loss: 0.,
            estimate: 1.5e6,
            rtt: 0.08,
            queue: 0.,
            history: BTreeMap::new(),
            last: 0,
            loss_end: 0,
            last_clock: None,
            clock: 0.,
            minimum: f64::INFINITY,
            recent: VecDeque::new(),
            changed: f64::NEG_INFINITY,
            previous: 0.,
            start: None,
            bytes: 0,
            strikes: 0,
            overhead: 0.06,
            probe: None,
            next_probe: 0.,
            wait: 0.4,
            ceiling: (f64::INFINITY, 0.),
        }
    }
}

impl Rate {
    fn rate(&self) -> f64 {
        self.estimate.min(self.limit).max(150000.)
    }

    pub fn refresh_interval(&self) -> f64 {
        (self.rtt * 2.5).max(0.25)
    }

    pub fn audio_rate(&self) -> i64 {
        if self.rate() < 1.2e6 { 64000 } else { 128000 }
    }

    fn drain(&self) -> f64 {
        if self.queue > 0.04_f64.max(self.rtt / 4.) {
            0.65
        } else {
            1.
        }
    }

    pub fn pacing(&self) -> f64 {
        let rate = self.rate();
        if self.probe.is_some_and(|(_, sent, target)| sent < target) {
            return (rate * 1.5).min(self.limit * 1.2);
        }
        if rate >= self.limit * 0.95 && self.queue < 0.015 {
            (rate * 2.).min(16e6).max(rate)
        } else {
            rate * self.drain()
        }
    }

    pub fn padding(&mut self, now: f64) -> Option<Vec<u8>> {
        if self.probe.is_none() {
            let rate = self.rate();
            if !self.hungry
                || self.last == 0
                || now < self.next_probe
                || (now < self.ceiling.1 && rate * 1.5 >= self.ceiling.0 * 0.9)
                || rate >= self.limit * 0.95
                || self.queue >= 0.02
                || self.loss >= 0.25
            {
                return None;
            }
            self.probe = Some((
                0,
                0,
                ((rate * 1.5 * self.rtt.clamp(0.08, 0.15) / 8.) as usize).max(4800),
            ));
        }
        self.probe
            .filter(|&(_, sent, target)| sent < target)
            .map(|_| {
                let mut data = vec![0; 1101];
                data[0] = 4;
                data
            })
    }

    pub fn video(&self) -> i64 {
        let audio = if self.audio {
            self.audio_rate() * 2 + 16000
        } else {
            0
        };
        (((self.rate() * self.drain() - audio as f64) * 0.9 / (1. + self.overhead)) as i64)
            .max(32000)
    }

    pub fn encoded(&mut self, payload: usize, transport: usize) {
        if payload != 0 && transport >= payload {
            self.overhead =
                0.9 * self.overhead + 0.1 * ((transport - payload) as f64 / payload as f64).min(1.);
        }
    }

    pub fn sent(&mut self, n: u64, bytes: usize, now: f64) {
        self.history.insert(n, (now, bytes));
        if let Some((last, sent, target)) = &mut self.probe
            && *sent < *target
        {
            *last = n;
            *sent += bytes;
        }
        if self.history.len() > 2048 {
            self.history = self.history.split_off(&n.saturating_sub(1023));
        }
    }

    pub fn feedback(&mut self, f: &Feedback, now: f64) {
        if f.highest <= self.last {
            return;
        }
        let Some(&(time, _)) = self.history.get(&f.highest) else {
            return;
        };
        if let Some(last) = self.last_clock {
            let delta = f.clock.wrapping_sub(last) as i32;
            if delta < 0 {
                return;
            }
            self.clock += f64::from(delta) / 1e6;
        }
        self.last_clock = Some(f.clock);
        let count = (f.highest - 1).min(256);
        if count >= 16 {
            let end = f.highest - 8;
            let span = (count - 7).min(end.saturating_sub(self.loss_end)) as usize;
            if span > 0 {
                let missed = (7..7 + span)
                    .filter(|&i| f.mask[i / 8] & (1 << (i % 8)) == 0)
                    .count();
                let weight = (span as f64 / 100.).min(1.);
                self.loss = self.loss * (1. - weight) + missed as f64 / span as f64 * weight;
                self.loss_end = end;
            }
        }
        self.observe(f.highest, time, now - f.delay, self.clock, now);
    }

    pub fn ack(&mut self, n: u32, now: f64) {
        let n = u64::from(n);
        if n > self.last
            && let Some(&(time, _)) = self.history.get(&n)
        {
            self.observe(n, time, now, now, now);
        }
    }

    fn observe(&mut self, n: u64, time: f64, adjusted: f64, arrival: f64, now: f64) {
        let sample = (adjusted - time).max(0.001);
        let last = std::mem::replace(&mut self.last, n);
        self.rtt = if last == 0 {
            sample
        } else {
            0.9 * self.rtt + 0.1 * sample
        };
        self.minimum = self.minimum.min(arrival - time);
        self.recent.push_back(arrival - time - self.minimum);
        if self.recent.len() > 5 {
            self.recent.pop_front();
        }
        self.queue = self.recent.iter().copied().fold(f64::INFINITY, f64::min);
        if let Some((end, sent, target)) = self.probe
            && sent >= target
            && n >= end
        {
            // 速い回線では試しが短い。直近5回の最小だと待ちを見落として、回線より速く見積もる
            let rising = if self.rate() >= 5e6 {
                self.recent
                    .iter()
                    .rev()
                    .take(2)
                    .copied()
                    .fold(f64::INFINITY, f64::min)
            } else {
                self.queue
            };
            if rising < 0.02_f64.max(self.rtt / 8.) {
                self.estimate = (self.rate() * 1.5).min(self.limit);
                self.wait = 0.2;
                self.changed = now;
                self.strikes = 0;
                self.start = Some((arrival, time));
                self.bytes = 0;
            } else {
                self.wait = (self.wait * 2.5).min(8.);
                self.ceiling = (self.rate() * 1.5, now + 6.);
                self.strikes = 1;
            }
            self.probe = None;
            self.next_probe = now + self.wait + self.rtt;
            if self.strikes == 0 {
                return;
            }
        }
        let Some((start, first_time)) = self.start else {
            self.start = Some((arrival, time));
            return;
        };
        self.bytes += self
            .history
            .range((last + 1).max(n.saturating_sub(2048))..=n)
            .map(|(_, &(_, bytes))| bytes)
            .sum::<usize>();
        let dt = arrival - start;
        if dt < (self.rtt * 0.6).clamp(0.025, 0.12) {
            return;
        }
        let delivery = self.bytes as f64 * 8. / dt * (1. - self.loss);
        let sending = self.bytes as f64 * 8. / (time - first_time).max(0.001);
        let rate = self.rate();
        let utilization = sending / rate;
        self.start = Some((arrival, time));
        self.bytes = 0;
        let busy = self.queue > 0.03_f64.max(self.rtt / 4.);
        let lossy = self.loss > if busy { 0.10 } else { 0.30 };
        self.strikes = if busy || lossy {
            self.strikes.saturating_add(1)
        } else {
            0
        };
        if now - self.changed < self.rtt {
            return;
        }
        if self.strikes >= 2 || self.queue > 0.15 {
            let mut target = rate
                * if lossy {
                    0.85
                } else if utilization > 0.5 {
                    0.9
                } else {
                    1.
                };
            if busy && delivery < sending * 0.85 {
                target = target.min((delivery * 0.85).max(if self.queue > 0.15 {
                    0.
                } else {
                    rate * 0.5
                }));
            }
            if target < rate {
                self.previous = rate;
                self.ceiling = (rate, now + 6.);
                self.estimate = target.max(150000.);
                self.changed = now;
            }
        } else if self.queue < 0.015 && utilization >= 0.7 {
            let near = rate > self.previous * 0.8 && rate < self.previous * 1.15;
            self.estimate = (rate * if near { 1.02 } else { 1.08 }).min(self.limit);
            self.changed = now;
        }
    }
}

#[derive(Clone, Copy)]
pub enum Priority {
    State,
    Repair,
    Audio,
    Video,
}

#[derive(Default)]
pub struct Pacer {
    queues: [VecDeque<Vec<u8>>; 4],
    bytes: usize,
    deadline: f64,
}

impl Pacer {
    pub fn empty(&self) -> bool {
        self.bytes == 0
    }

    pub fn backlog(&self, rate: f64, now: f64) -> f64 {
        (self.deadline - now).max(0.) + self.bytes as f64 * 8. / rate
    }

    pub fn clear(&mut self, priority: Priority) {
        let queue = &mut self.queues[priority as usize];
        self.bytes -= queue.drain(..).map(|d| d.len() + 32).sum::<usize>();
    }

    pub fn enqueue(&mut self, data: Vec<u8>, priority: Priority) {
        if !(1..=BODY_MAX).contains(&data.len()) {
            return;
        }
        let i = priority as usize;
        let queue = &mut self.queues[i];
        if i == 1 && queue.len() >= 128 {
            return;
        }
        if ((i == 0 && !queue.is_empty()) || (i == 2 && queue.len() >= 9))
            && let Some(data) = queue.pop_front()
        {
            self.bytes -= data.len() + 32;
        }
        self.bytes += data.len() + 32;
        queue.push_back(data);
    }

    pub fn pop(&mut self, now: f64, rate: f64) -> Option<Vec<u8>> {
        if now < self.deadline {
            return None;
        }
        let data = self.queues.iter_mut().find_map(VecDeque::pop_front)?;
        let bytes = data.len() + 32;
        self.bytes -= bytes;
        let duration = bytes as f64 * 8. / rate;
        self.deadline = self.deadline.max(now - (duration * 3.).min(0.004)) + duration;
        Some(data)
    }
}
