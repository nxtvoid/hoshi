//! A Chrome DevTools Protocol connection over the browser's WebSocket: calls that wait for
//! their answer, and events for whoever listens.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Message, WebSocket};

pub(super) const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the socket thread waits for the browser before sending what is queued.
const POLL: Duration = Duration::from_millis(4);
/// How often a call that waits looks at whether to give up.
const STOP_POLL: Duration = Duration::from_millis(25);

/// What the browser may say at once: a large page's accessibility tree is larger than what is
/// allowed by default.
const MAX_MESSAGE: usize = 96 << 20;

const QUEUED: u8 = 0;
const CLAIMED: u8 = 1;
const CANCELLED: u8 = 2;

type Reply = mpsc::Sender<CallOutcome>;
type Listener = Box<dyn Fn(&CdpEvent, u64) -> bool + Send>;
type BeforeSend = Box<dyn FnOnce() -> Option<String> + Send>;

pub(super) struct CallOutcome {
    pub(super) result: Result<Value, String>,
    #[cfg(test)]
    pub(super) seq: u64,
    pub(super) send_seq: u64,
    pub(super) sent: bool,
}

struct Pending {
    reply: Reply,
    dispatch: Arc<AtomicU8>,
    send_seq: Arc<AtomicU64>,
}

pub(super) struct Outgoing {
    id: u64,
    pub(super) text: String,
    cancel: Option<BeforeSend>,
    dispatch: Arc<AtomicU8>,
    send_seq: Arc<AtomicU64>,
}

/// Something the browser reported on its own.
#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
    /// The page session it came from; `None` for the browser's own.
    pub session_id: Option<String>,
}

pub struct Connection {
    outgoing: mpsc::Sender<Outgoing>,
    pending: Arc<Mutex<HashMap<u64, Pending>>>,
    listeners: Arc<Mutex<Vec<Listener>>>,
    next_id: AtomicU64,
    wire_seq: Arc<AtomicU64>,
    /// Until the socket closes, as when the browser quits or crashes.
    open: Arc<AtomicBool>,
}

impl Connection {
    /// Connects to `url`, the `ws://` address the browser printed when it started.
    pub fn connect(url: &str) -> Result<Self, String> {
        let address = url
            .strip_prefix("ws://")
            .and_then(|rest| rest.split('/').next())
            .ok_or_else(|| format!("not a DevTools address: {url}"))?;
        let stream = TcpStream::connect(address).map_err(|error| error.to_string())?;
        let limits = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let (socket, _) = tungstenite::client::client_with_config(url, stream, Some(limits))
            .map_err(|error| error.to_string())?;
        socket
            .get_ref()
            .set_read_timeout(Some(POLL))
            .map_err(|error| error.to_string())?;
        let (outgoing, queued) = mpsc::channel::<Outgoing>();
        let pending = Arc::<Mutex<HashMap<u64, Pending>>>::default();
        let listeners = Arc::<Mutex<Vec<Listener>>>::default();
        let wire_seq = Arc::new(AtomicU64::new(0));
        let open = Arc::new(AtomicBool::new(true));
        let (waiting, listening, seq, running) = (
            pending.clone(),
            listeners.clone(),
            wire_seq.clone(),
            open.clone(),
        );
        thread::spawn(move || {
            run(socket, &queued, &waiting, &listening, &seq);
            drop(queued);
            running.store(false, Ordering::Release);
            for (_, entry) in lock(&waiting).drain() {
                let _ = entry.reply.send(CallOutcome {
                    result: Err("the browser closed".into()),
                    #[cfg(test)]
                    seq: 0,
                    send_seq: entry.send_seq.load(Ordering::Acquire),
                    sent: entry.dispatch.load(Ordering::Acquire) == CLAIMED,
                });
            }
        });
        Ok(Self {
            outgoing,
            pending,
            listeners,
            next_id: AtomicU64::new(1),
            wire_seq,
            open,
        })
    }

    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    pub fn wire_seq(&self) -> u64 {
        self.wire_seq.load(Ordering::Acquire)
    }

