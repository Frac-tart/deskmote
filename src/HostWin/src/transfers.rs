use crate::{
    clipboard,
    feature_logic::{Incoming, MAX_CLIPBOARD, MAX_FILE, Outgoing},
    files::PartialFile,
    protocol::{Content, Transfer, TransferReply, identified_frame, json_frame},
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::*,
    },
    thread,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

pub fn reply(id: u32, status: TransferReply) -> Value {
    json!({"transferReply": {"id": id, "_1": status}})
}

pub fn failure(id: u32, why: &str) -> Value {
    reply(id, TransferReply::Failed { _0: why.into() })
}

enum Destination {
    Clipboard(Content, Vec<u8>),
    File(PartialFile),
}

#[derive(Default)]
struct ReceiverState {
    incoming: Option<(Incoming, Destination)>,
    last_incoming: u32,
}
impl ReceiverState {
    pub fn offer(
        &mut self,
        offer: Transfer,
        clipboard: bool,
        files: bool,
        owner: isize,
        stopped: &AtomicBool,
    ) -> Vec<Value> {
        let Transfer { id, content, size } = offer;
        if id == 0 || id <= self.last_incoming {
            return vec![failure(id, "broken")];
        }
        self.last_incoming = id;
        if self.incoming.is_some() {
            return vec![failure(id, "busy")];
        }
        let size = match u64::try_from(size) {
            Ok(size) => size,
            Err(_) => return vec![failure(id, "broken")],
        };
        let destination = match content {
            Content::File { name } if files && size <= MAX_FILE => {
                PartialFile::start(name, size).map(Destination::File)
            }
            Content::File { .. } => Err(if files { "tooLarge" } else { "disabled" }),
            content if clipboard && size <= MAX_CLIPBOARD as u64 => {
                Ok(Destination::Clipboard(content, Vec::new()))
            }
            _ => Err(if clipboard { "tooLarge" } else { "disabled" }),
        };
        match destination {
            Ok(destination) => {
                let mut result = vec![reply(id, TransferReply::Received { _0: 0 })];
                if size == 0 {
                    result.push(Self::finish(id, owner, destination, stopped));
                } else {
                    self.incoming = Some((
                        Incoming {
                            id,
                            size,
                            received: 0,
                        },
                        destination,
                    ));
                }
                result
            }
            Err(err) => vec![failure(id, err)],
        }
    }

    fn finish(id: u32, owner: isize, dest: Destination, stopped: &AtomicBool) -> Value {
        if stopped.load(Ordering::Acquire) {
            return reply(id, TransferReply::Cancelled {});
        }
        let result = match dest {
            Destination::Clipboard(content, bytes) => clipboard::write(owner, content, &bytes),
            Destination::File(file) => file.finish(stopped),
        };
        match result {
            Ok(()) => reply(id, TransferReply::Done {}),
            Err(why) => failure(id, why),
        }
    }

    fn blob(&mut self, id: u32, bytes: &[u8], owner: isize, stopped: &AtomicBool) -> Vec<Value> {
        if !self
            .incoming
            .as_ref()
            .is_some_and(|(input, _)| input.id == id)
        {
            return if id != 0 && id <= self.last_incoming {
                vec![]
            } else {
                vec![failure(id, "broken")]
            };
        }
        let (mut input, mut destination) = self.incoming.take().unwrap();
        let Ok(total) = input.append(bytes.len()) else {
            return vec![failure(id, "broken")];
        };
        match &mut destination {
            Destination::Clipboard(_, data) => data.extend_from_slice(bytes),
            Destination::File(file) => {
                if let Err(err) = file.write(bytes) {
                    return vec![failure(id, err)];
                }
            }
        }
        let mut result = vec![reply(id, TransferReply::Received { _0: total })];
        if total == input.size {
            result.push(Self::finish(id, owner, destination, stopped));
        } else {
            self.incoming = Some((input, destination));
        }
        result
    }

    fn cancel(&mut self, id: u32) {
        if self
            .incoming
            .as_ref()
            .is_some_and(|(input, _)| input.id == id)
        {
            self.incoming = None;
        }
    }

    fn changed(&mut self, clipboard: bool, files: bool) -> Vec<Value> {
        if let Some((input, dest)) = &self.incoming {
            let allowed = match dest {
                Destination::Clipboard(..) => clipboard,
                Destination::File(_) => files,
            };
            if !allowed {
                let result = failure(input.id, "disabled");
                self.incoming = None;
                return vec![result];
            }
        }
        vec![]
    }
}

enum Command {
    Offer(Transfer, bool, bool),
    Blob(u32, Vec<u8>),
    Cancel(u32),
    ReadClipboard,
    Settings(bool, bool),
}

