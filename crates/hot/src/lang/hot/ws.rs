//! WebSocket client module for ::hot::ws functions
//!
//! Provides bidirectional WebSocket connections using tokio-tungstenite,
//! bridged to the synchronous Hot VM via mpsc channels.

use crate::lang::hot::iter::{HotIterator, IteratorBox};
use crate::lang::hot::r#type::HotResult;
use crate::outbound::DestinationPolicy;
use crate::val::Val;
use crate::val::ValIndexMap;
use futures::{SinkExt, StreamExt};
use serde_json::Value as JsonValue;
use std::any::Any;
use std::hash::Hasher;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::tungstenite::http;

type WsReceiver = Arc<Mutex<mpsc::Receiver<Result<Val, String>>>>;

fn err_val(msg: String) -> Val {
    Val::err(Val::from(msg))
}

// ----------------------------------------------------------------------------
// WsReceiverHolder — type-erased holder for the raw mpsc receiver
// Used for timeout-based receive without downcasting through dyn HotIterator
// ----------------------------------------------------------------------------

#[derive(Debug)]
struct WsReceiverHolder {
    receiver: WsReceiver,
}

impl crate::val::ValBox for WsReceiverHolder {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
    fn clone_box(&self) -> Box<dyn crate::val::ValBox> {
        Box::new(WsReceiverHolder {
            receiver: Arc::clone(&self.receiver),
        })
    }
    fn equals(&self, other: &dyn crate::val::ValBox) -> bool {
        other
            .as_any()
            .downcast_ref::<WsReceiverHolder>()
            .is_some_and(|o| Arc::ptr_eq(&self.receiver, &o.receiver))
    }
    fn hash(&self, _state: &mut dyn Hasher) {}
    fn to_string(&self) -> String {
        "WsReceiverHolder".to_string()
    }
    fn compare(&self, _other: &dyn crate::val::ValBox) -> Option<std::cmp::Ordering> {
        None
    }
    fn serialize_json(&self) -> Result<serde_json::Value, String> {
        Ok(serde_json::json!({"$type": "WsReceiverHolder"}))
    }
    fn type_name(&self) -> &'static str {
        "WsReceiverHolder"
    }
}

// ----------------------------------------------------------------------------
// WsCommand — messages from the Hot VM to the background write task
// ----------------------------------------------------------------------------

enum WsCommand {
    Send(Message),
    Close,
}

// ----------------------------------------------------------------------------
// WsConnectionHandle — opaque handle stored in Val::Box for send/close
// ----------------------------------------------------------------------------

#[derive(Debug)]
pub struct WsConnectionHandle {
    id: String,
    write_tx: mpsc::Sender<WsCommand>,
    closed: Arc<AtomicBool>,
}

impl crate::val::ValBox for WsConnectionHandle {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }

    fn clone_box(&self) -> Box<dyn crate::val::ValBox> {
        Box::new(WsConnectionHandle {
            id: self.id.clone(),
            write_tx: self.write_tx.clone(),
            closed: Arc::clone(&self.closed),
        })
    }

    fn equals(&self, other: &dyn crate::val::ValBox) -> bool {
        other
            .as_any()
            .downcast_ref::<WsConnectionHandle>()
            .is_some_and(|o| self.id == o.id)
    }

    fn hash(&self, _state: &mut dyn Hasher) {}

    fn to_string(&self) -> String {
        format!("WsConnection<{}>", self.id)
    }

    fn compare(&self, _other: &dyn crate::val::ValBox) -> Option<std::cmp::Ordering> {
        None
    }

    fn serialize_json(&self) -> Result<serde_json::Value, String> {
        Ok(serde_json::json!({
            "$type": "WsConnection",
            "id": self.id
        }))
    }

    fn type_name(&self) -> &'static str {
        "WsConnection"
    }
}

// Implement Debug for WsCommand so the mpsc channel compiles with diagnostics
impl std::fmt::Debug for WsCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WsCommand::Send(_) => write!(f, "WsCommand::Send(...)"),
            WsCommand::Close => write!(f, "WsCommand::Close"),
        }
    }
}

