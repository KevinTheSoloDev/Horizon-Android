//! TCP session with the Vintage Story server's `GodotBridge`.
//!
//! Two threads: one reads frames and posts [`Event`]s, one drains an outbound
//! queue. Both are plain `std`, which is the practical reason this port exists
//! — the Java client had to reach the server through Forge's channel or a
//! socket and keep a JVM thread per connection warm.

use crate::column::{self, ColumnUpdate};
use crate::protocol::{self, op, Frame, LodManifest, LodSectionMsg, WorldInfo};
use std::io::{self, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// Something the network thread saw.
#[derive(Debug)]
pub enum Event {
    Connected,
    WorldInfo(WorldInfo),
    Manifest(LodManifest),
    Section {
        key: u64,
        revision: i64,
        retryable: bool,
        blob: Vec<u8>,
    },
    /// One column of the mirrored world (`0x82`).
    Column(ColumnUpdate),
    /// The same, bundled with light and entities (`0x92`).
    Bundle(ColumnUpdate),
    Error(String),
    Closed(String),
}

/// Handle used by the game thread.
pub struct Session {
    out: Sender<Frame>,
    events: Receiver<Event>,
    stop: Arc<AtomicBool>,
}

impl Session {
    /// Connects, sends `HELLO`, and starts both threads.
    ///
    /// `name` is what the server records as the player name; `uuid` is kept
    /// stable per installation, as the Java client did.
    pub fn connect<A: ToSocketAddrs>(
        addr: A,
        name: &str,
        uuid: u128,
    ) -> io::Result<Session> {
        let stream = TcpStream::connect(addr)?;
        stream.set_nodelay(true)?;
        let reader = stream.try_clone()?;
        let stop = Arc::new(AtomicBool::new(false));
        let (out_tx, out_rx) = channel::<Frame>();
        let (ev_tx, ev_rx) = channel::<Event>();

        // Writer thread.
        let stop_w = stop.clone();
        thread::Builder::new()
            .name("vsbridge-tx".into())
            .spawn(move || {
                let mut w = stream;
                while !stop_w.load(Ordering::Relaxed) {
                    match out_rx.recv_timeout(Duration::from_millis(50)) {
                        Ok(frame) => {
                            if w.write_all(&frame.encode()).is_err() {
                                return;
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
            })?;

        // Reader thread.
        let stop_r = stop.clone();
        let hello = protocol::hello(protocol::PROTOCOL, uuid, name);
        thread::Builder::new()
            .name("vsbridge-rx".into())
            .spawn(move || {
                let mut r = reader;
                if r.write_all(&hello.encode()).is_err() {
                    let _ = ev_tx.send(Event::Closed("hello failed".into()));
                    return;
                }
                let _ = ev_tx.send(Event::Connected);
                while !stop_r.load(Ordering::Relaxed) {
                    match protocol::read_frame(&mut r) {
                        Ok(frame) => {
                            if !dispatch(frame, &ev_tx) {
                                return;
                            }
                        }
                        Err(e) => {
                            let _ = ev_tx.send(Event::Closed(e.to_string()));
                            return;
                        }
                    }
                }
            })?;

        Ok(Session {
            out: out_tx,
            events: ev_rx,
            stop,
        })
    }

    /// Queues a frame. Never blocks the caller.
    pub fn send(&self, frame: Frame) {
        let _ = self.out.send(frame);
    }

    pub fn request_column(&self, cx: i32, cz: i32) {
        self.send(protocol::req_column(cx, cz));
    }

    /// Asks for LOD sections; the whole batch is chunked into 64-key frames.
    pub fn request_lod_sections(&self, keys: &[u64]) {
        for frame in protocol::req_lod_sections(keys) {
            self.send(frame);
        }
    }

    /// Asks the server to build (mode 2) or stop building (mode 0) the horizon.
    pub fn lod_gen(&self, mode: u8, radius_blocks: i32, vx: i32, vz: i32) {
        self.send(protocol::lod_gen_ctrl(mode, radius_blocks, vx, vz));
    }

    /// Non-blocking drain of the event queue.
    pub fn poll(&self, out: &mut Vec<Event>) {
        loop {
            match self.events.try_recv() {
                Ok(e) => out.push(e),
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    /// Blocks up to `timeout` for one event (used by the headless driver).
    pub fn wait_event(&self, timeout: Duration) -> Option<Event> {
        self.events.recv_timeout(timeout).ok()
    }

    pub fn close(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}

/// Returns `false` when the loop should stop.
fn dispatch(frame: Frame, ev_tx: &Sender<Event>) -> bool {
    match frame.kind {
        op::WORLD_INFO => match WorldInfo::parse(&frame.body) {
            Some(w) => {
                let _ = ev_tx.send(Event::WorldInfo(w));
                true
            }
            None => {
                let _ = ev_tx.send(Event::Error("malformed WORLD_INFO".into()));
                false
            }
        },
        op::LOD_MANIFEST => match LodManifest::parse(&frame.body) {
            Some(m) => {
                let _ = ev_tx.send(Event::Manifest(m));
                true
            }
            None => {
                let _ = ev_tx.send(Event::Error("malformed LOD_MANIFEST".into()));
                true
            }
        },
        op::LOD_SECTION => match LodSectionMsg::parse(&frame.body) {
            Some(s) => {
                let _ = ev_tx.send(Event::Section {
                    key: s.key,
                    revision: s.revision,
                    retryable: s.retryable,
                    blob: s.blob.to_vec(),
                });
                true
            }
            None => {
                let _ = ev_tx.send(Event::Error("malformed LOD_SECTION".into()));
                true
            }
        },
        op::COLUMN => match column::parse_column(&frame.body) {
            Ok(col) => {
                let _ = ev_tx.send(Event::Column(col));
                true
            }
            Err(e) => {
                let _ = ev_tx.send(Event::Error(format!("COLUMN: {e}")));
                true
            }
        },
        op::COLUMN_BUNDLE => match column::parse_bundle(&frame.body) {
            Ok(col) => {
                let _ = ev_tx.send(Event::Bundle(col));
                true
            }
            Err(e) => {
                let _ = ev_tx.send(Event::Error(format!("COLUMN_BUNDLE: {e}")));
                true
            }
        },
        op::ERROR => {
            let msg = protocol::parse_error(&frame.body).unwrap_or_default();
            let _ = ev_tx.send(Event::Error(msg));
            true
        }
        // Every other server frame (columns, entities, storage, climate) is
        // routed by the world layer, which the adapter owns. The session keeps
        // reading so one unhandled opcode can never stall the socket.
        _ => true,
    }
}

/// Backoff used when the server is not up yet: 1s, 2s, 4s, capped at 15s.
pub struct Backoff {
    next: Duration,
    until: Option<Instant>,
}

impl Default for Backoff {
    fn default() -> Self {
        Backoff {
            next: Duration::from_secs(1),
            until: None,
        }
    }
}

impl Backoff {
    pub fn failed(&mut self) {
        self.until = Some(Instant::now() + self.next);
        self.next = (self.next * 2).min(Duration::from_secs(15));
    }

    pub fn reset(&mut self) {
        self.next = Duration::from_secs(1);
        self.until = None;
    }

    pub fn ready(&self) -> bool {
        match self.until {
            Some(t) => Instant::now() >= t,
            None => true,
        }
    }
}