enum Output {
    Reply(Value),
    Clipboard(Result<(Content, Vec<u8>), &'static str>),
}

pub struct Transfers {
    tx: SyncSender<Command>,
    rx: Receiver<Output>,
    stopped: Arc<AtomicBool>,
    outgoing: Option<Outgoing>,
    last_outgoing: u32,
    reading: bool,
}

impl Transfers {
    pub fn new(owner: isize) -> Self {
        let (tx, commands) = sync_channel(24);
        let (out, rx) = sync_channel(32);
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_stop = stopped.clone();
        thread::spawn(move || {
            if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
                return;
            }
            let mut receiver = ReceiverState::default();
            while let Ok(command) = commands.recv() {
                if worker_stop.load(Ordering::Acquire) {
                    break;
                }
                let replies = match command {
                    Command::Offer(offer, clipboard, files) => {
                        receiver.offer(offer, clipboard, files, owner, &worker_stop)
                    }
                    Command::Blob(id, data) => receiver.blob(id, &data, owner, &worker_stop),
                    Command::Cancel(id) => {
                        receiver.cancel(id);
                        vec![]
                    }
                    Command::ReadClipboard => {
                        if out.send(Output::Clipboard(clipboard::read())).is_err() {
                            break;
                        }
                        vec![]
                    }
                    Command::Settings(clipboard, files) => receiver.changed(clipboard, files),
                };
                if replies
                    .into_iter()
                    .any(|value| out.send(Output::Reply(value)).is_err())
                {
                    break;
                }
            }
            drop(receiver);
            unsafe {
                CoUninitialize();
            }
        });
        Self {
            tx,
            rx,
            stopped,
            outgoing: None,
            last_outgoing: 0,
            reading: false,
        }
    }

    fn send(&self, command: Command) -> Result<(), ()> {
        self.tx.try_send(command).map_err(|_| ())
    }

    pub fn offer(&self, offer: Transfer, clipboard: bool, files: bool) -> Result<(), ()> {
        self.send(Command::Offer(offer, clipboard, files))
    }

    pub fn blob(&self, id: u32, bytes: Vec<u8>) -> Result<(), ()> {
        self.send(Command::Blob(id, bytes))
    }

    pub fn request(&mut self, enabled: bool) -> Result<Option<Value>, ()> {
        if !enabled {
            return Ok(Some(failure(0, "disabled")));
        }
        if self.outgoing.is_some() || self.reading {
            return Ok(Some(failure(0, "busy")));
        }
        self.send(Command::ReadClipboard)?;
        self.reading = true;
        Ok(None)
    }

    pub fn drain(&mut self, enabled: bool) -> Vec<Vec<u8>> {
        let mut result = Vec::new();
        for output in self.rx.try_iter() {
            let message = match output {
                Output::Reply(msg) => msg,
                Output::Clipboard(content) => {
                    self.reading = false;
                    match content {
                        _ if !enabled => failure(0, "disabled"),
                        Err(reason) => failure(0, reason),
                        Ok((content, bytes)) => {
                            let Some(id) = self.last_outgoing.checked_add(1) else {
                                result.push(json_frame(failure(0, "unsupported")));
                                continue;
                            };
                            self.last_outgoing = id;
                            let size = bytes.len() as i64;
                            self.outgoing = Some(Outgoing {
                                id,
                                bytes,
                                sent: 0,
                                confirmed: None,
                            });
                            json!({"transfer":{"_0": Transfer { id, content, size }}})
                        }
                    }
                }
            };
            result.push(json_frame(message));
        }
        result
    }

    // A cancellation from the client refers to the transfer it is sending.
    pub fn response(&mut self, id: u32, response: TransferReply) -> Result<Option<Value>, ()> {
        if matches!(response, TransferReply::Cancelled {}) {
            self.send(Command::Cancel(id))?;
            return Ok(None);
        }
        let Some(out) = self.outgoing.as_mut().filter(|out| out.id == id) else {
            if matches!(response, TransferReply::Failed { .. }) {
                self.send(Command::Cancel(id))?;
            }
            return Ok(None);
        };
        match response {
            TransferReply::Received { _0 } if out.confirm(_0) => return Ok(None),
            TransferReply::Received { .. } => {
                self.outgoing = None;
                return Ok(Some(failure(id, "broken")));
            }
            _ => {}
        }
        self.outgoing = None;
        Ok(None)
    }

    pub fn changed(&mut self, clipboard: bool, files: bool) -> Result<Option<Value>, ()> {
        self.send(Command::Settings(clipboard, files))?;
        if !clipboard && let Some(output) = self.outgoing.take() {
            return Ok(Some(reply(output.id, TransferReply::Cancelled {})));
        }
        Ok(None)
    }

    pub fn chunk(&mut self) -> Option<Vec<u8>> {
        let output = self.outgoing.as_mut()?;
        let id = output.id;
        Some(identified_frame(5, id, output.next_chunk()?))
    }
}

impl Drop for Transfers {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
    }
}