// ----------------------------------------------------------------------------
// WsMessageIterator — yields incoming WebSocket messages to the Hot VM
// ----------------------------------------------------------------------------

#[derive(Debug)]
pub struct WsMessageIterator {
    receiver: WsReceiver,
    done: bool,
}

impl HotIterator for WsMessageIterator {
    fn next(&mut self) -> Result<(Val, bool), String> {
        if self.done {
            return Ok((Val::Null, true));
        }

        let chunk: Result<Option<Val>, String> = {
            let _parked = super::native_io::park_current().map_err(|e| e.to_string())?;
            let mut guard = self.receiver.lock().map_err(|e| e.to_string())?;
            match super::native_io::recv_blocking(&mut guard, None)? {
                super::native_io::Received::Item(value) => value.map(Some),
                super::native_io::Received::Closed | super::native_io::Received::TimedOut => {
                    Ok(None)
                }
            }
        };
        let chunk = chunk?;

        match chunk {
            Some(val) => Ok((val, false)),
            None => {
                self.done = true;
                Ok((Val::Null, true))
            }
        }
    }

    fn stream_data_type(&self) -> Option<&str> {
        Some("ws:message")
    }

    fn should_emit_stream_data(&self) -> bool {
        true
    }
}

// ----------------------------------------------------------------------------
// Public API functions
// ----------------------------------------------------------------------------

/// Connect to a WebSocket server.
///
/// # Arguments
/// * 1 arg:  url (Str)
/// * 2 args: url (Str), options (Map with optional `headers`, `subprotocols`)
///
/// # Returns
/// A Map `{id: Str, messages: Iterator, $ws: WsConnectionHandle}`
pub fn connect(args: &[Val]) -> HotResult<Val> {
    connect_with_policy(args, DestinationPolicy::AllowPrivate)
}

/// `connect` for user code, which reaches only the destinations its outbound
/// policy allows, as with `::hot::http` and `::hot::tcp`.
pub fn connect_vm(
    vm: &mut crate::lang::runtime::vm::VirtualMachine,
    args: &[Val],
) -> HotResult<Val> {
    connect_with_policy(args, DestinationPolicy::from_vm(vm))
}

/// One option, untyped, from a plain map or a typed one such as
/// `WsOptions({...})`. `None` when it is left out or null.
fn option(fn_name: &str, options: Option<&Val>, name: &str) -> Result<Option<Val>, Val> {
    let options = match options.map(super::r#type::untype_recursive) {
        None | Some(HotResult::Ok(Val::Null)) => return Ok(None),
        Some(HotResult::Ok(options @ Val::Map(_))) => options,
        Some(HotResult::Ok(_)) => {
            return Err(err_val(format!("{fn_name}: options must be a map")));
        }
        Some(HotResult::Err(e)) => return Err(e),
    };
    Ok(options.get(name).filter(|value| *value != Val::Null))
}

fn connect_with_policy(args: &[Val], policy: DestinationPolicy) -> HotResult<Val> {
    if args.is_empty() || args.len() > 2 {
        return HotResult::Err(err_val(
            "::hot::ws/connect: expected 1-2 args (url [, options])".to_string(),
        ));
    }

    let url = match &args[0] {
        Val::Str(s) => s.to_string(),
        _ => {
            return HotResult::Err(err_val(
                "::hot::ws/connect: url must be a string".to_string(),
            ));
        }
    };

    let headers = match option("::hot::ws/connect", args.get(1), "headers") {
        Ok(None) => ValIndexMap::default(),
        Ok(Some(Val::Map(headers))) => (*headers).clone().into_inner(),
        Ok(Some(_)) => {
            return HotResult::Err(err_val(
                "::hot::ws/connect: headers must be a map".to_string(),
            ));
        }
        Err(e) => return HotResult::Err(e),
    };

    super::native_io::block_on_hot("::hot::ws/connect", async {
        ws_connect_async(&url, &headers, &policy).await
    })
}