    /// Calls `method` on the browser, or on a page when `session` names its session.
    pub fn call(
        &self,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> Result<Value, String> {
        self.call_within(method, params, session, CALL_TIMEOUT)
    }

    /// Sends `method` without waiting for its reply.
    pub fn notify(&self, method: &str, params: Value, session: Option<&str>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        let _ = self.outgoing.send(Outgoing {
            id,
            text: message.to_string(),
            cancel: None,
            dispatch: Arc::new(AtomicU8::new(QUEUED)),
            send_seq: Arc::new(AtomicU64::new(0)),
        });
    }

    pub fn call_within(
        &self,
        method: &str,
        params: Value,
        session: Option<&str>,
        timeout: Duration,
    ) -> Result<Value, String> {
        self.call_unless(method, params, session, timeout, || None)
    }

    /// Calls `method`, giving up with what `stopped` says as soon as it says something.
    pub fn call_unless(
        &self,
        method: &str,
        params: Value,
        session: Option<&str>,
        timeout: Duration,
        stopped: impl Fn() -> Option<String>,
    ) -> Result<Value, String> {
        self.call_guarded(method, params, session, timeout, None, stopped)
            .result
    }

    /// Calls `method`, cancelling before the socket write if `before_send` returns a reason,
    /// or giving up while waiting if `stopped` returns one.
    pub(super) fn call_guarded(
        &self,
        method: &str,
        params: Value,
        session: Option<&str>,
        timeout: Duration,
        before_send: Option<BeforeSend>,
        stopped: impl Fn() -> Option<String>,
    ) -> CallOutcome {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        let dispatch = Arc::new(AtomicU8::new(QUEUED));
        let send_seq = Arc::new(AtomicU64::new(0));
        let (reply, answer) = mpsc::channel();
        lock(&self.pending).insert(
            id,
            Pending {
                reply,
                dispatch: dispatch.clone(),
                send_seq: send_seq.clone(),
            },
        );
        let outgoing = Outgoing {
            id,
            text: message.to_string(),
            cancel: before_send,
            dispatch: dispatch.clone(),
            send_seq: send_seq.clone(),
        };
        if self.outgoing.send(outgoing).is_err() {
            lock(&self.pending).remove(&id);
            return CallOutcome {
                result: Err("the browser closed".into()),
                #[cfg(test)]
                seq: 0,
                send_seq: 0,
                sent: false,
            };
        }
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let failed = match answer.recv_timeout(left.min(STOP_POLL)) {
                Ok(outcome) => return outcome,
                Err(mpsc::RecvTimeoutError::Timeout) if !left.is_zero() => match stopped() {
                    Some(reason) => reason,
                    None => continue,
                },
                Err(_) => format!("the browser didn't answer {method} in time"),
            };
            let sent = match dispatch.compare_exchange(
                QUEUED,
                CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => false,
                Err(state) => state == CLAIMED,
            };
            if lock(&self.pending).remove(&id).is_none()
                && let Ok(outcome) = answer.try_recv()
            {
                return outcome;
            }
            return CallOutcome {
                result: Err(failed),
                #[cfg(test)]
                seq: 0,
                send_seq: send_seq.load(Ordering::Acquire),
                sent,
            };
        }
    }

    /// Registers `listener` in wire order, before later replies; returning `false` removes it.
    /// It must not wait for CDP.
    pub fn add_listener(&self, listener: impl Fn(&CdpEvent, u64) -> bool + Send + 'static) {
        lock(&self.listeners).push(Box::new(listener));
    }

    /// Runs `observe` in wire order, before later replies. It must not wait for CDP.
    #[cfg(test)]
    pub fn subscribe_with(
        &self,
        observe: impl Fn(&CdpEvent, u64) + Send + 'static,
    ) -> mpsc::Receiver<CdpEvent> {
        let (sender, receiver) = mpsc::channel();
        self.add_listener(move |event, seq| {
            observe(event, seq);
            sender.send(event.clone()).is_ok()
        });
        receiver
    }
}

#[cfg(test)]
impl Connection {
    /// A connection to no browser, whose events the test reports itself.
    pub fn offline() -> Self {
        let (outgoing, _) = mpsc::channel();
        Self {
            outgoing,
            pending: Arc::default(),
            listeners: Arc::default(),
            next_id: AtomicU64::new(1),
            wire_seq: Arc::default(),
            open: Arc::default(),
        }
    }

