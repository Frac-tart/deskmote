use crate::fast::FastFrame;
use std::{collections::BTreeMap, sync::mpsc::*, thread};

pub struct Media {
    tx: SyncSender<Job>,
    rx: Receiver<Batch>,
    generation: u64,
    pending_video: usize,
}

enum Job {
    Video {
        generation: u64,
        body: Vec<u8>,
        loss: f64,
    },
    Repair {
        generation: u64,
        requests: Vec<(u32, usize, usize)>,
    },
}

pub struct Batch {
    generation: u64,
    pub payload: Option<usize>,
    pub packets: Vec<Vec<u8>>,
}

impl Media {
    pub fn new() -> Self {
        let (tx, jobs) = sync_channel(4);
        let (results, rx) = sync_channel(4);
        thread::spawn(move || {
            let mut frames = BTreeMap::<u32, FastFrame>::new();
            let mut current = 0;
            while let Ok(job) = jobs.recv() {
                let batch = match job {
                    Job::Video {
                        generation,
                        body,
                        loss,
                    } => {
                        if generation != current || body[20] & 1 != 0 {
                            current = generation;
                            frames.clear();
                        }
                        let payload = body.len();
                        let packets = FastFrame::new(body, loss).map_or_else(Vec::new, |frame| {
                            let packets = frame.packets();
                            frames.insert(frame.sequence, frame);
                            while frames.len() > 16 {
                                frames.pop_first();
                            }
                            packets
                        });
                        Batch {
                            generation,
                            payload: Some(payload),
                            packets,
                        }
                    }
                    Job::Repair {
                        generation,
                        requests,
                    } => {
                        if current != generation {
                            continue;
                        }
                        let mut packets = Vec::new();
                        for (sequence, block, missing) in requests {
                            if let Some(frame) = frames.get_mut(&sequence) {
                                packets.extend(frame.repair(block, missing));
                            }
                            if packets.len() >= 128 {
                                packets.truncate(128);
                                break;
                            }
                        }
                        Batch {
                            generation,
                            payload: None,
                            packets,
                        }
                    }
                };
                if results.send(batch).is_err() {
                    break;
                }
            }
        });
        Self {
            tx,
            rx,
            generation: 0,
            pending_video: 0,
        }
    }

    pub fn reset(&mut self) {
        self.generation += 1;
        self.pending_video = 0;
    }

    pub fn video(&mut self, body: Vec<u8>, loss: f64) -> bool {
        let job = Job::Video {
            generation: self.generation,
            body,
            loss,
        };
        if self.tx.try_send(job).is_ok() {
            self.pending_video += 1;
            true
        } else {
            false
        }
    }

    pub fn repair(&self, mut requests: Vec<(u32, usize, usize)>) {
        requests.truncate(16);
        if !requests.is_empty() {
            let _ = self.tx.try_send(Job::Repair {
                generation: self.generation,
                requests,
            });
        }
    }

    pub fn pending_video(&self) -> bool {
        self.pending_video > 0
    }

    pub fn receive(&mut self) -> Option<Batch> {
        while let Ok(batch) = self.rx.try_recv() {
            if batch.generation == self.generation {
                if batch.payload.is_some() {
                    self.pending_video -= 1;
                }
                return Some(batch);
            }
        }
        None
    }
}