/// Open the TCP connection for `request`, to addresses `policy` allows,
/// resolved immediately before connecting.
async fn connect_socket(
    request: &Request,
    policy: &DestinationPolicy,
) -> Result<TcpStream, String> {
    if policy.egress_proxy().is_some() {
        // The proxy carries HTTP(S) requests only.
        return Err(
            "WebSocket connections are unavailable when outbound traffic must use the egress proxy"
                .to_string(),
        );
    }
    let uri = request.uri();
    let default_port = match uri.scheme_str() {
        Some("ws") => 80,
        Some("wss") => 443,
        _ => return Err("URL scheme must be ws or wss".to_string()),
    };
    let host = uri.host().ok_or("URL must include a host")?;
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    let addrs = policy
        .resolve_host(host, uri.port_u16().unwrap_or(default_port))
        .await?;
    TcpStream::connect(addrs.as_slice())
        .await
        .map_err(|e| format!("connection failed: {e}"))
}

async fn ws_connect_async(
    url: &str,
    headers: &ValIndexMap,
    policy: &DestinationPolicy,
) -> HotResult<Val> {
    let mut request = match url.into_client_request() {
        Ok(r) => r,
        Err(e) => return HotResult::Err(err_val(format!("::hot::ws/connect: invalid URL: {}", e))),
    };

    for (key, value) in headers.iter() {
        if let (Val::Str(k), Val::Str(v)) = (key, value) {
            let header_value: http::HeaderValue = match v.parse() {
                Ok(hv) => hv,
                Err(e) => {
                    return HotResult::Err(err_val(format!(
                        "::hot::ws/connect: invalid header value for '{}': {}",
                        k, e
                    )));
                }
            };
            if let Ok(header_name) = k.parse::<http::HeaderName>() {
                request.headers_mut().insert(header_name, header_value);
            }
        }
    }

    let socket = match connect_socket(&request, policy).await {
        Ok(socket) => socket,
        Err(e) => return HotResult::Err(err_val(format!("::hot::ws/connect: {e}"))),
    };
    let (ws_stream, _response) =
        match tokio_tungstenite::client_async_tls_with_config(request, socket, None, None).await {
            Ok(r) => r,
            Err(e) => {
                return HotResult::Err(err_val(format!(
                    "::hot::ws/connect: connection failed: {}",
                    e
                )));
            }
        };

    let (mut write, mut read) = ws_stream.split();

    let conn_id = uuid::Uuid::new_v4().to_string();
    let closed = Arc::new(AtomicBool::new(false));

    let (write_tx, mut write_rx) = mpsc::channel::<WsCommand>(32);
    let (msg_tx, msg_rx) = mpsc::channel::<Result<Val, String>>(32);

    let closed_for_read = Arc::clone(&closed);

    // Background write task: drains commands from the Hot VM
    tokio::spawn(async move {
        while let Some(cmd) = write_rx.recv().await {
            match cmd {
                WsCommand::Send(msg) => {
                    if let Err(e) = write.send(msg).await {
                        tracing::warn!("WebSocket write error: {}", e);
                        break;
                    }
                }
                WsCommand::Close => {
                    let _ = write.close().await;
                    break;
                }
            }
        }
    });

    // Background read task: forwards incoming messages to the Hot VM
    tokio::spawn(async move {
        while let Some(msg_result) = read.next().await {
            match msg_result {
                Ok(msg) => {
                    let val = match &msg {
                        Message::Text(text) => {
                            let s = text.to_string();
                            match serde_json::from_str::<JsonValue>(&s) {
                                Ok(json) => serde_json::from_value(json).unwrap_or(Val::from(s)),
                                Err(_) => Val::from(s),
                            }
                        }
                        Message::Binary(data) => Val::bytes(data.to_vec()),
                        Message::Close(_) => {
                            closed_for_read.store(true, Ordering::Relaxed);
                            break;
                        }
                        Message::Ping(_) | Message::Pong(_) => continue,
                        _ => continue,
                    };
                    if msg_tx.send(Ok(val)).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = msg_tx.send(Err(format!("WebSocket error: {}", e))).await;
                    closed_for_read.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
    });

    let msg_rx_arc = Arc::new(Mutex::new(msg_rx));
    let iterator = WsMessageIterator {
        receiver: Arc::clone(&msg_rx_arc),
        done: false,
    };
    let iter_box = IteratorBox::new(Box::new(iterator));

    let handle = WsConnectionHandle {
        id: conn_id.clone(),
        write_tx,
        closed,
    };

    let rx_holder = WsReceiverHolder {
        receiver: msg_rx_arc,
    };

    let mut conn_map: ValIndexMap = ValIndexMap::default();
    conn_map.insert(Val::from("id"), Val::from(conn_id));
    conn_map.insert(Val::from("messages"), Val::Box(Box::new(iter_box)));
    conn_map.insert(Val::from("$ws"), Val::Box(Box::new(handle)));
    conn_map.insert(Val::from("$ws_rx"), Val::Box(Box::new(rx_holder)));

    HotResult::Ok(Val::map(conn_map))
}

/// Send a message over an open WebSocket connection.
///
/// # Arguments
/// * `conn` - WsConnection map (from `connect`)
/// * `data` - Data to send (Str → text frame, Bytes → binary frame, Map/Vec → JSON text frame)
///
/// # Returns
/// `true` on success
pub fn send(args: &[Val]) -> HotResult<Val> {
    if args.len() != 2 {
        return HotResult::Err(err_val(
            "::hot::ws/send: expected 2 args (connection, data)".to_string(),
        ));
    }

    let handle = match extract_handle("::hot::ws/send", &args[0]) {
        Ok(h) => h,
        Err(e) => return HotResult::Err(e),
    };

    if handle.closed.load(Ordering::Relaxed) {
        return HotResult::Err(err_val("::hot::ws/send: connection is closed".to_string()));
    }

    crate::validate_expansion!("::hot::ws/send", &args[1..2]);
    let message = val_to_message(&args[1]);

    match super::native_io::block_on_result("::hot::ws/send", async {
        handle
            .write_tx
            .send(WsCommand::Send(message))
            .await
            .map_err(|e| Val::from(e.to_string()))
    }) {
        Ok(()) => HotResult::Ok(Val::from(true)),
        Err(e) => HotResult::Err(err_val(format!("::hot::ws/send: send failed: {}", e))),
    }
}

/// Receive a single message from a WebSocket connection.
///
/// # Arguments
/// * `conn` - WsConnection map (from `connect`)
/// * `opts` (optional) - Map with options: `{timeout: Int}` (milliseconds)
///
/// Blocks until a message arrives, the connection closes (returns Null),
/// or the timeout expires (returns Null).
pub fn receive(args: &[Val]) -> HotResult<Val> {
    if args.is_empty() || args.len() > 2 {
        return HotResult::Err(err_val(
            "::hot::ws/receive: expected 1-2 args (connection, opts?)".to_string(),
        ));
    }

    let timeout_ms = match option("::hot::ws/receive", args.get(1), "timeout") {
        Ok(None) => None,
        Ok(Some(timeout)) => {
            let ms = match &timeout {
                Val::Int(ms) => Some(*ms),
                Val::Dec(ms) => ms.floor().to_i64().ok(),
                _ => None,
            };
            let Some(ms) = ms.and_then(|ms| u64::try_from(ms).ok()) else {
                return HotResult::Err(err_val(
                    "::hot::ws/receive: timeout must be a number of milliseconds, 0 or more"
                        .to_string(),
                ));
            };
            Some(ms)
        }
        Err(e) => return HotResult::Err(e),
    };

    let iter_box = match extract_messages_iter("::hot::ws/receive", &args[0]) {
        Ok(ib) => ib,
        Err(e) => return HotResult::Err(e),
    };

    let mut guard = match iter_box.inner.lock() {
        Ok(g) => g,
        Err(e) => return HotResult::Err(err_val(format!("::hot::ws/receive: lock error: {}", e))),
    };

    // Use a wrapper that supports timeout via try_recv polling on the raw receiver
    if let Some(ms) = timeout_ms {
        // Access the raw receiver from the WsMessageIterator inside the IteratorBox.
        // The IteratorBox stores an Arc<Mutex<Box<dyn HotIterator>>>, and we can't
        // downcast through the trait object. Instead, we access the receiver stored
        // on the connection map directly.
        let receiver = match extract_raw_receiver("::hot::ws/receive", &args[0]) {
            Ok(r) => r,
            Err(e) => return HotResult::Err(e),
        };
        // A timeout too large to represent is no timeout.
        let deadline = std::time::Instant::now().checked_add(std::time::Duration::from_millis(ms));
        match receive_with_timeout_inner(&receiver, deadline) {
            Ok(Some(val)) => HotResult::Ok(val),
            Ok(None) => HotResult::Ok(Val::Null),
            Err(e) => HotResult::Err(err_val(format!("::hot::ws/receive: {}", e))),
        }
    } else {
        match guard.next() {
            Ok((val, done)) => {
                if done {
                    HotResult::Ok(Val::Null)
                } else {
                    HotResult::Ok(val)
                }
            }
            Err(e) => HotResult::Err(err_val(format!("::hot::ws/receive: {}", e))),
        }
    }
}

fn receive_with_timeout_inner(
    receiver: &WsReceiver,
    deadline: Option<std::time::Instant>,
) -> Result<Option<Val>, String> {
    let _parked = super::native_io::park_current().map_err(|e| e.to_string())?;
    let mut rx = receiver.lock().map_err(|e| e.to_string())?;
    match super::native_io::recv_blocking(&mut rx, deadline)? {
        super::native_io::Received::Item(Ok(val)) => Ok(Some(val)),
        super::native_io::Received::Item(Err(e)) => Err(e),
        super::native_io::Received::Closed | super::native_io::Received::TimedOut => Ok(None),
    }
}

/// Close a WebSocket connection.
pub fn close(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(err_val(
            "::hot::ws/close: expected 1 arg (connection)".to_string(),
        ));
    }

    let handle = match extract_handle("::hot::ws/close", &args[0]) {
        Ok(h) => h,
        Err(e) => return HotResult::Err(e),
    };
    handle.closed.store(true, Ordering::Relaxed);

    // Send the Close frame even when the run was cancelled or is past its
    // deadline, bounded so a backed-up writer can't hold close open.
    let _ = super::native_io::block_on_release(super::native_io::RELEASE_BOUND, async {
        handle.write_tx.send(WsCommand::Close).await
    });
    // An error means the writer is gone: the connection is already closed.
    HotResult::Ok(Val::from(true))
}

/// Check whether a WebSocket connection is still open.
pub fn is_open(args: &[Val]) -> HotResult<Val> {
    if args.len() != 1 {
        return HotResult::Err(err_val(
            "::hot::ws/is-open: expected 1 arg (connection)".to_string(),
        ));
    }

    let handle = match extract_handle("::hot::ws/is-open", &args[0]) {
        Ok(h) => h,
        Err(e) => return HotResult::Err(e),
    };
    HotResult::Ok(Val::from(!handle.closed.load(Ordering::Relaxed)))
}

// ----------------------------------------------------------------------------
// Helpers
// ----------------------------------------------------------------------------

fn extract_handle<'a>(fn_name: &str, conn: &'a Val) -> Result<&'a WsConnectionHandle, Val> {
    let conn_map = match conn {
        Val::Map(m) => m,
        _ => {
            return Err(err_val(format!(
                "{}: first arg must be a WsConnection",
                fn_name
            )));
        }
    };

    match conn_map.get(&Val::from("$ws")) {
        Some(Val::Box(b)) => match b.as_any().downcast_ref::<WsConnectionHandle>() {
            Some(h) => Ok(h),
            None => Err(err_val(format!("{}: invalid connection handle", fn_name))),
        },
        _ => Err(err_val(format!(
            "{}: invalid connection (missing $ws handle)",
            fn_name
        ))),
    }
}