    /// A connection to a browser that takes every call and never answers.
    pub(super) fn unanswered() -> (Self, mpsc::Receiver<Outgoing>) {
        let (outgoing, sent) = mpsc::channel();
        let connection = Self {
            outgoing,
            pending: Arc::default(),
            listeners: Arc::default(),
            next_id: AtomicU64::new(1),
            wire_seq: Arc::default(),
            open: Arc::new(AtomicBool::new(true)),
        };
        (connection, sent)
    }

    /// Hands `event` to every listener still there; returns how many took it.
    pub fn report(&self, event: &CdpEvent) -> usize {
        let seq = self.wire_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let mut listeners = lock(&self.listeners);
        listeners.retain(|listener| listener(event, seq));
        listeners.len()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Owns the socket: sends what is queued, reads what the browser says, until either closes.
fn run(
    mut socket: WebSocket<TcpStream>,
    queued: &mpsc::Receiver<Outgoing>,
    pending: &Mutex<HashMap<u64, Pending>>,
    listeners: &Mutex<Vec<Listener>>,
    wire_seq: &AtomicU64,
) {
    'serve: loop {
        loop {
            match queued.try_recv() {
                Ok(outgoing) => {
                    if let Some(cancel) = outgoing.cancel
                        && let Some(reason) = cancel()
                    {
                        let won = outgoing
                            .dispatch
                            .compare_exchange(
                                QUEUED,
                                CANCELLED,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            )
                            .is_ok();
                        if let Some(entry) = lock(pending).remove(&outgoing.id)
                            && won
                        {
                            let _ = entry.reply.send(CallOutcome {
                                result: Err(reason),
                                #[cfg(test)]
                                seq: 0,
                                send_seq: 0,
                                sent: false,
                            });
                        }
                        continue;
                    }
                    // Store send_seq before CLAIMED so a caller observing CLAIMED always sees it.
                    let send_seq = wire_seq.fetch_add(1, Ordering::AcqRel) + 1;
                    outgoing.send_seq.store(send_seq, Ordering::Release);
                    if outgoing
                        .dispatch
                        .compare_exchange(QUEUED, CLAIMED, Ordering::AcqRel, Ordering::Acquire)
                        .is_err()
                    {
                        lock(pending).remove(&outgoing.id);
                        continue;
                    }
                    if let Err(error) = socket.send(Message::text(outgoing.text))
                        && !transient(&error)
                    {
                        break 'serve;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => break 'serve,
            }
        }
        match socket.read() {
            Ok(Message::Text(text)) => dispatch(text.as_str(), pending, listeners, wire_seq),
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(error) if transient(&error) => {}
            Err(_) => break,
        }
    }
}

/// The read timeout ran out, or a signal cut the call short, as a child process ending does
/// on Linux: the socket is still open, and a frame half sent or read stays buffered.
fn transient(error: &tungstenite::Error) -> bool {
    matches!(
        error,
        tungstenite::Error::Io(error)
            if matches!(
                error.kind(),
                ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
            )
    )
}

fn dispatch(
    text: &str,
    pending: &Mutex<HashMap<u64, Pending>>,
    listeners: &Mutex<Vec<Listener>>,
    wire_seq: &AtomicU64,
) {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return;
    };
    if let Some(id) = value["id"].as_u64() {
        #[cfg(test)]
        let seq = wire_seq.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(entry) = lock(pending).remove(&id) {
            let result = match value.get("error") {
                Some(error) => Err(error["message"]
                    .as_str()
                    .unwrap_or("the browser refused")
                    .to_owned()),
                None => Ok(value["result"].clone()),
            };
            let _ = entry.reply.send(CallOutcome {
                result,
                #[cfg(test)]
                seq,
                send_seq: entry.send_seq.load(Ordering::Acquire),
                sent: true,
            });
        }
        return;
    }
    let Some(method) = value["method"].as_str() else {
        return;
    };
    let seq = wire_seq.fetch_add(1, Ordering::AcqRel) + 1;
    let event = CdpEvent {
        method: method.to_owned(),
        params: value["params"].clone(),
        session_id: value["sessionId"].as_str().map(str::to_owned),
    };
    lock(listeners).retain(|listener| listener(&event, seq));
}

#[cfg(test)]
mod tests {
    use super::{Connection, transient};
    use serde_json::json;
    use std::io::{Error, ErrorKind};
    use std::time::{Duration, Instant};

    #[test]
    fn a_signal_or_a_timeout_keeps_the_socket_open() {
        let io = |kind: ErrorKind| tungstenite::Error::Io(Error::from(kind));
        assert!(transient(&io(ErrorKind::Interrupted)));
        assert!(transient(&io(ErrorKind::WouldBlock)));
        assert!(transient(&io(ErrorKind::TimedOut)));
        assert!(!transient(&io(ErrorKind::ConnectionReset)));
        assert!(!transient(&tungstenite::Error::ConnectionClosed));
    }

    #[test]
    fn a_call_the_browser_never_answers_gives_up_in_time() {
        let (connection, sent) = Connection::unanswered();
        let started = Instant::now();

        let result = connection.call_within(
            "Page.navigate",
            json!({}),
            Some("page"),
            Duration::from_millis(200),
        );

        assert_eq!(
            result,
            Err("the browser didn't answer Page.navigate in time".into())
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(sent.try_recv().unwrap().text.contains("Page.navigate"));
        assert!(connection.pending.lock().unwrap().is_empty());
    }

    #[test]
    fn a_closed_browser_fails_calls_at_once() {
        let connection = Connection::offline();
        let started = Instant::now();
        let result = connection.call("Page.navigate", json!({}), None);
        assert_eq!(result, Err("the browser closed".into()));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn wire_order_and_before_send_cancel_match_socket_order() {
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};
        use tungstenite::Message;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let server_seen = seen.clone();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            while let Ok(Message::Text(text)) = socket.read() {
                let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                let id = value["id"].as_u64().unwrap();
                let method = value["method"].as_str().unwrap().to_owned();
                server_seen.lock().unwrap().push(method.clone());
                if method == "first" {
                    socket
                        .send(Message::text(
                            json!({
                                "method": "Page.frameNavigated",
                                "sessionId": "s",
                                "params": { "frame": {} }
                            })
                            .to_string(),
                        ))
                        .unwrap();
                }
                socket
                    .send(Message::text(json!({ "id": id, "result": {} }).to_string()))
                    .unwrap();
                if method == "done" {
                    break;
                }
            }
        });

        let connection = Connection::connect(&format!("ws://{address}")).unwrap();
        let event_seq = Arc::new(Mutex::new(None::<u64>));
        let observed = event_seq.clone();
        let _events = connection.subscribe_with(move |event, seq| {
            if event.method == "Page.frameNavigated" {
                *observed.lock().unwrap() = Some(seq);
            }
        });

        let first = connection.call_guarded(
            "first",
            json!({}),
            Some("s"),
            Duration::from_secs(5),
            None,
            || None,
        );
        assert!(first.result.is_ok());
        assert!(first.sent);
        let nav_seq = event_seq.lock().unwrap().unwrap();
        assert!(
            nav_seq < first.seq,
            "event arrived before reply on the wire"
        );

        let cancelled = connection.call_guarded(
            "cancelled",
            json!({}),
            Some("s"),
            Duration::from_secs(5),
            Some(Box::new(|| Some("stale".into()))),
            || None,
        );
        assert_eq!(cancelled.result, Err("stale".into()));
        assert!(!cancelled.sent);

        let done = connection.call_guarded(
            "done",
            json!({}),
            Some("s"),
            Duration::from_secs(5),
            None,
            || None,
        );
        assert!(done.result.is_ok());
        server.join().unwrap();

        assert_eq!(*seen.lock().unwrap(), vec!["first", "done"]);
    }

    #[test]
    fn timed_out_queued_request_is_cancelled_and_shutdown_preserves_sent() {
        use std::net::TcpListener;

        let (connection, queued) = Connection::unanswered();
        let outcome = connection.call_guarded(
            "Input.dispatchMouseEvent",
            json!({}),
            Some("s"),
            Duration::from_millis(80),
            None,
            || None,
        );
        assert!(!outcome.sent);
        let outgoing = queued.try_recv().unwrap();
        assert_eq!(
            outgoing.dispatch.load(std::sync::atomic::Ordering::Acquire),
            super::CANCELLED
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            let _ = socket.read();
            let _ = socket.close(None);
        });
        let connection = Connection::connect(&format!("ws://{address}")).unwrap();
        let closed = connection.call_guarded(
            "Input.dispatchMouseEvent",
            json!({}),
            Some("s"),
            Duration::from_secs(5),
            None,
            || None,
        );
        assert_eq!(closed.result, Err("the browser closed".into()));
        assert!(closed.sent);
        let _ = server.join();
    }
}
