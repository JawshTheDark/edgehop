//! What goes out on a connection, in two queues: input (and everything else
//! small) first, and big things (a copied picture, a long text, a list of
//! thousands of files) in small parts in the gaps. Sent whole, a screenshot
//! would hold up every key pressed behind it for as long as it takes to send.
use crate::net::FrameSender;
use crate::state::lk;
use serde::{de::DeserializeOwned, Serialize};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::net::{Shutdown, TcpStream};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

/// Messages over this (as sent) go out in parts of this size.
const PART: usize = 32 * 1024;
/// A message put together from parts is never bigger than one sent whole.
const MAX_WHOLE: usize = 16 * 1024 * 1024;
/// First version of the protocol that understands parts.
pub const PARTS_SINCE: u32 = 4;

pub trait Wire: Serialize + DeserializeOwned + Send + 'static {
    fn part(id: u32, last: bool, data: String) -> Self;
    /// May `self` be dropped because `next` makes it pointless (an older
    /// pointer position)?
    fn replaced_by(&self, _next: &Self) -> bool {
        false
    }
}

struct Shared<T> {
    /// Whole, as given. Whoever adds one may be holding up the input hook:
    /// never do anything slow, least of all wait, with this locked.
    big: Mutex<VecDeque<T>>,
    /// The other side understands parts.
    parts: std::sync::atomic::AtomicBool,
    gone: std::sync::atomic::AtomicBool,
}

/// Where to put messages for one connection. Never waits for the network.
pub struct Outgoing<T> {
    small: mpsc::Sender<T>,
    shared: Arc<Shared<T>>,
}

impl<T> Clone for Outgoing<T> {
    fn clone(&self) -> Self {
        Outgoing { small: self.small.clone(), shared: self.shared.clone() }
    }
}

/// The sending end's input, for the writer thread (or a test).
pub struct Queue<T> {
    small: mpsc::Receiver<T>,
    shared: Arc<Shared<T>>,
    /// What's left to send of the big one being sent.
    parts: RefCell<VecDeque<T>>,
    next_id: Cell<u32>,
}

pub fn queue<T: Wire>() -> (Outgoing<T>, Queue<T>) {
    let (tx, rx) = mpsc::channel();
    let shared = Arc::new(Shared {
        big: Mutex::new(VecDeque::new()),
        parts: Default::default(),
        gone: Default::default(),
    });
    (Outgoing { small: tx, shared: shared.clone() }, Queue { small: rx, shared, parts: RefCell::default(), next_id: Cell::new(0) })
}

use std::sync::atomic::Ordering::Relaxed;

impl<T: Wire> Outgoing<T> {
    pub fn peer_version(&self, v: u32) {
        self.shared.parts.store(v >= PARTS_SINCE, Relaxed);
    }

    /// Small and urgent: input, answers. False if the connection is gone.
    pub fn send(&self, m: T) -> bool {
        self.small.send(m).is_ok()
    }

    /// Possibly big, and never urgent: clipboard contents, lists of files.
    pub fn send_big(&self, m: T) {
        if !self.shared.gone.load(Relaxed) {
            lk(&self.shared.big).push_back(m);
        }
    }
}

#[cfg(test)]
impl<T: Wire> Queue<T> {
    pub fn try_iter(&self) -> mpsc::TryIter<'_, T> {
        self.small.try_iter()
    }
    pub fn try_recv(&self) -> Result<T, mpsc::TryRecvError> {
        self.small.try_recv()
    }
    pub fn pop_big(&self) -> Option<T> {
        lk(&self.shared.big).pop_front()
    }
}

impl<T: Wire> Queue<T> {
    /// The next big message, or the next part of one.
    fn next_big(&self) -> Option<T> {
        if let Some(p) = self.parts.borrow_mut().pop_front() {
            return Some(p);
        }
        // On its own line, so the lock is let go at once.
        let m = lk(&self.shared.big).pop_front();
        let m = m?;
        if !self.shared.parts.load(Relaxed) {
            return Some(m);
        }
        let json = serde_json::to_string(&m).ok()?;
        if json.len() > MAX_WHOLE {
            log::warn!("not sending something of {}: too much for one message", crate::files::human(json.len() as u64));
            return None;
        }
        if json.len() <= PART {
            return Some(m);
        }
        let id = self.next_id.get();
        self.next_id.set(id.wrapping_add(1));
        let mut parts = self.parts.borrow_mut();
        let mut rest = json.as_str();
        while !rest.is_empty() {
            let mut n = rest.len().min(PART);
            while !rest.is_char_boundary(n) {
                n -= 1;
            }
            let (now, later) = rest.split_at(n);
            parts.push_back(T::part(id, later.is_empty(), now.to_string()));
            rest = later;
        }
        parts.pop_front()
    }