fn extract_messages_iter<'a>(fn_name: &str, conn: &'a Val) -> Result<&'a IteratorBox, Val> {
    let conn_map = match conn {
        Val::Map(m) => m,
        _ => {
            return Err(err_val(format!(
                "{}: first arg must be a WsConnection",
                fn_name
            )));
        }
    };

    match conn_map.get(&Val::from("messages")) {
        Some(Val::Box(b)) => match b.as_any().downcast_ref::<IteratorBox>() {
            Some(ib) => Ok(ib),
            None => Err(err_val(format!("{}: invalid messages iterator", fn_name))),
        },
        _ => Err(err_val(format!(
            "{}: invalid connection (missing messages)",
            fn_name
        ))),
    }
}

fn extract_raw_receiver(fn_name: &str, conn: &Val) -> Result<WsReceiver, Val> {
    let conn_map = match conn {
        Val::Map(m) => m,
        _ => {
            return Err(err_val(format!(
                "{}: first arg must be a WsConnection",
                fn_name
            )));
        }
    };

    match conn_map.get(&Val::from("$ws_rx")) {
        Some(Val::Box(b)) => match b.as_any().downcast_ref::<WsReceiverHolder>() {
            Some(holder) => Ok(Arc::clone(&holder.receiver)),
            None => Err(err_val(format!("{}: invalid receiver holder", fn_name))),
        },
        _ => Err(err_val(format!(
            "{}: invalid connection (missing $ws_rx)",
            fn_name
        ))),
    }
}

fn val_to_message(val: &Val) -> Message {
    match val {
        Val::Str(s) => Message::Text(s.to_string().into()),
        Val::Bytes(b) => Message::Binary(b.to_vec().into()),
        Val::Map(_) | Val::Vec(_) => {
            let json_value: JsonValue = val.into();
            Message::Text(json_value.to_string().into())
        }
        Val::Null => Message::Text("null".into()),
        other => Message::Text(other.to_string().into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_val_to_message_str() {
        let val = Val::from("hello");
        let msg = val_to_message(&val);
        assert!(matches!(msg, Message::Text(_)));
    }

    #[test]
    fn test_val_to_message_map() {
        let mut map = ValIndexMap::default();
        map.insert(Val::from("type"), Val::from("test"));
        let val = Val::map(map);
        let msg = val_to_message(&val);
        assert!(matches!(msg, Message::Text(_)));
    }

    #[test]
    fn test_val_to_message_bytes() {
        let val = Val::bytes(vec![1, 2, 3]);
        let msg = val_to_message(&val);
        assert!(matches!(msg, Message::Binary(_)));
    }

    /// Start a WebSocket echo server; returns its port.
    async fn start_echo_server() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(socket).await else {
                        return;
                    };
                    while let Some(Ok(msg)) = ws.next().await {
                        if (msg.is_text() || msg.is_binary()) && ws.send(msg).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        port
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn headers_are_sent_from_plain_and_typed_options() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/", listener.local_addr().unwrap());
        let plain = crate::val!({"headers": {"X-Probe": "sent"}});
        let typed = crate::val!({"$type": "::hot::ws/WsOptions", "$val": plain.clone()});
        let typed_headers = crate::val!({
            "headers": {"$type": "::app/Headers", "$val": {"X-Probe": "sent"}}
        });
        for options in [plain, typed, typed_headers] {
            let args = [Val::from(url.clone()), options.clone()];
            let connecting = tokio::task::spawn_blocking(move || connect(&args));
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let read = tokio::io::AsyncReadExt::read_buf(&mut socket, &mut request);
                assert_ne!(read.await.unwrap(), 0, "the client hung up");
            }
            // The request is all this test needs; the handshake then fails.
            drop(socket);
            let _ = connecting.await.unwrap();
            let request = String::from_utf8(request).unwrap().to_lowercase();
            assert!(request.contains("x-probe: sent"), "{options:?}: {request}");
            assert!(!request.contains("$type"), "{options:?}: {request}");
        }
    }

    #[test]
    fn options_that_do_not_fit_are_refused() {
        let id = crate::val!({"$type": "::hot::uuid/Uuid", "$val": "x"});
        for options in [id, Val::from("x"), crate::val!({"headers": "x"})] {
            let result = connect(&[Val::from("ws://127.0.0.1:1/"), options.clone()]);
            let HotResult::Err(error) = result else {
                panic!("{options:?} was accepted")
            };
            assert!(error.to_string().contains("must be a map"), "{error:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn receive_reads_its_timeout_from_plain_and_typed_options() {
        let port = start_echo_server().await;
        tokio::task::spawn_blocking(move || {
            let HotResult::Ok(conn) = connect(&[Val::from(format!("ws://127.0.0.1:{port}/"))])
            else {
                panic!("connect failed")
            };
            let typed =
                |fields: Val| crate::val!({"$type": "::app/ReceiveOptions", "$val": fields});
            for timeout in [Val::Int(50), Val::Int(0), Val::from(10.5)] {
                let fields = crate::val!({"timeout": timeout});
                for options in [fields.clone(), typed(fields)] {
                    let received = receive(&[conn.clone(), options]);
                    assert!(matches!(received, HotResult::Ok(Val::Null)), "{received:?}");
                }
            }
            for fields in [crate::val!({"timeout": -1}), crate::val!({"timeout": "1s"})] {
                for options in [fields.clone(), typed(fields)] {
                    assert!(matches!(
                        receive(&[conn.clone(), options]),
                        HotResult::Err(_)
                    ));
                }
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn user_code_reaches_only_destinations_its_policy_allows() {
        let port = start_echo_server().await;
        tokio::task::spawn_blocking(move || {
            let local = format!("ws://127.0.0.1:{port}/");
            // Trusted callers connect anywhere.
            let conn = match connect(&[Val::from(local.clone())]) {
                HotResult::Ok(conn) => conn,
                HotResult::Err(e) => panic!("connect failed: {e:?}"),
            };
            assert!(matches!(
                send(&[conn.clone(), Val::from("hi")]),
                HotResult::Ok(_)
            ));
            match receive(std::slice::from_ref(&conn)) {
                HotResult::Ok(msg) => assert_eq!(msg, Val::from("hi")),
                HotResult::Err(e) => panic!("receive failed: {e:?}"),
            }
            let _ = close(&[conn]);

            for url in [
                local,
                format!("ws://[::1]:{port}/"),
                "ws://169.254.169.254/computeMetadata/v1/".to_string(),
                "wss://[::ffff:10.0.0.1]/".to_string(),
            ] {
                match connect_with_policy(&[Val::from(url.clone())], DestinationPolicy::PublicOnly)
                {
                    HotResult::Err(e) => {
                        assert!(format!("{e:?}").contains("is blocked"), "{url}: {e:?}")
                    }
                    HotResult::Ok(_) => panic!("{url} must stay blocked"),
                }
            }

            let rules = crate::outbound::OutboundRules::from_conf(
                &crate::val!({"network": {"egress-proxy": "http://proxy.internal:3128"}}),
            )
            .unwrap()
            .unwrap();
            let proxied = DestinationPolicy::Restricted(Arc::new(rules));
            match connect_with_policy(&[Val::from("wss://example.com/")], proxied) {
                HotResult::Err(e) => assert!(format!("{e:?}").contains("egress proxy"), "{e:?}"),
                HotResult::Ok(_) => panic!("WebSocket connections must not bypass the proxy"),
            }
        })
        .await
        .unwrap();
    }
}