    /// The next message to send: anything small first, else one big one or
    /// part. None when nothing came within `wait`; Err when all senders are gone.
    pub fn next(&self, held: &mut Option<T>, wait: Duration) -> Result<Option<T>, ()> {
        let first = match held.take() {
            Some(m) => Some(m),
            None => match self.small.try_recv() {
                Ok(m) => Some(m),
                Err(mpsc::TryRecvError::Disconnected) => return Err(()),
                Err(mpsc::TryRecvError::Empty) => {
                    if let Some(m) = self.next_big() {
                        return Ok(Some(m));
                    }
                    match self.small.recv_timeout(wait) {
                        Ok(m) => Some(m),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return Err(()),
                    }
                }
            },
        };
        let Some(mut m) = first else { return Ok(None) };
        while let Ok(next) = self.small.try_recv() {
            if m.replaced_by(&next) {
                m = next;
            } else {
                *held = Some(next);
                break;
            }
        }
        Ok(Some(m))
    }

    /// Send everything until the connection or the senders are gone.
    pub fn run(self, mut tx: FrameSender, stream: TcpStream) {
        // Little waits inside the system: what's queued there can't be overtaken.
        let _ = socket2::SockRef::from(&stream).set_send_buffer_size(64 * 1024);
        let mut held = None;
        while let Ok(next) = self.next(&mut held, Duration::from_millis(25)) {
            let Some(m) = next else { continue };
            if let Err(e) = tx.send(&m) {
                if e.kind() == std::io::ErrorKind::InvalidInput {
                    log::warn!("didn't send one message: {e}"); // too big: nothing went out
                    continue;
                }
                let _ = stream.shutdown(Shutdown::Both);
                break;
            }
        }
        self.shared.gone.store(true, Relaxed);
        lk(&self.shared.big).clear();
    }
}

/// Puts parts back together.
#[derive(Default)]
pub struct Assembler {
    id: Option<u32>,
    text: String,
}

impl Assembler {
    /// Add a part; the whole message once its last part is in.
    pub fn add<T: Wire>(&mut self, id: u32, last: bool, data: &str) -> Option<T> {
        if self.id != Some(id) {
            self.id = Some(id);
            self.text.clear();
        }
        if self.text.len() + data.len() > MAX_WHOLE {
            log::warn!("ignoring a message in parts: too big");
            *self = Assembler { id: Some(id), text: String::new() };
            return None;
        }
        self.text.push_str(data);
        if !last {
            return None;
        }
        self.id = None;
        let text = std::mem::take(&mut self.text);
        serde_json::from_str(&text).map_err(|e| log::debug!("a message in parts made no sense: {e}")).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::ToClient;

    fn drain(q: &Queue<ToClient>) -> Vec<ToClient> {
        let (mut held, mut out) = (None, Vec::new());
        while let Ok(Some(m)) = q.next(&mut held, Duration::ZERO) {
            out.push(m);
        }
        out
    }

    #[test]
    fn a_key_overtakes_a_picture() {
        let (out, q) = queue::<ToClient>();
        out.peer_version(4);
        out.send_big(ToClient::ClipboardImage { png: "x".repeat(300_000) });
        let mut held = None;
        assert!(matches!(q.next(&mut held, Duration::ZERO), Ok(Some(ToClient::Part { .. }))));
        out.send(ToClient::Key { code: 30, down: true });
        assert!(matches!(q.next(&mut held, Duration::ZERO), Ok(Some(ToClient::Key { .. }))), "between two parts");
        assert!(matches!(q.next(&mut held, Duration::ZERO), Ok(Some(ToClient::Part { .. }))), "then the picture goes on");
    }

    #[test]
    fn parts_make_the_whole_again() {
        let (out, q) = queue::<ToClient>();
        out.peer_version(4);
        let text = "naïve \"quotes\" 日本語\n".repeat(5000);
        out.send_big(ToClient::Clipboard { text: text.clone() });
        let parts = drain(&q);
        assert!(parts.len() > 2);
        let mut a = Assembler::default();
        let mut whole = None;
        for p in parts {
            let ToClient::Part { id, last, data } = p else { panic!("only parts") };
            assert!(data.len() <= PART);
            whole = a.add::<ToClient>(id, last, &data);
        }
        assert!(matches!(whole, Some(ToClient::Clipboard { text: t }) if t == text));
    }

    #[test]
    fn older_versions_get_it_whole() {
        let (out, q) = queue::<ToClient>();
        out.peer_version(3);
        out.send_big(ToClient::ClipboardImage { png: "x".repeat(300_000) });
        assert!(matches!(drain(&q)[..], [ToClient::ClipboardImage { .. }]));
    }

    #[test]
    fn only_the_latest_pointer_position_is_sent_and_keys_keep_their_order() {
        let (out, q) = queue::<ToClient>();
        for m in [
            ToClient::Move { x: 1, y: 1 },
            ToClient::Move { x: 2, y: 2 },
            ToClient::Key { code: 30, down: true },
            ToClient::Move { x: 3, y: 3 },
            ToClient::Key { code: 30, down: false },
        ] {
            out.send(m);
        }
        let got: Vec<String> = drain(&q).iter().map(|m| format!("{m:?}")).collect();
        assert_eq!(got.len(), 4, "{got:?}");
        assert!(got[0].contains("x: 2") && got[1].contains("down: true") && got[2].contains("x: 3") && got[3].contains("down: false"));
    }
}
