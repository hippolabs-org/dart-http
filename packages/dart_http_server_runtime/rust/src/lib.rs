// Exported C ABI functions validate pointer inputs at the boundary while
// remaining safe to call from generated Dart FFI bindings.
#![allow(clippy::not_unsafe_ptr_arg_deref)]
// Session handlers intentionally keep their protocol state explicit.
#![allow(clippy::too_many_arguments)]
// Axum responses are returned directly to keep the request path allocation-free.
#![allow(clippy::result_large_err)]

mod native_values;
mod query_schema;
mod unread_body;

use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString, c_char};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code};
use axum::extract::{FromRequestParts, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Response, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::IntoResponse;
use axum::routing::any;
use futures_util::{SinkExt, StreamExt};
use native_exchange_rust::abi::{
    NEX_ABI_VERSION, NEX_CAPABILITY_CONCURRENT_CANCEL, NEX_CAPABILITY_THREAD_SAFE,
    NEX_STREAM_READ_CHUNK, NEX_STREAM_READ_DONE, NEX_STREAM_READ_ERROR, NexBuffer, NexByteStream,
    NexUtf8View,
};
use native_exchange_rust::{AdoptedByteStream, ProducedBuffer, StreamCancelHandle, StreamRead};
use native_values::{
    NativeBytes, NativePair, OwnedBytes, OwnedPair, boxed_pairs_ptr, native_pairs_from_owned,
    owned_pairs_from_map, read_native_bytes, read_pairs_vec,
};
use once_cell::sync::Lazy;
use query_schema::QuerySchema;
use serde::Deserialize;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::{Notify, Semaphore, mpsc, watch};
use tower_http::cors::{Any, CorsLayer};
use unread_body::DrainUnreadBody;
use wtransport::{
    Connection as WebTransportConnection, Endpoint as WebTransportEndpoint, Identity,
    ServerConfig as WebTransportServerConfig, VarInt,
};

const DART_HTTP_SERVER_RUNTIME_NATIVE_ABI_VERSION: i32 = 27;
const MAX_BINARY_STREAM_CHUNK_BYTES: usize = 256 * 1024;
const RESERVED_BLOCKING_WORKERS: usize = 16;
const SCHEMA_REGISTRY_URI: &str = "urn:dart-http:schema-registry";
const DEFAULT_REALTIME_MAX_PENDING_MESSAGES: usize = 256;
const DEFAULT_REALTIME_MAX_PENDING_BYTES: usize = 8 * 1024 * 1024;
const REALTIME_OVERLOAD_CODE: u32 = 0x100;

static NEXT_REQUEST_ID: AtomicI64 = AtomicI64::new(1);
static NEXT_BINARY_CHUNK_ID: AtomicI64 = AtomicI64::new(1);
static NEXT_SERVER_ID: AtomicI64 = AtomicI64::new(1);
static NEXT_WEB_SOCKET_SESSION_ID: AtomicI64 = AtomicI64::new(1);
static NEXT_WEB_TRANSPORT_SESSION_ID: AtomicI64 = AtomicI64::new(1);
static NEXT_WEB_TRANSPORT_STREAM_HANDLE_ID: AtomicI64 = AtomicI64::new(1);
static NEXT_WEB_TRANSPORT_OPERATION_ID: AtomicI64 = AtomicI64::new(1);
static LAST_ERROR: Lazy<Mutex<Option<String>>> = Lazy::new(|| Mutex::new(None));
static PENDING_REQUESTS: Lazy<PendingRequests> = Lazy::new(PendingRequests::new);
static WEB_SOCKET_SESSIONS: Lazy<Mutex<HashMap<i64, WebSocketSessionState>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));
static WEB_TRANSPORT_SESSIONS: Lazy<Mutex<HashMap<i64, WebTransportSessionState>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));
static WEB_TRANSPORT_STREAMS: Lazy<Mutex<HashMap<i64, WebTransportStreamState>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));
static WEB_TRANSPORT_OPENED_STREAMS: Lazy<Mutex<HashMap<i64, WebTransportStreamInfo>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));
static WEB_TRANSPORT_OPERATIONS: Lazy<Mutex<HashMap<i64, WebTransportOperationResult>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));
/// How long a stopped server waits for in-flight connections to finish.
const SERVER_SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

static SERVER_STATES: Lazy<Mutex<HashMap<i64, ServerState>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// Number of independently locked partitions of the pending-request table.
/// Request ids are sequential, so consecutive requests land on different
/// shards and concurrent workers rarely contend.
const PENDING_REQUEST_SHARDS: usize = 64;

/// Requests waiting for (or streaming) a Dart response, partitioned by id so
/// the per-request hot path never serializes on one global lock.
struct PendingRequests {
    shards: [Mutex<HashMap<i64, PendingRequest>>; PENDING_REQUEST_SHARDS],
}

impl PendingRequests {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| Mutex::new(HashMap::new())),
        }
    }

    fn shard(&self, request_id: i64) -> std::sync::MutexGuard<'_, HashMap<i64, PendingRequest>> {
        let index = (request_id as u64 % PENDING_REQUEST_SHARDS as u64) as usize;
        self.shards[index]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn insert(&self, request_id: i64, request: PendingRequest) {
        self.shard(request_id).insert(request_id, request);
    }

    fn remove(&self, request_id: i64) -> Option<PendingRequest> {
        self.shard(request_id).remove(&request_id)
    }

    /// Runs `update` on one pending request while only its shard is locked.
    fn with<R>(&self, request_id: i64, update: impl FnOnce(&mut PendingRequest) -> R) -> Option<R> {
        self.shard(request_id).get_mut(&request_id).map(update)
    }

    /// Removes every pending request that belongs to `server_id`.
    fn drain_server(&self, server_id: i64) -> Vec<PendingRequest> {
        let mut drained = Vec::new();
        for shard in &self.shards {
            let mut shard = shard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let request_ids = shard
                .iter()
                .filter_map(|(request_id, request)| {
                    (request.server_id == server_id).then_some(*request_id)
                })
                .collect::<Vec<_>>();
            drained.extend(request_ids.into_iter().filter_map(|id| shard.remove(&id)));
        }
        drained
    }
}

/// Where one server posts transport events for its Dart isolate.
///
/// Events go to a Dart native port with `Dart_PostInteger`, which is safe to
/// call concurrently and after the port closed, so posting needs no lock:
/// the hot path reads two immutable fields and one atomic flag.
struct ServerEvents {
    port: i64,
    stopped: AtomicBool,
}

impl ServerEvents {
    fn new(port: i64) -> Self {
        Self {
            port,
            stopped: AtomicBool::new(false),
        }
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }

    fn post(&self, event_kind: TransportEventKind, event_id: i64) -> bool {
        if self.stopped.load(Ordering::Acquire) {
            return false;
        }
        post_dart_integer(self.port, encode_transport_event(event_kind, event_id))
    }
}

/// Packs an event into one Dart integer: the id (which may be negative) in
/// the high bits and the kind in the low five bits. Dart decodes it with an
/// arithmetic shift and a mask.
const fn encode_transport_event(event_kind: TransportEventKind, event_id: i64) -> i64 {
    (event_id << TRANSPORT_EVENT_KIND_BITS) | event_kind as i64
}

const TRANSPORT_EVENT_KIND_BITS: u32 = 5;

struct PendingRequest {
    server_id: i64,
    request: Option<TransportRequest>,
    response_tx: mpsc::UnboundedSender<PendingResponseMessage>,
    runtime_state: ServerRuntimeState,
}

struct ServerState {
    shutdown_tx: Option<watch::Sender<bool>>,
    join_handle: Option<thread::JoinHandle<()>>,
    events: Arc<ServerEvents>,
}

#[derive(Clone)]
struct ServerRuntimeState {
    server_id: i64,
    routes: Arc<Vec<CompiledRoute>>,
    schemas: Arc<HashMap<String, jsonschema::Validator>>,
    events: Arc<ServerEvents>,
    native_stream_slots: Arc<Semaphore>,
    stream_stall_timeout: Duration,
    body_limit: usize,
    web_socket_max_pending_messages: usize,
    web_socket_max_pending_bytes: usize,
    web_socket_write_stall_timeout: Duration,
}

#[repr(C)]
pub struct NativeTransportRequest {
    route_id: NativeBytes,
    path_param_count: isize,
    path_params: *const NativePair,
    query_count: isize,
    query: *const NativePair,
    header_count: isize,
    headers: *const NativePair,
    body: NativeBytes,
    request_kind: u8,
    body_kind: u8,
}

#[repr(C)]
pub struct NativeMultipartField {
    name: NativeBytes,
    value: NativeBytes,
}

#[repr(C)]
pub struct NativeMultipartFile {
    field_name: NativeBytes,
    filename: NativeBytes,
    content_type: NativeBytes,
    body: NativeBytes,
}

#[repr(C)]
pub struct NativeMultipartForm {
    field_count: isize,
    fields: *const NativeMultipartField,
    file_count: isize,
    files: *const NativeMultipartFile,
}

#[repr(C)]
pub struct NativeWebSocketConnection {
    session_id: i64,
    request_id: i64,
    route_id: NativeBytes,
    path_param_count: isize,
    path_params: *const NativePair,
    query_count: isize,
    query: *const NativePair,
    header_count: isize,
    headers: *const NativePair,
}

#[repr(C)]
pub struct NativeWebSocketMessage {
    session_id: i64,
    kind: u8,
    body: NativeBytes,
}

#[repr(C)]
pub struct NativeWebTransportConnection {
    session_id: i64,
    request_id: i64,
    route_id: NativeBytes,
    path_param_count: isize,
    path_params: *const NativePair,
    query_count: isize,
    query: *const NativePair,
    header_count: isize,
    headers: *const NativePair,
}

#[repr(C)]
pub struct NativeWebTransportDatagram {
    session_id: i64,
    body: NativeBytes,
}

#[repr(C)]
pub struct NativeWebTransportStream {
    session_id: i64,
    body: NativeBytes,
}

#[repr(C)]
pub struct NativeWebTransportStreamInfo {
    session_id: i64,
    stream_id: i64,
    protocol_id: i64,
    kind: u8,
}

#[repr(C)]
pub struct NativeWebTransportStreamChunk {
    stream_id: i64,
    body: NativeBytes,
}

#[repr(C)]
pub struct NativeWebTransportStreamTerminal {
    stream_id: i64,
    error_code: i64,
    error: NativeBytes,
}

#[repr(C)]
pub struct NativeWebTransportOperation {
    operation_id: i64,
    session_id: i64,
    stream_id: i64,
    protocol_id: i64,
    kind: u8,
    succeeded: bool,
    error: NativeBytes,
}

#[repr(C)]
struct NativeTransportRequestHandle {
    request: NativeTransportRequest,
    route_id: OwnedBytes,
    path_params: Vec<OwnedPair>,
    path_param_pairs: Box<[NativePair]>,
    query: Vec<OwnedPair>,
    query_pairs: Box<[NativePair]>,
    headers: Vec<OwnedPair>,
    header_pairs: Box<[NativePair]>,
    body: Option<OwnedBytes>,
    body_stream: Option<ProducedIncomingBodyStream>,
}

#[repr(C)]
struct NativeMultipartFormHandle {
    form: NativeMultipartForm,
    fields: Vec<OwnedMultipartField>,
    field_storage: Box<[NativeMultipartField]>,
    files: Vec<OwnedMultipartFile>,
    file_storage: Box<[NativeMultipartFile]>,
}

#[repr(C)]
struct NativeWebSocketConnectionHandle {
    connection: NativeWebSocketConnection,
    route_id: OwnedBytes,
    path_params: Vec<OwnedPair>,
    path_param_pairs: Box<[NativePair]>,
    query: Vec<OwnedPair>,
    query_pairs: Box<[NativePair]>,
    headers: Vec<OwnedPair>,
    header_pairs: Box<[NativePair]>,
}

#[repr(C)]
struct NativeWebSocketMessageHandle {
    message: NativeWebSocketMessage,
    body: OwnedBytes,
    _permit: Option<IngressPermit>,
}

#[repr(C)]
struct NativeWebTransportConnectionHandle {
    connection: NativeWebTransportConnection,
    route_id: OwnedBytes,
    path_params: Vec<OwnedPair>,
    path_param_pairs: Box<[NativePair]>,
    query: Vec<OwnedPair>,
    query_pairs: Box<[NativePair]>,
    headers: Vec<OwnedPair>,
    header_pairs: Box<[NativePair]>,
}

#[repr(C)]
struct NativeWebTransportDatagramHandle {
    datagram: NativeWebTransportDatagram,
    body: OwnedBytes,
    _permit: Option<IngressPermit>,
}

#[repr(C)]
struct NativeWebTransportStreamHandle {
    stream: NativeWebTransportStream,
    body: OwnedBytes,
    _permit: Option<IngressPermit>,
}

#[repr(C)]
struct NativeWebTransportStreamChunkHandle {
    chunk: NativeWebTransportStreamChunk,
    body: OwnedBytes,
    _permit: Option<IngressPermit>,
}

#[repr(C)]
struct NativeWebTransportStreamTerminalHandle {
    terminal: NativeWebTransportStreamTerminal,
    error: OwnedBytes,
}

#[repr(C)]
struct NativeWebTransportOperationHandle {
    operation: NativeWebTransportOperation,
    error: OwnedBytes,
}

#[repr(u8)]
#[derive(Clone, Copy)]
enum NativeBodyKind {
    None = 0,
    Text = 1,
    Json = 2,
    Multipart = 3,
    Binary = 4,
}

#[repr(u8)]
#[derive(Clone, Copy)]
enum NativeRequestKind {
    Http = 0,
    WebSocket = 1,
    WebTransport = 2,
}

/// Query parameters in request order. Repeated keys keep every value.
type QueryPairs = Vec<(String, String)>;

struct TransportRequest {
    route_id: String,
    path_params: HashMap<String, String>,
    query: QueryPairs,
    headers: HashMap<String, String>,
    body: Option<Vec<u8>>,
    body_stream: Option<ProducedIncomingBodyStream>,
    request_kind: NativeRequestKind,
    body_kind: NativeBodyKind,
}

struct TransportResponse {
    status: u16,
    content_type: String,
    body: Bytes,
    headers: Vec<(String, String)>,
}

enum PendingResponseMessage {
    Http(TransportResponse),
    SseStart {
        status: u16,
        headers: Vec<(String, String)>,
        window: Arc<DartStreamWindow>,
    },
    BinaryStart {
        status: u16,
        content_type: String,
        content_length: Option<u64>,
        headers: Vec<(String, String)>,
        window: Arc<DartStreamWindow>,
    },
    BinaryChunk(Bytes),
    NativeBinaryStart {
        status: u16,
        content_type: String,
        content_length: Option<u64>,
        headers: Vec<(String, String)>,
        stream: AdoptedByteStream,
    },
    WebSocketAccept {
        headers: Vec<(String, String)>,
    },
    Close,
}

/// Credit-based flow control for one response body produced chunk by chunk
/// in Dart (binary streams and SSE).
///
/// Dart writes without waiting while fewer than `max_chunks` chunks and
/// `max_bytes` bytes are queued and not yet pulled by the HTTP body. When a
/// write fills the window, Dart waits for one `BinaryStreamCredit` event,
/// which the body sends once the queue drained to half the window: one wake
/// per half window instead of one acknowledgement per chunk.
struct DartStreamWindow {
    request_id: i64,
    response_tx: mpsc::UnboundedSender<PendingResponseMessage>,
    events: Arc<ServerEvents>,
    max_chunks: usize,
    max_bytes: usize,
    queued_chunks: AtomicUsize,
    queued_bytes: AtomicUsize,
    /// Dart got `WINDOW_FULL` and waits for a credit event.
    writer_waiting: AtomicBool,
    /// Writes are rejected (finished, aborted, or the client went away).
    closed: AtomicBool,
    /// Queued chunks must not be sent any more.
    aborted: AtomicBool,
}

/// `dart_http_server_runtime_dart_stream_write` results.
const DART_STREAM_WRITE_REJECTED: i32 = 0;
const DART_STREAM_WRITE_ACCEPTED: i32 = 1;
const DART_STREAM_WRITE_WINDOW_FULL: i32 = 2;

impl DartStreamWindow {
    fn new(
        request_id: i64,
        response_tx: mpsc::UnboundedSender<PendingResponseMessage>,
        events: Arc<ServerEvents>,
        max_chunks: i64,
        max_bytes: i64,
    ) -> Self {
        Self {
            request_id,
            response_tx,
            events,
            max_chunks: usize::try_from(max_chunks).unwrap_or(1).max(1),
            max_bytes: usize::try_from(max_bytes).unwrap_or(1).max(1),
            queued_chunks: AtomicUsize::new(0),
            queued_bytes: AtomicUsize::new(0),
            writer_waiting: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            aborted: AtomicBool::new(false),
        }
    }

    fn drained_to_low_watermark(&self) -> bool {
        self.queued_chunks.load(Ordering::SeqCst) * 2 <= self.max_chunks
            && self.queued_bytes.load(Ordering::SeqCst) * 2 <= self.max_bytes
    }

    /// Queues one chunk. Never blocks and never calls into Dart.
    fn write(&self, bytes: Bytes) -> i32 {
        if self.closed.load(Ordering::Acquire) {
            return DART_STREAM_WRITE_REJECTED;
        }
        let length = bytes.len();
        if length == 0 {
            return DART_STREAM_WRITE_ACCEPTED;
        }
        let chunks = self.queued_chunks.fetch_add(1, Ordering::SeqCst) + 1;
        let queued = self.queued_bytes.fetch_add(length, Ordering::SeqCst) + length;
        if self
            .response_tx
            .send(PendingResponseMessage::BinaryChunk(bytes))
            .is_err()
        {
            self.closed.store(true, Ordering::Release);
            return DART_STREAM_WRITE_REJECTED;
        }
        if chunks < self.max_chunks && queued < self.max_bytes {
            return DART_STREAM_WRITE_ACCEPTED;
        }
        self.writer_waiting.store(true, Ordering::SeqCst);
        // The body may have drained before it could see the flag; whoever
        // clears the flag owns the wake-up.
        if self.drained_to_low_watermark() && self.writer_waiting.swap(false, Ordering::SeqCst) {
            return DART_STREAM_WRITE_ACCEPTED;
        }
        DART_STREAM_WRITE_WINDOW_FULL
    }

    /// Records that the HTTP body pulled one chunk and grants credit to a
    /// waiting writer once half the window is free.
    fn consumed(&self, length: usize) {
        self.queued_chunks.fetch_sub(1, Ordering::SeqCst);
        self.queued_bytes.fetch_sub(length, Ordering::SeqCst);
        if self.drained_to_low_watermark() && self.writer_waiting.swap(false, Ordering::SeqCst) {
            self.events
                .post(TransportEventKind::BinaryStreamCredit, self.request_id);
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    fn abort(&self) {
        self.aborted.store(true, Ordering::Release);
        self.close();
    }
}

struct BinaryResponseLifetime {
    request_id: i64,
    runtime_state: ServerRuntimeState,
    window: Arc<DartStreamWindow>,
}

impl Drop for BinaryResponseLifetime {
    fn drop(&mut self) {
        self.window.close();
        if let Some(request) = PENDING_REQUESTS.remove(self.request_id) {
            let _ = request.response_tx.send(PendingResponseMessage::Close);
        }
        notify_transport_event(
            &self.runtime_state,
            TransportEventKind::BinaryStreamClosed,
            self.request_id,
        );
    }
}

/// Streams the chunks Dart writes through `window` until Dart finishes or
/// aborts, the client disconnects, or the server stops.
fn dart_stream_body(
    mut response_rx: mpsc::UnboundedReceiver<PendingResponseMessage>,
    lifetime: BinaryResponseLifetime,
) -> Body {
    let window = Arc::clone(&lifetime.window);
    Body::from_stream(async_stream::stream! {
        let _lifetime = lifetime;
        while let Some(message) = response_rx.recv().await {
            match message {
                PendingResponseMessage::BinaryChunk(bytes) => {
                    if window.aborted.load(Ordering::Acquire) {
                        break;
                    }
                    window.consumed(bytes.len());
                    yield Ok::<Bytes, std::convert::Infallible>(bytes);
                }
                PendingResponseMessage::Close
                | PendingResponseMessage::Http(_)
                | PendingResponseMessage::SseStart { .. }
                | PendingResponseMessage::BinaryStart { .. }
                | PendingResponseMessage::NativeBinaryStart { .. }
                | PendingResponseMessage::WebSocketAccept { .. } => break,
            }
        }
    })
}

/// Reports a WebSocket or WebTransport handshake that never opens a session.
///
/// Dart keeps the request context of an accepted handshake until the session
/// opens. Every other outcome, including a rejected upgrade, a failed accept,
/// or a client gone before the upgrade completes, drops this guard and tells
/// Dart to release that context.
struct HandshakeAbandonGuard {
    request_id: i64,
    runtime_state: Option<ServerRuntimeState>,
}

impl HandshakeAbandonGuard {
    fn new(request_id: i64, runtime_state: &ServerRuntimeState) -> Self {
        Self {
            request_id,
            runtime_state: Some(runtime_state.clone()),
        }
    }

    /// Marks the handshake as opened; the session events take over.
    fn disarm(mut self) {
        self.runtime_state = None;
    }
}

impl Drop for HandshakeAbandonGuard {
    fn drop(&mut self) {
        if let Some(runtime_state) = self.runtime_state.take() {
            notify_transport_event(
                &runtime_state,
                TransportEventKind::HandshakeAbandoned,
                self.request_id,
            );
        }
    }
}

struct CancelNativeResponseOnDrop {
    cancel: StreamCancelHandle,
    stopped: watch::Sender<bool>,
}

impl Drop for CancelNativeResponseOnDrop {
    fn drop(&mut self) {
        self.stopped.send_replace(true);
        self.cancel.cancel();
    }
}

fn run_native_response_worker(
    stream: AdoptedByteStream,
    sender: mpsc::Sender<Result<Bytes, std::io::Error>>,
    content_length: Option<u64>,
    mut stopped: watch::Receiver<bool>,
    progress: watch::Sender<tokio::time::Instant>,
    runtime: tokio::runtime::Handle,
) {
    let send = |result, stopped: &mut watch::Receiver<bool>| {
        runtime.block_on(async {
            tokio::select! {
                biased;
                _ = stopped.wait_for(|stopped| *stopped) => false,
                sent = sender.send(result) => sent.is_ok(),
            }
        })
    };
    let reader = stream.reader();
    let mut remaining = content_length;
    loop {
        if *stopped.borrow() {
            return;
        }
        match reader.read_next() {
            Ok(StreamRead::Chunk(buffer)) => {
                let bytes = buffer.into_bytes();
                if let Some(bytes_remaining) = remaining.as_mut() {
                    let chunk_length = bytes.len() as u64;
                    if chunk_length > *bytes_remaining {
                        let _ = send(
                            Err(std::io::Error::other(format!(
                                "Native response exceeded its declared content length by {} bytes.",
                                chunk_length - *bytes_remaining
                            ))),
                            &mut stopped,
                        );
                        return;
                    }
                    *bytes_remaining -= chunk_length;
                }
                if !bytes.is_empty() {
                    if !send(Ok(bytes), &mut stopped) {
                        return;
                    }
                    progress.send_replace(tokio::time::Instant::now());
                }
                if remaining == Some(0) {
                    stream.mark_complete();
                    return;
                }
            }
            Ok(StreamRead::Done) => {
                if let Some(bytes_remaining) = remaining
                    && bytes_remaining != 0
                {
                    let _ = send(
                        Err(std::io::Error::other(format!(
                            "Native response ended with {bytes_remaining} declared bytes remaining."
                        ))),
                        &mut stopped,
                    );
                }
                return;
            }
            Ok(StreamRead::Canceled) => return,
            Err(error) => {
                let _ = send(Err(std::io::Error::other(error)), &mut stopped);
                return;
            }
        }
    }
}

fn release_rejected_native_stream(stream: NexByteStream) {
    if let Some(cancel) = stream.cancel {
        unsafe { cancel(stream.context) };
    }
    if let Some(release) = stream.release {
        unsafe { release(stream.context) };
    }
}

enum IncomingBodyMessage {
    Chunk(Bytes),
    Done,
    Error(Vec<u8>),
}

struct IncomingBodyStreamContext {
    receiver: Mutex<mpsc::Receiver<IncomingBodyMessage>>,
    cancel_tx: watch::Sender<bool>,
    last_error: Mutex<Vec<u8>>,
}

struct IncomingBodyBuffer {
    bytes: Bytes,
}

struct ProducedIncomingBodyStream {
    descriptor: Option<NexByteStream>,
}

// The descriptor advertises thread-safe callbacks, and every mutable field in
// its context is synchronized. Ownership may therefore cross the request map.
unsafe impl Send for ProducedIncomingBodyStream {}
unsafe impl Sync for ProducedIncomingBodyStream {}

impl ProducedIncomingBodyStream {
    fn from_body(body: Body, limit_exceeded: watch::Sender<bool>) -> Self {
        let (sender, receiver) = mpsc::channel(1);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        tokio::spawn(async move {
            let mut stream = body.into_data_stream();
            loop {
                tokio::select! {
                    changed = cancel_rx.changed() => {
                        if changed.is_err() || *cancel_rx.borrow() {
                            return;
                        }
                    }
                    next = stream.next() => {
                        let message = match next {
                            Some(Ok(bytes)) => IncomingBodyMessage::Chunk(bytes),
                            Some(Err(error)) => {
                                if is_body_limit_error(&error) { let _ = limit_exceeded.send(true); }
                                IncomingBodyMessage::Error(error.to_string().into_bytes())
                            },
                            None => IncomingBodyMessage::Done,
                        };
                        let terminal = matches!(message, IncomingBodyMessage::Done | IncomingBodyMessage::Error(_));
                        if sender.send(message).await.is_err() || terminal {
                            return;
                        }
                    }
                }
            }
        });

        let context = Box::new(IncomingBodyStreamContext {
            receiver: Mutex::new(receiver),
            cancel_tx,
            last_error: Mutex::new(Vec::new()),
        });
        Self {
            descriptor: Some(NexByteStream {
                abi_version: NEX_ABI_VERSION,
                struct_size: std::mem::size_of::<NexByteStream>(),
                capabilities: NEX_CAPABILITY_THREAD_SAFE | NEX_CAPABILITY_CONCURRENT_CANCEL,
                context: Box::into_raw(context).cast(),
                next: Some(incoming_body_stream_next),
                cancel: Some(incoming_body_stream_cancel),
                release: Some(incoming_body_stream_release),
            }),
        }
    }

    fn into_descriptor(mut self) -> NexByteStream {
        self.descriptor
            .take()
            .expect("incoming body stream has already been transferred")
    }
}

impl Drop for ProducedIncomingBodyStream {
    fn drop(&mut self) {
        if let Some(descriptor) = self.descriptor.take() {
            release_rejected_native_stream(descriptor);
        }
    }
}

unsafe extern "C" fn incoming_body_stream_next(
    context: *mut std::ffi::c_void,
    out_buffer: *mut NexBuffer,
    out_error: *mut NexUtf8View,
) -> i32 {
    if context.is_null() || out_buffer.is_null() || out_error.is_null() {
        return NEX_STREAM_READ_ERROR;
    }
    let context = unsafe { &*context.cast::<IncomingBodyStreamContext>() };
    let message = context
        .receiver
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .blocking_recv();
    match message {
        Some(IncomingBodyMessage::Chunk(bytes)) => {
            let buffer = Box::new(IncomingBodyBuffer { bytes });
            let ptr = if buffer.bytes.is_empty() {
                std::ptr::null()
            } else {
                buffer.bytes.as_ptr()
            };
            let len = buffer.bytes.len();
            unsafe {
                out_buffer.write(NexBuffer {
                    abi_version: NEX_ABI_VERSION,
                    struct_size: std::mem::size_of::<NexBuffer>(),
                    capabilities: NEX_CAPABILITY_THREAD_SAFE,
                    ptr,
                    len,
                    context: Box::into_raw(buffer).cast(),
                    release: Some(incoming_body_buffer_release),
                });
            }
            NEX_STREAM_READ_CHUNK
        }
        Some(IncomingBodyMessage::Done) | None => NEX_STREAM_READ_DONE,
        Some(IncomingBodyMessage::Error(message)) => {
            let mut error = context
                .last_error
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *error = message;
            unsafe {
                out_error.write(NexUtf8View {
                    ptr: error.as_ptr(),
                    len: error.len(),
                });
            }
            NEX_STREAM_READ_ERROR
        }
    }
}

unsafe extern "C" fn incoming_body_stream_cancel(context: *mut std::ffi::c_void) {
    if context.is_null() {
        return;
    }
    let context = unsafe { &*context.cast::<IncomingBodyStreamContext>() };
    let _ = context.cancel_tx.send(true);
}

unsafe extern "C" fn incoming_body_stream_release(context: *mut std::ffi::c_void) {
    if !context.is_null() {
        unsafe { drop(Box::from_raw(context.cast::<IncomingBodyStreamContext>())) };
    }
}

unsafe extern "C" fn incoming_body_buffer_release(context: *mut std::ffi::c_void) {
    if !context.is_null() {
        unsafe { drop(Box::from_raw(context.cast::<IncomingBodyBuffer>())) };
    }
}

// One reservation follows a payload through the native queue and Dart lease.
// Releasing queue entries alone must not release application-buffer capacity.
struct IngressBudget {
    usage: Mutex<(usize, usize, bool)>,
    max_messages: usize,
    max_bytes: usize,
    space: Notify,
    _parent: Option<IngressPermit>,
    aggregate: Option<Arc<IngressBudget>>,
}

impl IngressBudget {
    fn new(max_messages: usize, max_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            usage: Mutex::new((0, 0, false)),
            max_messages,
            max_bytes,
            space: Notify::new(),
            _parent: None,
            aggregate: None,
        })
    }

    fn with_parent(
        max_messages: usize,
        max_bytes: usize,
        parent: IngressPermit,
        aggregate: Option<Arc<IngressBudget>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            usage: Mutex::new((0, 0, false)),
            max_messages,
            max_bytes,
            space: Notify::new(),
            _parent: Some(parent),
            aggregate,
        })
    }

    fn try_reserve(self: &Arc<Self>, bytes: usize) -> Option<IngressPermit> {
        let mut usage = self.usage.lock().unwrap();
        if usage.2 || usage.0 >= self.max_messages || bytes > self.max_bytes.saturating_sub(usage.1)
        {
            return None;
        }
        let aggregate = match &self.aggregate {
            Some(aggregate) => Some(Box::new(aggregate.try_reserve(bytes)?)),
            None => None,
        };
        usage.0 += 1;
        usage.1 += bytes;
        Some(IngressPermit {
            budget: Arc::clone(self),
            bytes,
            _aggregate: aggregate,
        })
    }

    async fn reserve(self: &Arc<Self>, bytes: usize) -> Option<IngressPermit> {
        if bytes > self.max_bytes {
            return None;
        }
        loop {
            let ready = self.space.notified();
            // Subscribe before trying either budget, avoiding lost wakeups.
            let aggregate_notification = self.aggregate.as_ref().map(|b| b.space.notified());
            tokio::pin!(ready);
            tokio::pin!(aggregate_notification);
            ready.as_mut().enable();
            if let Some(notification) = aggregate_notification.as_mut().as_pin_mut() {
                notification.enable();
            }
            if let Some(permit) = self.try_reserve(bytes) {
                return Some(permit);
            }
            if self.usage.lock().unwrap().2 {
                return None;
            }
            if self
                .aggregate
                .as_ref()
                .is_some_and(|b| b.usage.lock().unwrap().2)
            {
                return None;
            }
            tokio::select! {
                _ = ready => {},
                _ = async { if let Some(notification) = aggregate_notification.as_mut().as_pin_mut() { notification.await; } else { std::future::pending::<()>().await; } } => {},
            }
        }
    }

    fn close(&self) {
        self.usage.lock().unwrap().2 = true;
        self.space.notify_waiters();
    }
}

struct IngressPermit {
    budget: Arc<IngressBudget>,
    bytes: usize,
    _aggregate: Option<Box<IngressPermit>>,
}
impl IngressPermit {
    fn grow(&mut self, bytes: usize) -> bool {
        let mut usage = self.budget.usage.lock().unwrap();
        if usage.2 || bytes > self.budget.max_bytes.saturating_sub(usage.1) {
            return false;
        }
        if let Some(aggregate) = self._aggregate.as_mut()
            && !aggregate.grow(bytes)
        {
            return false;
        }
        usage.1 += bytes;
        self.bytes += bytes;
        true
    }
}
impl Drop for IngressPermit {
    fn drop(&mut self) {
        let mut usage = self.budget.usage.lock().unwrap();
        usage.0 -= 1;
        usage.1 -= self.bytes;
        drop(usage);
        self.budget.space.notify_waiters();
    }
}

struct IncomingChunk {
    body: Vec<u8>,
    permit: IngressPermit,
}

struct WebSocketSessionState {
    server_id: i64,
    connection: Option<WebSocketConnection>,
    messages: VecDeque<WebSocketIncomingMessage>,
    budget: Arc<IngressBudget>,
    command_tx: mpsc::UnboundedSender<WebSocketWrite>,
    close_tx: watch::Sender<Option<WebSocketClose>>,
    outgoing_budget: Arc<IngressBudget>,
    runtime_state: ServerRuntimeState,
    peer_closed: bool,
    accepting_messages: bool,
}

struct WebSocketConnection {
    session_id: i64,
    request_id: i64,
    route_id: String,
    path_params: HashMap<String, String>,
    query: QueryPairs,
    headers: HashMap<String, String>,
}

struct WebSocketIncomingMessage {
    session_id: i64,
    kind: WebSocketMessageKind,
    body: Vec<u8>,
    permit: Option<IngressPermit>,
}

struct WebTransportSessionState {
    server_id: i64,
    connection: Option<WebTransportConnectionInfo>,
    datagrams: VecDeque<WebTransportIncomingDatagram>,
    streams: VecDeque<WebTransportIncomingStream>,
    budget: Arc<IngressBudget>,
    outgoing_budget: Arc<IngressBudget>,
    stream_slots: Arc<IngressBudget>,
    max_pending_messages: usize,
    max_pending_bytes: usize,
    command_tx: mpsc::UnboundedSender<WebTransportCommand>,
}

struct WebTransportConnectionInfo {
    session_id: i64,
    request_id: i64,
    route_id: String,
    path_params: HashMap<String, String>,
    query: QueryPairs,
    headers: HashMap<String, String>,
}

struct WebTransportIncomingDatagram {
    session_id: i64,
    body: Vec<u8>,
    permit: Option<IngressPermit>,
}

struct WebTransportIncomingStream {
    session_id: i64,
    body: Vec<u8>,
    permit: Option<IngressPermit>,
}

#[derive(Clone, Copy)]
struct WebTransportStreamInfo {
    session_id: i64,
    stream_id: i64,
    protocol_id: i64,
    kind: WebTransportStreamKind,
}

struct WebTransportStreamState {
    info: WebTransportStreamInfo,
    runtime_state: ServerRuntimeState,
    chunks: VecDeque<IncomingChunk>,
    budget: Arc<IngressBudget>,
    receive_mode_tx: watch::Sender<u8>,
    terminal: Option<WebTransportStreamTerminal>,
    send_tx: Option<mpsc::Sender<WebTransportStreamCommand>>,
    stop_tx: Option<mpsc::UnboundedSender<u32>>,
    send_closed: bool,
    receive_closed: bool,
}

struct WebTransportStreamTerminal {
    error_code: Option<u32>,
    error: String,
}

struct WebTransportOperationResult {
    operation_id: i64,
    session_id: i64,
    stream_id: i64,
    protocol_id: i64,
    kind: WebTransportOperationKind,
    error: Option<String>,
}

#[repr(u8)]
#[derive(Clone, Copy)]
enum WebTransportStreamKind {
    IncomingUnidirectional = 1,
    IncomingBidirectional = 2,
    OutgoingUnidirectional = 3,
    OutgoingBidirectional = 4,
}

#[repr(u8)]
#[derive(Clone, Copy)]
enum WebTransportOperationKind {
    OpenUnidirectional = 1,
    OpenBidirectional = 2,
    Write = 3,
    Finish = 4,
    Reset = 5,
    Stop = 6,
}

enum WebTransportStreamCommand {
    Write { operation_id: i64, body: Vec<u8> },
    Finish { operation_id: i64 },
    Reset { operation_id: i64, error_code: u32 },
}

#[derive(Clone, Copy)]
enum WebSocketMessageKind {
    Text = 1,
    Binary = 2,
}

#[derive(Clone)]
struct WebSocketClose {
    code: Option<u16>,
    reason: Option<String>,
}

struct WebSocketWrite {
    message: Message,
    completion: WebSocketWriteCompletion,
}

struct WebSocketWriteCompletion {
    operation_id: i64,
    runtime_state: ServerRuntimeState,
    consumed: bool,
    _permit: IngressPermit,
}

impl Drop for WebSocketWriteCompletion {
    fn drop(&mut self) {
        // A write rejected synchronously was never registered by Dart (it got
        // operation id 0) and must not post from inside a leaf call.
        if self.operation_id == 0 {
            return;
        }
        notify_transport_event(
            &self.runtime_state,
            TransportEventKind::WebSocketWriteCompleted,
            if self.consumed {
                self.operation_id
            } else {
                -self.operation_id
            },
        );
    }
}

enum WebTransportCommand {
    SendDatagram {
        body: Vec<u8>,
        _permit: IngressPermit,
    },
    SendStream {
        body: Vec<u8>,
        _permit: IngressPermit,
    },
    OpenUnidirectional {
        operation_id: i64,
        _permit: IngressPermit,
    },
    OpenBidirectional {
        operation_id: i64,
        _permit: IngressPermit,
    },
    Close {
        code: Option<u32>,
        reason: Option<String>,
    },
}

#[derive(Deserialize)]
struct RouteManifest {
    routes: Vec<RouteManifestEntry>,
    #[serde(default)]
    schemas: HashMap<String, serde_json::Value>,
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum RouteTransportKind {
    #[default]
    Http,
    WebSocket,
    WebTransport,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RouteManifestEntry {
    #[serde(default)]
    kind: RouteTransportKind,
    route_id: String,
    method: RouteMethod,
    path_segments: Vec<RouteSegmentManifest>,
    params_schema_id: Option<String>,
    query_schema_id: Option<String>,
    headers_schema_id: Option<String>,
    request_body: Option<RequestBodyManifest>,
    #[serde(default = "default_realtime_max_pending_messages")]
    max_pending_messages: usize,
    #[serde(default = "default_realtime_max_pending_bytes")]
    max_pending_bytes: usize,
    #[serde(default)]
    keep_alive_interval_ms: Option<u64>,
    #[serde(default)]
    keep_alive_timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RouteSegmentManifest {
    value: String,
    is_parameter: bool,
    #[serde(default)]
    is_wildcard: bool,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestBodyManifest {
    content_type: String,
    /// Every accepted content type or media range, including [content_type].
    #[serde(default)]
    content_types: Vec<String>,
    #[serde(default)]
    binary: bool,
    schema_id: Option<String>,
    #[serde(default)]
    streaming: bool,
    /// Route-specific body limit that replaces the server-wide one.
    #[serde(default)]
    max_bytes: Option<usize>,
}

#[derive(Clone)]
struct CompiledRoute {
    kind: RouteTransportKind,
    route_id: String,
    method: RouteMethod,
    path_segments: Vec<CompiledRouteSegment>,
    params_schema_id: Option<String>,
    query_schema_id: Option<String>,
    query_schema: Option<Arc<QuerySchema>>,
    headers_schema_id: Option<String>,
    request_body: Option<RequestBodyValidation>,
    max_pending_messages: usize,
    max_pending_bytes: usize,
    keep_alive: Option<WebSocketKeepAlive>,
}

/// HTTP method of a route in the Dart route manifest.
#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
enum RouteMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Head,
    Options,
}

impl RouteMethod {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
            Self::Head => "HEAD",
            Self::Options => "OPTIONS",
        }
    }
}

#[derive(Clone)]
enum CompiledRouteSegment {
    Literal(String),
    Parameter(String),
    Wildcard(String),
}

#[derive(Clone)]
struct RequestBodyValidation {
    /// Accepted content types; entries may be `type/*` or `*/*` ranges.
    content_types: Vec<String>,
    kind: RequestBodyKind,
    schema_id: Option<String>,
    streaming: bool,
    max_bytes: Option<usize>,
}

impl RequestBodyValidation {
    fn accepts(&self, actual: Option<&str>) -> bool {
        content_type_matches(actual, &self.content_types)
    }

    fn unsupported_media_type(&self) -> Response<Body> {
        response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "text/plain; charset=utf-8",
            format!("Expected {}", self.content_types.join(", ")),
        )
    }
}

#[derive(Clone, Copy)]
enum RequestBodyKind {
    Binary,
    Json,
    Text,
    Multipart,
    Other,
}

#[derive(Clone)]
struct NativeRouteMatch {
    kind: RouteTransportKind,
    route_id: String,
    path_params: HashMap<String, String>,
    params_schema_id: Option<String>,
    query_schema_id: Option<String>,
    query_schema: Option<Arc<QuerySchema>>,
    headers_schema_id: Option<String>,
    request_body: Option<RequestBodyValidation>,
    max_pending_messages: usize,
    max_pending_bytes: usize,
    keep_alive: Option<WebSocketKeepAlive>,
}

#[derive(Clone)]
struct ValidatedRouteRequest {
    route_match: NativeRouteMatch,
    query: QueryPairs,
    headers: HashMap<String, String>,
    body: Option<ValidatedBody>,
    runtime_state: ServerRuntimeState,
}

#[derive(Clone)]
struct ValidatedBody {
    bytes: Option<Vec<u8>>,
    kind: NativeBodyKind,
    json: Option<serde_json::Value>,
}

struct ParsedMultipartForm {
    fields: Vec<ParsedMultipartField>,
    files: Vec<ParsedMultipartFile>,
}

struct ParsedMultipartField {
    name: String,
    value: String,
}

struct ParsedMultipartFile {
    field_name: String,
    filename: Option<String>,
    content_type: Option<String>,
    body_start: usize,
    body_len: usize,
}

struct ParsedContentDisposition {
    name: String,
    filename: Option<String>,
}

struct OwnedMultipartField {
    name: OwnedBytes,
    value: OwnedBytes,
}

struct OwnedMultipartFile {
    field_name: OwnedBytes,
    filename: Option<OwnedBytes>,
    content_type: Option<OwnedBytes>,
    body: NativeBytes,
}

struct CompiledManifest {
    routes: Vec<CompiledRoute>,
    schemas: HashMap<String, jsonschema::Validator>,
}

#[derive(Deserialize)]
struct MiddlewareManifest {
    #[serde(default)]
    middlewares: Vec<MiddlewareManifestEntry>,
}

#[derive(Deserialize)]
struct MiddlewareManifestEntry {
    name: String,
    #[serde(default)]
    configuration: serde_json::Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CorsMiddlewareConfiguration {
    #[serde(default)]
    allow_origins: Vec<String>,
    #[serde(default)]
    allow_headers: Vec<String>,
    #[serde(default)]
    expose_headers: Vec<String>,
}

#[repr(i32)]
#[derive(Clone, Copy)]
enum TransportEventKind {
    RequestReady = 1,
    WebSocketOpened = 2,
    WebSocketMessageReady = 3,
    WebSocketClosed = 4,
    WebSocketWriteCompleted = 15,
    WebTransportOpened = 5,
    WebTransportDatagramReady = 6,
    WebTransportClosed = 7,
    WebTransportStreamReady = 8,
    WebTransportPersistentStreamOpened = 9,
    WebTransportStreamChunkReady = 10,
    WebTransportStreamFinished = 11,
    WebTransportOperationReady = 12,
    /// Half of a Dart stream's window drained (event id: request id).
    BinaryStreamCredit = 13,
    BinaryStreamClosed = 14,
    /// A WebSocket or WebTransport handshake (event id: request id) ended
    /// without opening a session.
    HandshakeAbandoned = 16,
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_native_abi_version() -> i32 {
    DART_HTTP_SERVER_RUNTIME_NATIVE_ABI_VERSION
}

#[unsafe(no_mangle)]
/// Initializes the part of the Dart native API used to post transport events.
/// Idempotent; returns 0 on success.
///
/// # Safety
///
/// `data` must be `NativeApi.initializeApiDLData` from the running Dart VM.
pub unsafe extern "C" fn dart_http_server_runtime_initialize_api_dl(
    data: *mut std::ffi::c_void,
) -> i32 {
    match unsafe { initialize_dart_api_dl(data) } {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("dart_http_server_runtime could not initialize the Dart API: {error}");
            -1
        }
    }
}

struct DartApi {
    post_integer: unsafe extern "C" fn(i64, i64) -> bool,
}

static DART_API: std::sync::OnceLock<DartApi> = std::sync::OnceLock::new();

fn post_dart_integer(port: i64, value: i64) -> bool {
    match DART_API.get() {
        Some(api) if port != 0 => unsafe { (api.post_integer)(port, value) },
        _ => false,
    }
}

#[repr(C)]
struct DartApiEntry {
    name: *const c_char,
    function: *const std::ffi::c_void,
}

#[repr(C)]
struct DartApiTable {
    major: std::ffi::c_int,
    minor: std::ffi::c_int,
    functions: *const DartApiEntry,
}

unsafe fn initialize_dart_api_dl(data: *mut std::ffi::c_void) -> Result<(), String> {
    if DART_API.get().is_some() {
        return Ok(());
    }
    if data.is_null() {
        return Err("missing Dart API DL data".to_owned());
    }
    let api = unsafe { &*data.cast::<DartApiTable>() };
    if api.major != 2 {
        return Err(format!(
            "unsupported Dart API DL version {}.{}",
            api.major, api.minor
        ));
    }
    let mut post_integer = None;
    let mut index = 0;
    loop {
        let entry = unsafe { &*api.functions.add(index) };
        if entry.name.is_null() {
            break;
        }
        if unsafe { CStr::from_ptr(entry.name) }.to_bytes() == b"Dart_PostInteger" {
            post_integer = Some(entry.function);
            break;
        }
        index += 1;
    }
    let function = post_integer.ok_or_else(|| "Dart_PostInteger is unavailable".to_owned())?;
    let _ = DART_API.set(DartApi {
        post_integer: unsafe {
            std::mem::transmute::<*const std::ffi::c_void, unsafe extern "C" fn(i64, i64) -> bool>(
                function,
            )
        },
    });
    Ok(())
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_start_server(
    host: *const c_char,
    port: i64,
    worker_count: i64,
    native_stream_worker_count: i64,
    stream_stall_timeout_ms: i64,
    web_socket_max_pending_messages: i64,
    web_socket_max_pending_bytes: i64,
    web_socket_write_stall_timeout_ms: i64,
    routes_json: *const c_char,
    middlewares_json: *const c_char,
    event_port: i64,
) -> i64 {
    if event_port == 0 || DART_API.get().is_none() {
        eprintln!("dart_http_server_runtime needs an event port and an initialized Dart API.");
        return -1;
    }
    let Some(host) = (unsafe { read_c_string(host) }) else {
        return -1;
    };
    let Some(routes_json) = (unsafe { read_c_string(routes_json) }) else {
        return -1;
    };
    let Some(middlewares_json) = (unsafe { read_c_string(middlewares_json) }) else {
        return -1;
    };

    let body_limit = match compile_body_limit(&middlewares_json) {
        Ok(limit) => limit,
        Err(error) => {
            eprintln!("Invalid HTTP body limit: {error}");
            return -1;
        }
    };
    let compiled_manifest = match compile_manifest(&routes_json) {
        Ok(manifest) => manifest,
        Err(error) => {
            eprintln!("dart_http_server_runtime route manifest parse failed: {error}");
            return -1;
        }
    };
    let cors_layer = match compile_cors_layer(&middlewares_json) {
        Ok(layer) => layer,
        Err(error) => {
            eprintln!("dart_http_server_runtime middleware manifest parse failed: {error}");
            return -1;
        }
    };

    let server_id = NEXT_SERVER_ID.fetch_add(1, Ordering::Relaxed);
    let events = Arc::new(ServerEvents::new(event_port));
    let runtime_state = ServerRuntimeState {
        server_id,
        routes: Arc::new(compiled_manifest.routes),
        schemas: Arc::new(compiled_manifest.schemas),
        body_limit,
        web_socket_max_pending_messages: web_socket_max_pending_messages.max(1) as usize,
        web_socket_max_pending_bytes: web_socket_max_pending_bytes.max(1) as usize,
        web_socket_write_stall_timeout: Duration::from_millis(
            web_socket_write_stall_timeout_ms.max(1) as u64,
        ),
        events: Arc::clone(&events),
        native_stream_slots: Arc::new(Semaphore::new(native_stream_worker_count.max(1) as usize)),
        stream_stall_timeout: Duration::from_millis(stream_stall_timeout_ms.max(1) as u64),
    };

    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    // Register the server before it can accept connections: transport events
    // for unknown servers are dropped, so requests racing the startup
    // handshake would otherwise be lost.
    SERVER_STATES.lock().unwrap().insert(
        server_id,
        ServerState {
            shutdown_tx: Some(shutdown_tx),
            join_handle: None,
            events: Arc::clone(&events),
        },
    );
    let bind_host = host;
    let requested_port = port as u16;
    let worker_count = worker_count.max(1) as usize;

    let join_handle = thread::spawn(move || {
        let runtime = match build_runtime(worker_count, native_stream_worker_count.max(1) as usize)
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = ready_tx.send(Err(error.to_string()));
                return;
            }
        };

        runtime.block_on(async move {
            let bind_address = match resolve_bind_address(&bind_host, requested_port) {
                Ok(address) => address,
                Err(error) => {
                    let _ = ready_tx.send(Err(error));
                    return;
                }
            };
            let listener = match TcpListener::bind(bind_address).await {
                Ok(listener) => listener,
                Err(error) => {
                    let _ = ready_tx.send(Err(error.to_string()));
                    return;
                }
            };

            let local_port = match listener.local_addr() {
                Ok(address) => address.port(),
                Err(error) => {
                    let _ = ready_tx.send(Err(error.to_string()));
                    return;
                }
            };
            let mut axum_shutdown_rx = shutdown_rx.clone();
            let lifetime_shutdown_rx = shutdown_rx.clone();
            let has_web_transport_routes = runtime_state
                .routes
                .iter()
                .any(|route| route.kind == RouteTransportKind::WebTransport);
            let web_transport_state = runtime_state.clone();

            let mut app = Router::new()
                .fallback(any(handle_validated_request))
                .layer(middleware::from_fn_with_state(
                    runtime_state.clone(),
                    validate_request_middleware,
                ))
                .with_state(runtime_state);
            if let Some(cors_layer) = cors_layer {
                app = app.layer(cors_layer);
            }
            let server = axum::serve(listener, app).with_graceful_shutdown(async move {
                let _ = axum_shutdown_rx.changed().await;
            });

            // WebTransport runs beside HTTP and must never decide the server's
            // lifetime: a UDP bind or identity failure is reported and HTTP
            // keeps serving. Only servers with WebTransport routes bind UDP.
            let web_transport_task = has_web_transport_routes.then(|| {
                tokio::spawn(async move {
                    if let Err(error) = run_web_transport_listener(
                        SocketAddr::new(bind_address.ip(), local_port),
                        shutdown_rx,
                        web_transport_state,
                    )
                    .await
                    {
                        eprintln!(
                            "dart_http_server_runtime WebTransport listener failed: {error}"
                        );
                    }
                })
            });

            let _ = ready_tx.send(Ok(local_port));

            // Axum's graceful shutdown alone drives the process lifetime so
            // in-flight HTTP responses drain before the runtime is dropped. A
            // bounded grace period keeps a stuck connection from pinning the
            // runtime thread and its port forever after stop.
            let mut grace_shutdown_rx = lifetime_shutdown_rx.clone();
            tokio::select! {
                result = server.into_future() => {
                    if let Err(error) = result {
                        eprintln!("dart_http_server_runtime transport server failed: {error}");
                    }
                }
                _ = async move {
                    let _ = grace_shutdown_rx.wait_for(|stopped| *stopped).await;
                    tokio::time::sleep(SERVER_SHUTDOWN_GRACE).await;
                } => {
                    eprintln!(
                        "dart_http_server_runtime graceful shutdown exceeded {SERVER_SHUTDOWN_GRACE:?}; closing remaining connections"
                    );
                }
            }
            if let Some(task) = web_transport_task {
                if *lifetime_shutdown_rx.borrow() {
                    // The listener observed the same shutdown signal and closes
                    // its endpoint itself.
                    let _ = task.await;
                } else {
                    task.abort();
                }
            }
        });
    });

    match ready_rx.recv() {
        Ok(Ok(bound_port)) => {
            if let Some(state) = SERVER_STATES.lock().unwrap().get_mut(&server_id) {
                state.join_handle = Some(join_handle);
            }
            (server_id << 16) | i64::from(bound_port)
        }
        Ok(Err(error)) => {
            SERVER_STATES.lock().unwrap().remove(&server_id);
            events.stop();
            eprintln!("dart_http_server_runtime transport startup failed: {error}");
            let _ = join_handle.join();
            -1
        }
        Err(error) => {
            SERVER_STATES.lock().unwrap().remove(&server_id);
            events.stop();
            eprintln!("dart_http_server_runtime transport startup failed: {error}");
            let _ = join_handle.join();
            -1
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_stop_server() {
    let server_ids = SERVER_STATES
        .lock()
        .unwrap()
        .keys()
        .copied()
        .collect::<Vec<_>>();
    for server_id in server_ids {
        dart_http_server_runtime_stop_server_by_id(server_id);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_stop_server_by_id(server_id: i64) {
    {
        for request in PENDING_REQUESTS.drain_server(server_id) {
            let _ = request
                .response_tx
                .send(PendingResponseMessage::Http(TransportResponse {
                    status: 503,
                    content_type: "text/plain; charset=utf-8".to_string(),
                    body: Bytes::from_static(b"Server stopped"),
                    headers: Vec::new(),
                }));
            let _ = request.response_tx.send(PendingResponseMessage::Close);
        }
    }

    {
        let mut sessions = WEB_SOCKET_SESSIONS.lock().unwrap();
        let session_ids = sessions
            .iter()
            .filter_map(|(session_id, session)| {
                (session.server_id == server_id).then_some(*session_id)
            })
            .collect::<Vec<_>>();
        for session_id in session_ids {
            let Some(session) = sessions.remove(&session_id) else {
                continue;
            };
            session.budget.close();
            session.outgoing_budget.close();
            let _ = session.close_tx.send(Some(WebSocketClose {
                code: Some(1012),
                reason: Some("Server stopped".to_string()),
            }));
        }
    }

    {
        let mut sessions = WEB_TRANSPORT_SESSIONS.lock().unwrap();
        let session_ids = sessions
            .iter()
            .filter_map(|(session_id, session)| {
                (session.server_id == server_id).then_some(*session_id)
            })
            .collect::<Vec<_>>();
        for session_id in session_ids {
            let Some(session) = sessions.remove(&session_id) else {
                continue;
            };
            let _ = session.command_tx.send(WebTransportCommand::Close {
                code: Some(1012),
                reason: Some("Server stopped".to_string()),
            });
        }
    }

    let server_state = SERVER_STATES.lock().unwrap().remove(&server_id);
    if let Some(mut state) = server_state {
        // No event reaches Dart after this returns, so Dart may close its port.
        state.events.stop();
        if let Some(shutdown_tx) = state.shutdown_tx.take() {
            let _ = shutdown_tx.send(true);
        }
        let _ = state.join_handle.take();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_take_request(
    request_id: i64,
) -> *mut NativeTransportRequest {
    // Only the take happens under the shard lock; building the native view
    // of the request does not.
    let Some(request) = PENDING_REQUESTS
        .with(request_id, |request| request.request.take())
        .flatten()
    else {
        return std::ptr::null_mut();
    };

    let handle = Box::new(NativeTransportRequestHandle::from_transport_request(
        request,
    ));
    Box::into_raw(handle).cast::<NativeTransportRequest>()
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_free_request(value: *mut NativeTransportRequest) {
    if value.is_null() {
        return;
    }

    unsafe {
        let _ = Box::from_raw(value.cast::<NativeTransportRequestHandle>());
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_take_request_body_stream(
    request: *mut NativeTransportRequest,
    out_stream: *mut std::ffi::c_void,
) -> bool {
    if request.is_null() || out_stream.is_null() {
        return false;
    }
    let handle = unsafe { &mut *request.cast::<NativeTransportRequestHandle>() };
    let Some(stream) = handle.body_stream.take() else {
        return false;
    };
    unsafe {
        out_stream
            .cast::<NexByteStream>()
            .write(stream.into_descriptor());
    }
    true
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_accept_web_socket(
    request_id: i64,
    header_count: isize,
    headers: *const NativePair,
) -> bool {
    let headers = unsafe { read_pairs_vec(headers, header_count) };
    send_pending_response_message(
        request_id,
        PendingResponseMessage::WebSocketAccept { headers },
        true,
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_accept_web_transport(
    request_id: i64,
    header_count: isize,
    headers: *const NativePair,
) -> bool {
    let headers = unsafe { read_pairs_vec(headers, header_count) };
    send_pending_response_message(
        request_id,
        PendingResponseMessage::WebSocketAccept { headers },
        true,
    )
}

/// Opens a credit-windowed Dart stream for a pending request: `start` builds
/// the response-start message around the new window. Returns an owned handle
/// that Dart passes to `dart_stream_write` and releases with exactly one of
/// `dart_stream_finish` or `dart_stream_abort`; null when the request is gone.
fn start_dart_stream(
    request_id: i64,
    window_chunks: i64,
    window_bytes: i64,
    start: impl FnOnce(Arc<DartStreamWindow>) -> PendingResponseMessage,
) -> *mut std::ffi::c_void {
    let Some((response_tx, events)) = PENDING_REQUESTS.with(request_id, |request| {
        (
            request.response_tx.clone(),
            Arc::clone(&request.runtime_state.events),
        )
    }) else {
        return std::ptr::null_mut();
    };
    let window = Arc::new(DartStreamWindow::new(
        request_id,
        response_tx,
        events,
        window_chunks,
        window_bytes,
    ));
    if !send_pending_response_message(request_id, start(Arc::clone(&window)), false) {
        return std::ptr::null_mut();
    }
    Arc::into_raw(window).cast_mut().cast()
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_start_sse_response(
    request_id: i64,
    status: i32,
    header_count: isize,
    headers: *const NativePair,
    window_chunks: i64,
    window_bytes: i64,
) -> *mut std::ffi::c_void {
    let headers = unsafe { read_pairs_vec(headers, header_count) };
    start_dart_stream(request_id, window_chunks, window_bytes, |window| {
        PendingResponseMessage::SseStart {
            status: status as u16,
            headers,
            window,
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_start_binary_stream_response(
    request_id: i64,
    status: i32,
    content_type: *const c_char,
    content_length: i64,
    header_count: isize,
    headers: *const NativePair,
    window_chunks: i64,
    window_bytes: i64,
) -> *mut std::ffi::c_void {
    let Some(content_type) = (unsafe { read_c_string(content_type) }) else {
        return std::ptr::null_mut();
    };
    let headers = unsafe { read_pairs_vec(headers, header_count) };
    start_dart_stream(request_id, window_chunks, window_bytes, |window| {
        PendingResponseMessage::BinaryStart {
            status: status as u16,
            content_type,
            content_length: u64::try_from(content_length).ok(),
            headers,
            window,
        }
    })
}

/// Borrows the window behind a live Dart stream handle.
///
/// # Safety
///
/// `stream` must be null or a handle from `start_dart_stream` that has not
/// been finished or aborted.
unsafe fn dart_stream_window<'a>(stream: *mut std::ffi::c_void) -> Option<&'a DartStreamWindow> {
    unsafe { stream.cast::<DartStreamWindow>().cast_const().as_ref() }
}

#[unsafe(no_mangle)]
/// Copies one chunk (at most 256 KiB) into the stream exactly once. A leaf
/// call: it never blocks and never calls into Dart. Returns 1 when accepted,
/// 2 when accepted but the window is full (wait for a `BinaryStreamCredit`
/// event before writing again), and 0 when the stream no longer accepts data.
pub extern "C" fn dart_http_server_runtime_dart_stream_write(
    stream: *mut std::ffi::c_void,
    chunk: *const u8,
    chunk_length: isize,
) -> i32 {
    let Some(window) = (unsafe { dart_stream_window(stream) }) else {
        return DART_STREAM_WRITE_REJECTED;
    };
    if usize::try_from(chunk_length).is_ok_and(|length| length > MAX_BINARY_STREAM_CHUNK_BYTES) {
        return DART_STREAM_WRITE_REJECTED;
    }
    let Some(bytes) = (unsafe { copy_dart_body(chunk, chunk_length) }) else {
        return DART_STREAM_WRITE_REJECTED;
    };
    window.write(bytes)
}

/// Ends a Dart stream and releases its handle. A finished stream still sends
/// every chunk written before; an aborted one drops chunks not yet sent.
fn end_dart_stream(stream: *mut std::ffi::c_void, abort: bool) -> bool {
    if stream.is_null() {
        return false;
    }
    let window = unsafe { Arc::from_raw(stream.cast::<DartStreamWindow>().cast_const()) };
    if abort {
        window.abort();
    } else {
        window.close();
    }
    // Close is ordered after every chunk already queued on this channel.
    let sent = window
        .response_tx
        .send(PendingResponseMessage::Close)
        .is_ok();
    let _ = PENDING_REQUESTS.remove(window.request_id);
    sent
}

#[unsafe(no_mangle)]
/// Finishes a Dart stream after its queued chunks and releases the handle.
pub extern "C" fn dart_http_server_runtime_dart_stream_finish(
    stream: *mut std::ffi::c_void,
) -> bool {
    end_dart_stream(stream, false)
}

#[unsafe(no_mangle)]
/// Aborts a Dart stream, dropping unsent chunks, and releases the handle.
pub extern "C" fn dart_http_server_runtime_dart_stream_abort(stream: *mut std::ffi::c_void) {
    end_dart_stream(stream, true);
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_start_native_binary_stream_response(
    request_id: i64,
    status: i32,
    content_type: *const c_char,
    content_length: i64,
    header_count: isize,
    headers: *const NativePair,
    stream: *const NexByteStream,
) -> bool {
    let Some(content_type) = (unsafe { read_c_string(content_type) }) else {
        return false;
    };
    if stream.is_null() {
        return false;
    }
    let stream = unsafe { std::ptr::read(stream) };
    let valid = stream.is_valid()
        && stream.capabilities & NEX_CAPABILITY_THREAD_SAFE != 0
        && stream.capabilities & NEX_CAPABILITY_CONCURRENT_CANCEL != 0
        && stream.cancel.is_some();
    if !valid {
        release_rejected_native_stream(stream);
        return false;
    }
    let stream = match unsafe { AdoptedByteStream::adopt(stream) } {
        Ok(stream) if stream.cancel_handle().is_some() => stream,
        Ok(stream) => {
            stream.cancel();
            return false;
        }
        Err(failure) => {
            release_rejected_native_stream(failure.into_descriptor());
            return false;
        }
    };
    let headers = unsafe { read_pairs_vec(headers, header_count) };
    send_pending_response_message(
        request_id,
        PendingResponseMessage::NativeBinaryStart {
            status: status as u16,
            content_type,
            content_length: u64::try_from(content_length).ok(),
            headers,
            stream,
        },
        true,
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_parse_multipart(
    request: *mut NativeTransportRequest,
    content_type: *const c_char,
) -> *mut NativeMultipartForm {
    clear_last_error();

    if request.is_null() {
        set_last_error("Missing native request.");
        return std::ptr::null_mut();
    }

    let Some(content_type) = (unsafe { read_c_string(content_type) }) else {
        set_last_error("Missing request content type.");
        return std::ptr::null_mut();
    };

    let boundary = match parse_multipart_boundary(&content_type) {
        Ok(boundary) => boundary,
        Err(error) => {
            set_last_error(error);
            return std::ptr::null_mut();
        }
    };

    let request_handle = unsafe { &mut *request.cast::<NativeTransportRequestHandle>() };
    let body = request_handle.request.body;
    if body.ptr.is_null() || body.len <= 0 {
        set_last_error("Request body is empty.");
        return std::ptr::null_mut();
    }

    let body_bytes = unsafe { std::slice::from_raw_parts(body.ptr, body.len as usize) };
    let parsed_form = match parse_multipart_form(body_bytes, &boundary) {
        Ok(form) => form,
        Err(error) => {
            set_last_error(error);
            return std::ptr::null_mut();
        }
    };

    let handle = Box::new(NativeMultipartFormHandle::from_parsed_form(
        parsed_form,
        body.ptr,
    ));
    Box::into_raw(handle).cast::<NativeMultipartForm>()
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_free_multipart_form(value: *mut NativeMultipartForm) {
    if value.is_null() {
        return;
    }

    unsafe {
        let _ = Box::from_raw(value.cast::<NativeMultipartFormHandle>());
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_copy_native_bytes(
    value: NativeBytes,
    out_buffer: *mut NexBuffer,
) -> bool {
    if out_buffer.is_null() {
        set_last_error("Native buffer output pointer must not be null.");
        return false;
    }
    let bytes = match unsafe { read_native_bytes(value) } {
        Some(bytes) => bytes,
        None => {
            set_last_error("Native bytes contain an invalid pointer/length pair.");
            return false;
        }
    };
    unsafe {
        out_buffer.write(ProducedBuffer::from_vec(bytes.to_vec()).into_descriptor());
    }
    true
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_take_web_socket_connection(
    session_id: i64,
) -> *mut NativeWebSocketConnection {
    let mut sessions = WEB_SOCKET_SESSIONS.lock().unwrap();
    let Some(session) = sessions.get_mut(&session_id) else {
        return std::ptr::null_mut();
    };
    let Some(connection) = session.connection.take() else {
        return std::ptr::null_mut();
    };

    let handle = Box::new(NativeWebSocketConnectionHandle::from_connection(connection));
    Box::into_raw(handle).cast::<NativeWebSocketConnection>()
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_free_web_socket_connection(
    value: *mut NativeWebSocketConnection,
) {
    if value.is_null() {
        return;
    }

    unsafe {
        let _ = Box::from_raw(value.cast::<NativeWebSocketConnectionHandle>());
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_take_web_socket_message(
    session_id: i64,
) -> *mut NativeWebSocketMessage {
    let message = WEB_SOCKET_SESSIONS
        .lock()
        .unwrap()
        .get_mut(&session_id)
        .and_then(|session| session.messages.pop_front());
    let Some(message) = message else {
        return std::ptr::null_mut();
    };
    Box::into_raw(Box::new(NativeWebSocketMessageHandle::from_message(
        message,
    )))
    .cast()
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_free_web_socket_message(
    value: *mut NativeWebSocketMessage,
) {
    if value.is_null() {
        return;
    }

    unsafe {
        let _ = Box::from_raw(value.cast::<NativeWebSocketMessageHandle>());
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_release_web_socket_session(session_id: i64) {
    let mut sessions = WEB_SOCKET_SESSIONS.lock().unwrap();
    if sessions
        .get(&session_id)
        .is_some_and(|session| session.peer_closed)
    {
        sessions.remove(&session_id);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_take_web_transport_connection(
    session_id: i64,
) -> *mut NativeWebTransportConnection {
    let mut sessions = WEB_TRANSPORT_SESSIONS.lock().unwrap();
    let Some(session) = sessions.get_mut(&session_id) else {
        return std::ptr::null_mut();
    };
    let Some(connection) = session.connection.take() else {
        return std::ptr::null_mut();
    };

    let handle = Box::new(NativeWebTransportConnectionHandle::from_connection(
        connection,
    ));
    Box::into_raw(handle).cast::<NativeWebTransportConnection>()
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_free_web_transport_connection(
    value: *mut NativeWebTransportConnection,
) {
    if value.is_null() {
        return;
    }

    unsafe {
        let _ = Box::from_raw(value.cast::<NativeWebTransportConnectionHandle>());
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_take_web_transport_datagram(
    session_id: i64,
) -> *mut NativeWebTransportDatagram {
    let mut sessions = WEB_TRANSPORT_SESSIONS.lock().unwrap();
    let Some(session) = sessions.get_mut(&session_id) else {
        return std::ptr::null_mut();
    };
    let Some(datagram) = session.datagrams.pop_front() else {
        return std::ptr::null_mut();
    };

    let handle = Box::new(NativeWebTransportDatagramHandle::from_datagram(datagram));
    Box::into_raw(handle).cast::<NativeWebTransportDatagram>()
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_take_web_transport_stream(
    session_id: i64,
) -> *mut NativeWebTransportStream {
    let mut sessions = WEB_TRANSPORT_SESSIONS.lock().unwrap();
    let Some(session) = sessions.get_mut(&session_id) else {
        return std::ptr::null_mut();
    };
    let Some(stream) = session.streams.pop_front() else {
        return std::ptr::null_mut();
    };

    let handle = Box::new(NativeWebTransportStreamHandle::from_stream(stream));
    Box::into_raw(handle).cast::<NativeWebTransportStream>()
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_free_web_transport_stream(
    value: *mut NativeWebTransportStream,
) {
    if value.is_null() {
        return;
    }

    unsafe {
        let _ = Box::from_raw(value.cast::<NativeWebTransportStreamHandle>());
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_take_web_transport_stream_info(
    stream_id: i64,
) -> *mut NativeWebTransportStreamInfo {
    let Some(info) = WEB_TRANSPORT_OPENED_STREAMS
        .lock()
        .unwrap()
        .remove(&stream_id)
    else {
        return std::ptr::null_mut();
    };
    Box::into_raw(Box::new(NativeWebTransportStreamInfo {
        session_id: info.session_id,
        stream_id: info.stream_id,
        protocol_id: info.protocol_id,
        kind: info.kind as u8,
    }))
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_free_web_transport_stream_info(
    value: *mut NativeWebTransportStreamInfo,
) {
    if !value.is_null() {
        unsafe { drop(Box::from_raw(value)) };
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_take_web_transport_stream_chunk(
    stream_id: i64,
) -> *mut NativeWebTransportStreamChunk {
    let body = {
        let mut streams = WEB_TRANSPORT_STREAMS.lock().unwrap();
        streams.get_mut(&stream_id).and_then(|stream| {
            let body = stream.chunks.pop_front()?;
            Some(body)
        })
    };
    remove_web_transport_stream_if_complete(stream_id);
    let Some(body) = body else {
        return std::ptr::null_mut();
    };
    let handle = Box::new(NativeWebTransportStreamChunkHandle::new(stream_id, body));
    Box::into_raw(handle).cast::<NativeWebTransportStreamChunk>()
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_free_web_transport_stream_chunk(
    value: *mut NativeWebTransportStreamChunk,
) {
    if !value.is_null() {
        unsafe {
            drop(Box::from_raw(
                value.cast::<NativeWebTransportStreamChunkHandle>(),
            ))
        };
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_take_web_transport_stream_terminal(
    stream_id: i64,
) -> *mut NativeWebTransportStreamTerminal {
    let terminal = {
        let mut streams = WEB_TRANSPORT_STREAMS.lock().unwrap();
        streams
            .get_mut(&stream_id)
            .and_then(|stream| stream.terminal.take())
    };
    remove_web_transport_stream_if_complete(stream_id);
    let Some(terminal) = terminal else {
        return std::ptr::null_mut();
    };
    let handle = Box::new(NativeWebTransportStreamTerminalHandle::new(
        stream_id, terminal,
    ));
    Box::into_raw(handle).cast::<NativeWebTransportStreamTerminal>()
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_free_web_transport_stream_terminal(
    value: *mut NativeWebTransportStreamTerminal,
) {
    if !value.is_null() {
        unsafe {
            drop(Box::from_raw(
                value.cast::<NativeWebTransportStreamTerminalHandle>(),
            ))
        };
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_take_web_transport_operation(
    operation_id: i64,
) -> *mut NativeWebTransportOperation {
    let operation = WEB_TRANSPORT_OPERATIONS
        .lock()
        .unwrap()
        .remove(&operation_id);
    let Some(operation) = operation else {
        return std::ptr::null_mut();
    };
    let handle = Box::new(NativeWebTransportOperationHandle::new(operation));
    Box::into_raw(handle).cast::<NativeWebTransportOperation>()
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_free_web_transport_operation(
    value: *mut NativeWebTransportOperation,
) {
    if !value.is_null() {
        unsafe {
            drop(Box::from_raw(
                value.cast::<NativeWebTransportOperationHandle>(),
            ))
        };
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_web_transport_open_unidirectional_stream(
    session_id: i64,
) -> i64 {
    submit_web_transport_session_operation(session_id, |operation_id, permit| {
        WebTransportCommand::OpenUnidirectional {
            operation_id,
            _permit: permit,
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_web_transport_open_bidirectional_stream(
    session_id: i64,
) -> i64 {
    submit_web_transport_session_operation(session_id, |operation_id, permit| {
        WebTransportCommand::OpenBidirectional {
            operation_id,
            _permit: permit,
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_web_transport_stream_write(
    stream_id: i64,
    body: NativeBytes,
) -> i64 {
    let Some(body) = (unsafe { read_native_bytes(body) }) else {
        return 0;
    };
    if WEB_TRANSPORT_STREAMS
        .lock()
        .unwrap()
        .get(&stream_id)
        .is_none_or(|stream| body.len() > stream.budget.max_bytes)
    {
        return 0;
    }
    submit_web_transport_send_operation(stream_id, |operation_id| {
        WebTransportStreamCommand::Write {
            operation_id,
            body: body.to_vec(),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_web_transport_stream_finish(stream_id: i64) -> i64 {
    submit_web_transport_send_operation(stream_id, |operation_id| {
        WebTransportStreamCommand::Finish { operation_id }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_web_transport_stream_reset(
    stream_id: i64,
    error_code: u32,
) -> i64 {
    submit_web_transport_send_operation(stream_id, |operation_id| {
        WebTransportStreamCommand::Reset {
            operation_id,
            error_code,
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_web_transport_stream_stop(
    stream_id: i64,
    error_code: u32,
) -> i64 {
    let operation_id = NEXT_WEB_TRANSPORT_OPERATION_ID.fetch_add(1, Ordering::Relaxed);
    let (info, runtime_state, stop_tx) = {
        let streams = WEB_TRANSPORT_STREAMS.lock().unwrap();
        let Some(stream) = streams.get(&stream_id) else {
            return 0;
        };
        (
            stream.info,
            stream.runtime_state.clone(),
            stream.stop_tx.clone(),
        )
    };
    let Some(stop_tx) = stop_tx else { return 0 };
    if stop_tx.send(error_code).is_err() {
        return 0;
    }
    push_web_transport_operation(
        WebTransportOperationResult {
            operation_id,
            session_id: info.session_id,
            stream_id,
            protocol_id: info.protocol_id,
            kind: WebTransportOperationKind::Stop,
            error: None,
        },
        &runtime_state,
    );
    operation_id
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_free_web_transport_datagram(
    value: *mut NativeWebTransportDatagram,
) {
    if value.is_null() {
        return;
    }

    unsafe {
        let _ = Box::from_raw(value.cast::<NativeWebTransportDatagramHandle>());
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_web_transport_send_datagram(
    session_id: i64,
    body: NativeBytes,
) -> bool {
    let Some(body) = (unsafe { read_native_bytes(body) }) else {
        return false;
    };
    let (command_tx, permit) = {
        let sessions = WEB_TRANSPORT_SESSIONS.lock().unwrap();
        let Some(session) = sessions.get(&session_id) else {
            return false;
        };
        let Some(permit) = session.outgoing_budget.try_reserve(body.len()) else {
            return false;
        };
        (session.command_tx.clone(), permit)
    };

    command_tx
        .send(WebTransportCommand::SendDatagram {
            body: body.to_vec(),
            _permit: permit,
        })
        .is_ok()
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_web_transport_send_stream(
    session_id: i64,
    body: NativeBytes,
) -> bool {
    let Some(body) = (unsafe { read_native_bytes(body) }) else {
        return false;
    };
    let (command_tx, permit) = {
        let sessions = WEB_TRANSPORT_SESSIONS.lock().unwrap();
        let Some(session) = sessions.get(&session_id) else {
            return false;
        };
        let Some(permit) = session.outgoing_budget.try_reserve(body.len()) else {
            return false;
        };
        (session.command_tx.clone(), permit)
    };

    command_tx
        .send(WebTransportCommand::SendStream {
            body: body.to_vec(),
            _permit: permit,
        })
        .is_ok()
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_web_transport_close(
    session_id: i64,
    code: i32,
    reason: *const c_char,
) -> bool {
    let reason = unsafe { read_optional_c_string(reason) };
    let command_tx = {
        let sessions = WEB_TRANSPORT_SESSIONS.lock().unwrap();
        let Some(session) = sessions.get(&session_id) else {
            return false;
        };
        session.command_tx.clone()
    };

    command_tx
        .send(WebTransportCommand::Close {
            code: if code <= 0 { None } else { Some(code as u32) },
            reason,
        })
        .is_ok()
}

fn submit_web_socket_write(
    session_id: i64,
    bytes: usize,
    message: impl FnOnce() -> Message,
) -> i64 {
    let (tx, state, permit) = {
        let sessions = WEB_SOCKET_SESSIONS.lock().unwrap();
        let Some(session) = sessions.get(&session_id) else {
            return 0;
        };
        if session.peer_closed || session.close_tx.borrow().is_some() {
            return 0;
        }
        let Some(permit) = session.outgoing_budget.try_reserve(bytes) else {
            return 0;
        };
        (
            session.command_tx.clone(),
            session.runtime_state.clone(),
            permit,
        )
    };
    let operation_id = NEXT_BINARY_CHUNK_ID.fetch_add(1, Ordering::Relaxed);
    let command = WebSocketWrite {
        message: message(),
        completion: WebSocketWriteCompletion {
            operation_id,
            runtime_state: state,
            consumed: false,
            _permit: permit,
        },
    };
    match tx.send(command) {
        Ok(()) => operation_id,
        Err(mpsc::error::SendError(mut command)) => {
            command.completion.operation_id = 0;
            0
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_web_socket_send_text(
    session_id: i64,
    text: *const c_char,
) -> i64 {
    if text.is_null() {
        return 0;
    }
    let text = unsafe { CStr::from_ptr(text) };
    let Ok(text) = text.to_str() else {
        return 0;
    };
    submit_web_socket_write(session_id, text.len(), || {
        Message::Text(text.to_owned().into())
    })
}

#[unsafe(no_mangle)]
/// Queues one binary frame, copying the borrowed bytes once. Called as a leaf
/// function; it never calls back into Dart.
pub extern "C" fn dart_http_server_runtime_web_socket_send_binary(
    session_id: i64,
    body: *const u8,
    body_length: isize,
) -> i64 {
    let Some(body) = (unsafe {
        read_native_bytes(NativeBytes {
            ptr: body,
            len: body_length,
        })
    }) else {
        return 0;
    };
    submit_web_socket_write(session_id, body.len(), || {
        Message::Binary(Bytes::copy_from_slice(body))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_web_socket_close(
    session_id: i64,
    code: i32,
    reason: *const c_char,
) -> bool {
    let reason = unsafe { read_optional_c_string(reason) };
    let sessions = WEB_SOCKET_SESSIONS.lock().unwrap();
    let Some(session) = sessions.get(&session_id) else {
        return false;
    };
    session.budget.close();
    session.outgoing_budget.close();
    session
        .close_tx
        .send(Some(WebSocketClose {
            code: if code <= 0 { None } else { Some(code as u16) },
            reason,
        }))
        .is_ok()
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_take_last_error() -> *mut c_char {
    let Some(message) = LAST_ERROR.lock().unwrap().take() else {
        return std::ptr::null_mut();
    };

    match CString::new(message) {
        Ok(message) => message.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_free_string(value: *mut c_char) {
    if value.is_null() {
        return;
    }

    unsafe {
        let _ = CString::from_raw(value);
    }
}

/// Copies a body borrowed from Dart (typically a `TypedData.address` passed to
/// a leaf call) into one owned `Bytes`: the single Dart-to-Rust copy.
///
/// # Safety
///
/// A non-null `body` must point to `length` readable bytes for this call.
unsafe fn copy_dart_body(body: *const u8, length: isize) -> Option<Bytes> {
    unsafe {
        read_native_bytes(NativeBytes {
            ptr: body,
            len: length,
        })
    }
    .map(Bytes::copy_from_slice)
}

#[unsafe(no_mangle)]
/// Completes a buffered HTTP response. Dart calls this as a leaf function with
/// the address of its response bytes, which are copied exactly once into the
/// response body. It never calls back into Dart.
pub extern "C" fn dart_http_server_runtime_send_response(
    request_id: i64,
    status: i32,
    content_type: *const c_char,
    body: *const u8,
    body_length: isize,
    header_count: isize,
    headers: *const NativePair,
) -> bool {
    let Some(content_type) = (unsafe { read_c_string(content_type) }) else {
        return false;
    };
    let Some(body) = (unsafe { copy_dart_body(body, body_length) }) else {
        return false;
    };
    let headers = unsafe { read_pairs_vec(headers, header_count) };

    send_pending_response_message(
        request_id,
        PendingResponseMessage::Http(TransportResponse {
            status: status as u16,
            content_type,
            body,
            headers,
        }),
        true,
    )
}

fn validate_buffered_body(
    headers: &HeaderMap,
    bytes: Bytes,
    request_body: Option<&RequestBodyValidation>,
    state: &ServerRuntimeState,
) -> Result<ValidatedBody, Response<Body>> {
    let body = validate_and_read_body(headers, bytes, request_body)?;
    if let Some(request_body) = request_body {
        validate_request_body(&body, request_body, state)?;
    }
    Ok(body)
}

fn is_body_limit_error(error: &axum::Error) -> bool {
    use std::error::Error;
    let mut source = error.source();
    while let Some(error) = source {
        if error.is::<http_body_util::LengthLimitError>() {
            return true;
        }
        source = error.source();
    }
    false
}

fn body_limit_response() -> Response<Body> {
    response(
        StatusCode::PAYLOAD_TOO_LARGE,
        "text/plain; charset=utf-8",
        "Request body exceeds limit".to_string(),
    )
}

async fn validate_request_middleware(
    State(runtime_state): State<ServerRuntimeState>,
    request: Request<Body>,
    next: Next,
) -> Response<Body> {
    let is_head = request.method() == Method::HEAD;
    let response = validate_request(runtime_state, request, next).await;
    if is_head {
        strip_head_response_body(response)
    } else {
        response
    }
}

/// Drops a HEAD response body while keeping the length a GET would report.
fn strip_head_response_body(response: Response<Body>) -> Response<Body> {
    let (mut parts, body) = response.into_parts();
    if !parts.headers.contains_key(header::CONTENT_LENGTH)
        && let Some(length) = axum::body::HttpBody::size_hint(&body).exact()
    {
        parts
            .headers
            .insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    }
    drop(body);
    Response::from_parts(parts, Body::empty())
}

async fn validate_request(
    runtime_state: ServerRuntimeState,
    request: Request<Body>,
    next: Next,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let body = Body::new(DrainUnreadBody::new(&parts.headers, body));
    let requested_kind = if wants_web_socket_upgrade(&parts.headers) {
        RouteTransportKind::WebSocket
    } else {
        RouteTransportKind::Http
    };

    let route_match = match lookup_route(
        &runtime_state,
        parts.method.as_str(),
        parts.uri.path(),
        requested_kind,
    ) {
        Ok(matched) => matched,
        Err(RouteMiss::MethodNotAllowed { allow }) => {
            return response_with_headers(
                StatusCode::METHOD_NOT_ALLOWED,
                "text/plain; charset=utf-8",
                &[("allow".to_string(), allow)],
                "Method not allowed".to_string(),
            );
        }
        Err(RouteMiss::NotFound) => {
            return response(
                StatusCode::NOT_FOUND,
                "text/plain; charset=utf-8",
                "Not found".to_string(),
            );
        }
    };
    // A route's own body limit replaces the server-wide one.
    let body_limit = route_match
        .request_body
        .as_ref()
        .and_then(|request_body| request_body.max_bytes)
        .unwrap_or(runtime_state.body_limit);
    if parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|length| length > body_limit as u64)
    {
        return body_limit_response();
    }
    let body = Body::new(http_body_util::Limited::new(body, body_limit));
    let query = parse_query(parts.uri.query());
    let headers = collect_headers(&parts.headers);

    if let Err(error_response) = validate_string_map(
        &route_match.path_params,
        route_match.params_schema_id.as_deref(),
        "Path parameters",
        &runtime_state,
    ) {
        return error_response;
    }
    if let Err(error_response) = validate_query_map(
        &query_map(&query),
        route_match.query_schema_id.as_deref(),
        route_match.query_schema.as_deref(),
        &runtime_state,
    ) {
        return error_response;
    }
    if let Err(error_response) = validate_string_map(
        &headers,
        route_match.headers_schema_id.as_deref(),
        "Headers",
        &runtime_state,
    ) {
        return error_response;
    }

    match route_match.kind {
        RouteTransportKind::Http => {
            let streams_body = route_match
                .request_body
                .as_ref()
                .is_some_and(|request_body| request_body.streaming);
            if streams_body {
                let request_body = route_match
                    .request_body
                    .as_ref()
                    .expect("streaming route has a request body");
                let actual_content_type = parts
                    .headers
                    .get(header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok());
                if !request_body.accepts(actual_content_type) {
                    return request_body.unsupported_media_type();
                }
                let mut request = Request::from_parts(parts, body);
                request.extensions_mut().insert(ValidatedRouteRequest {
                    route_match,
                    query,
                    headers,
                    body: None,
                    runtime_state,
                });
                return next.run(request).await;
            }
            let body_bytes = match axum::body::to_bytes(body, body_limit).await {
                Ok(bytes) => bytes,
                Err(error) => {
                    let too_large = is_body_limit_error(&error);
                    return response(
                        if too_large {
                            StatusCode::PAYLOAD_TOO_LARGE
                        } else {
                            StatusCode::BAD_REQUEST
                        },
                        "text/plain; charset=utf-8",
                        "Request body exceeds limit or could not be read".to_string(),
                    );
                }
            };
            let validated_body = if body_bytes.len() >= 64 * 1024 {
                // Full JSON parsing and schema traversal are CPU work. Keep
                // large bodies off the Tokio threads polling other sockets.
                let headers = parts.headers.clone();
                let request_body = route_match.request_body.clone();
                let state = runtime_state.clone();
                match tokio::task::spawn_blocking(move || {
                    validate_buffered_body(&headers, body_bytes, request_body.as_ref(), &state)
                })
                .await
                {
                    Ok(result) => result,
                    Err(_) => {
                        return response(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "text/plain; charset=utf-8",
                            "Request body validation failed".to_string(),
                        );
                    }
                }
            } else {
                validate_buffered_body(
                    &parts.headers,
                    body_bytes,
                    route_match.request_body.as_ref(),
                    &runtime_state,
                )
            };
            let body = match validated_body {
                Ok(body) => body,
                Err(error) => return error,
            };

            let mut request = Request::from_parts(parts, Body::empty());
            request.extensions_mut().insert(ValidatedRouteRequest {
                route_match,
                query,
                headers,
                body: Some(body),
                runtime_state,
            });
            next.run(request).await
        }
        RouteTransportKind::WebSocket | RouteTransportKind::WebTransport => {
            let mut request = Request::from_parts(parts, body);
            request.extensions_mut().insert(ValidatedRouteRequest {
                route_match,
                query,
                headers,
                body: None,
                runtime_state,
            });
            next.run(request).await
        }
    }
}

async fn handle_validated_request(mut request: Request<Body>) -> Response<Body> {
    let Some(validated) = request.extensions_mut().remove::<ValidatedRouteRequest>() else {
        return response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "text/plain; charset=utf-8",
            "Request validation context is missing".to_string(),
        );
    };

    match validated.route_match.kind {
        RouteTransportKind::Http => {
            let streams_body = validated
                .route_match
                .request_body
                .as_ref()
                .is_some_and(|request_body| request_body.streaming);
            let body_stream = streams_body.then(|| request.into_body());
            handle_http_request(
                validated.route_match,
                validated.query,
                validated.headers,
                validated.body.unwrap_or_else(ValidatedBody::none),
                body_stream,
                &validated.runtime_state,
            )
            .await
        }
        RouteTransportKind::WebSocket => {
            let (parts, _body) = request.into_parts();
            handle_web_socket_request(
                parts,
                validated.route_match,
                validated.query,
                validated.headers,
                validated.runtime_state,
            )
            .await
        }
        RouteTransportKind::WebTransport => response(
            StatusCode::NOT_IMPLEMENTED,
            "text/plain; charset=utf-8",
            "WebTransport routes require the HTTP/3 transport listener.".to_string(),
        ),
    }
}

async fn handle_http_request(
    route_match: NativeRouteMatch,
    query: QueryPairs,
    headers: HashMap<String, String>,
    body: ValidatedBody,
    body_stream: Option<Body>,
    runtime_state: &ServerRuntimeState,
) -> Response<Body> {
    let (limit_tx, mut limit_rx) = watch::channel(false);
    let transport_request = TransportRequest {
        route_id: route_match.route_id,
        path_params: route_match.path_params,
        query,
        headers,
        body: body.bytes,
        body_stream: body_stream
            .map(|body| ProducedIncomingBodyStream::from_body(body, limit_tx.clone())),
        request_kind: NativeRequestKind::Http,
        body_kind: body.kind,
    };

    let (request_id, mut response_rx) =
        match dispatch_request_to_dart(transport_request, runtime_state) {
            Ok(value) => value,
            Err(error_response) => return error_response,
        };

    let first_response = tokio::select! {
        biased;
        _ = limit_rx.changed() => { return body_limit_response(); }
        response = response_rx.recv() => response,
    };
    if *limit_rx.borrow() {
        return body_limit_response();
    }
    match first_response {
        Some(PendingResponseMessage::Http(transport_response)) => response_body_with_headers(
            StatusCode::from_u16(transport_response.status)
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            &transport_response.content_type,
            &transport_response.headers,
            Body::from(transport_response.body),
        ),
        Some(PendingResponseMessage::SseStart {
            status,
            headers,
            window,
        }) => {
            // SSE shares the binary stream lifetime: dropping the body (client
            // disconnect or completion) removes the pending request and tells
            // Dart to cancel its event subscription. Encoded events arrive as
            // chunks under the same credit window as binary streams.
            let lifetime = BinaryResponseLifetime {
                request_id,
                runtime_state: runtime_state.clone(),
                window,
            };
            response_body_with_headers(
                StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
                "text/event-stream; charset=utf-8",
                &headers,
                dart_stream_body(response_rx, lifetime),
            )
        }
        Some(PendingResponseMessage::BinaryStart {
            status,
            content_type,
            content_length,
            mut headers,
            window,
        }) => {
            if let Some(content_length) = content_length {
                headers.push((
                    header::CONTENT_LENGTH.as_str().to_string(),
                    content_length.to_string(),
                ));
            }
            let lifetime = BinaryResponseLifetime {
                request_id,
                runtime_state: runtime_state.clone(),
                window,
            };
            response_body_with_headers(
                StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
                &content_type,
                &headers,
                dart_stream_body(response_rx, lifetime),
            )
        }
        Some(PendingResponseMessage::NativeBinaryStart {
            status,
            content_type,
            content_length,
            mut headers,
            stream,
        }) => {
            if let Some(content_length) = content_length {
                headers.push((
                    header::CONTENT_LENGTH.as_str().to_string(),
                    content_length.to_string(),
                ));
            }
            let cancel = stream
                .cancel_handle()
                .expect("native HTTP response streams require concurrent cancellation");
            let Ok(slot) = runtime_state
                .native_stream_slots
                .clone()
                .try_acquire_owned()
            else {
                return response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "text/plain; charset=utf-8",
                    "Native response reader capacity exhausted".to_string(),
                );
            };
            let (sender, mut receiver) = mpsc::channel(1);
            let (stopped_tx, stopped_rx) = watch::channel(false);
            let (progress_tx, mut progress_rx) = watch::channel(tokio::time::Instant::now());
            let cancel_on_drop = CancelNativeResponseOnDrop {
                cancel: cancel.clone(),
                stopped: stopped_tx.clone(),
            };
            let mut monitor_stopped = stopped_rx.clone();
            let stall_timeout = runtime_state.stream_stall_timeout;
            tokio::spawn(async move {
                loop {
                    let deadline = *progress_rx.borrow_and_update() + stall_timeout;
                    tokio::select! {
                        _ = monitor_stopped.wait_for(|stopped| *stopped) => break,
                        changed = progress_rx.changed() => if changed.is_err() { break; },
                        _ = tokio::time::sleep_until(deadline) => {
                            stopped_tx.send_replace(true);
                            cancel.cancel();
                            break;
                        }
                    }
                }
            });
            let runtime = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || {
                let _slot = slot;
                run_native_response_worker(
                    stream,
                    sender,
                    content_length,
                    stopped_rx,
                    progress_tx,
                    runtime,
                )
            });
            let stream = async_stream::stream! {
                let _cancel_on_drop = cancel_on_drop;
                while let Some(result) = receiver.recv().await {
                    yield result;
                }
            };

            response_body_with_headers(
                StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
                &content_type,
                &headers,
                Body::from_stream(stream),
            )
        }
        Some(PendingResponseMessage::Close) | None => response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "text/plain; charset=utf-8",
            "Request handling failed".to_string(),
        ),
        Some(PendingResponseMessage::BinaryChunk(_)) => response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "text/plain; charset=utf-8",
            "Unexpected binary chunk before binary stream start".to_string(),
        ),
        Some(PendingResponseMessage::WebSocketAccept { .. }) => response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "text/plain; charset=utf-8",
            "Unexpected WebSocket response for HTTP request".to_string(),
        ),
    }
}

async fn handle_web_socket_request(
    mut parts: http::request::Parts,
    route_match: NativeRouteMatch,
    query: QueryPairs,
    headers: HashMap<String, String>,
    runtime_state: ServerRuntimeState,
) -> Response<Body> {
    let max_pending_messages = route_match.max_pending_messages;
    let max_pending_bytes = route_match.max_pending_bytes;
    let keep_alive = route_match.keep_alive;
    let route_id = route_match.route_id;
    let path_params = route_match.path_params;
    let transport_request = TransportRequest {
        route_id: route_id.clone(),
        path_params: path_params.clone(),
        query: query.clone(),
        headers: headers.clone(),
        body: None,
        body_stream: None,
        request_kind: NativeRequestKind::WebSocket,
        body_kind: NativeBodyKind::None,
    };

    let (request_id, mut response_rx) =
        match dispatch_request_to_dart(transport_request, &runtime_state) {
            Ok(value) => value,
            Err(error_response) => return error_response,
        };
    let handshake = HandshakeAbandonGuard::new(request_id, &runtime_state);

    match response_rx.recv().await {
        Some(PendingResponseMessage::Http(transport_response)) => response_body_with_headers(
            StatusCode::from_u16(transport_response.status)
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            &transport_response.content_type,
            &transport_response.headers,
            Body::from(transport_response.body),
        ),
        Some(PendingResponseMessage::WebSocketAccept {
            headers: response_headers,
        }) => {
            let websocket = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
                Ok(websocket) => websocket,
                Err(rejection) => return rejection.into_response(),
            };

            let mut response = websocket
                .max_message_size(max_pending_bytes)
                .max_frame_size(max_pending_bytes)
                .on_upgrade(move |socket| {
                    handle_web_socket_session(
                        socket,
                        handshake,
                        request_id,
                        route_id,
                        path_params,
                        query,
                        headers,
                        max_pending_messages,
                        max_pending_bytes,
                        keep_alive,
                        runtime_state,
                    )
                })
                .into_response();
            append_headers(response.headers_mut(), &response_headers);
            response
        }
        _ => response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "text/plain; charset=utf-8",
            "WebSocket handshake failed".to_string(),
        ),
    }
}

async fn handle_web_socket_session(
    socket: WebSocket,
    handshake: HandshakeAbandonGuard,
    request_id: i64,
    route_id: String,
    path_params: HashMap<String, String>,
    query: QueryPairs,
    headers: HashMap<String, String>,
    max_pending_messages: usize,
    max_pending_bytes: usize,
    keep_alive: Option<WebSocketKeepAlive>,
    runtime_state: ServerRuntimeState,
) {
    let session_id = NEXT_WEB_SOCKET_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    let (command_tx, mut command_rx) = mpsc::unbounded_channel::<WebSocketWrite>();
    let (close_tx, mut close_rx) = watch::channel(None::<WebSocketClose>);
    let budget = IngressBudget::new(max_pending_messages, max_pending_bytes);
    let outgoing_budget = IngressBudget::new(
        runtime_state.web_socket_max_pending_messages,
        runtime_state.web_socket_max_pending_bytes,
    );
    WEB_SOCKET_SESSIONS.lock().unwrap().insert(
        session_id,
        WebSocketSessionState {
            server_id: runtime_state.server_id,
            connection: Some(WebSocketConnection {
                session_id,
                request_id,
                route_id,
                path_params,
                query,
                headers,
            }),
            messages: VecDeque::new(),
            budget: Arc::clone(&budget),
            command_tx,
            close_tx,
            outgoing_budget: Arc::clone(&outgoing_budget),
            runtime_state: runtime_state.clone(),
            peer_closed: false,
            accepting_messages: true,
        },
    );
    handshake.disarm();
    notify_transport_event(
        &runtime_state,
        TransportEventKind::WebSocketOpened,
        session_id,
    );
    let (mut sink, mut source) = socket.split();
    // Every received frame, including pongs, proves the client is alive.
    let activity = Arc::new(AtomicU64::new(0));
    {
        let incoming = async {
            while let Some(incoming) = source.next().await {
                activity.fetch_add(1, Ordering::Relaxed);
                let (kind, body) = match incoming {
                    Ok(Message::Text(text)) => (
                        WebSocketMessageKind::Text,
                        text.as_str().as_bytes().to_vec(),
                    ),
                    Ok(Message::Binary(bytes)) => (WebSocketMessageKind::Binary, bytes.to_vec()),
                    Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => continue,
                    _ => break,
                };
                if !push_web_socket_message(
                    session_id,
                    WebSocketIncomingMessage {
                        session_id,
                        kind,
                        body,
                        permit: None,
                    },
                )
                .await
                {
                    break;
                }
                notify_transport_event(
                    &runtime_state,
                    TransportEventKind::WebSocketMessageReady,
                    session_id,
                );
            }
        };
        let outgoing = async {
            let mut keep_alive =
                keep_alive.map(|config| KeepAliveState::new(config, Arc::clone(&activity)));
            loop {
                let next = tokio::select! {
                    command = command_rx.recv() => OutgoingWebSocketEvent::Command(command),
                    due = next_keep_alive(&mut keep_alive) => OutgoingWebSocketEvent::KeepAlive(due),
                };
                match next {
                    OutgoingWebSocketEvent::Command(None) => break,
                    OutgoingWebSocketEvent::Command(Some(mut command)) => {
                        command.completion.consumed = matches!(
                            tokio::time::timeout(
                                runtime_state.web_socket_write_stall_timeout,
                                sink.send(command.message)
                            )
                            .await,
                            Ok(Ok(()))
                        );
                        if !command.completion.consumed {
                            break;
                        }
                    }
                    OutgoingWebSocketEvent::KeepAlive(KeepAliveDue::Ping) => {
                        let sent = tokio::time::timeout(
                            runtime_state.web_socket_write_stall_timeout,
                            sink.send(Message::Ping(Bytes::new())),
                        )
                        .await;
                        if !matches!(sent, Ok(Ok(()))) {
                            break;
                        }
                        if let Some(state) = keep_alive.as_mut() {
                            state.ping_sent();
                        }
                    }
                    // The client stopped answering; drop the connection.
                    OutgoingWebSocketEvent::KeepAlive(KeepAliveDue::Dead) => break,
                }
            }
        };
        tokio::pin!(incoming, outgoing);
        tokio::select! { _ = &mut incoming => {}, _ = &mut outgoing => {}, _ = close_rx.changed() => {} }
    }
    budget.close();
    outgoing_budget.close();
    // Cancellation bypasses queued data and interrupts a stalled sink send.
    let close = close_rx.borrow().clone();
    if let Some(close) = close {
        let frame = CloseFrame {
            code: close.code.unwrap_or(close_code::NORMAL),
            reason: close.reason.unwrap_or_default().into(),
        };
        let _ = tokio::time::timeout(
            Duration::from_millis(250),
            sink.send(Message::Close(Some(frame))),
        )
        .await;
    }
    drop(command_rx); // negatively acknowledge every queued write before closed
    if let Some(session) = WEB_SOCKET_SESSIONS.lock().unwrap().get_mut(&session_id) {
        session.peer_closed = true;
        session.accepting_messages = false;
    }
    notify_transport_event(
        &runtime_state,
        TransportEventKind::WebSocketClosed,
        session_id,
    );
}

async fn run_web_transport_listener(
    bind_address: SocketAddr,
    mut shutdown_rx: watch::Receiver<bool>,
    runtime_state: ServerRuntimeState,
) -> Result<(), String> {
    let identity = Identity::self_signed(["localhost", "127.0.0.1", "::1"])
        .map_err(|error| format!("Failed to create WebTransport TLS identity: {error}"))?;
    let config = WebTransportServerConfig::builder()
        .with_bind_address(bind_address)
        .with_identity(identity)
        .keep_alive_interval(Some(Duration::from_secs(3)))
        .build();
    let endpoint = WebTransportEndpoint::server(config)
        .map_err(|error| format!("Failed to bind WebTransport UDP listener: {error}"))?;

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                endpoint.close(VarInt::from_u32(0), b"Server stopped");
                return Ok(());
            }
            incoming_session = endpoint.accept() => {
                let runtime_state = runtime_state.clone();
                tokio::spawn(async move {
                    if let Err(error) = handle_web_transport_incoming_session(incoming_session, runtime_state).await {
                        eprintln!("dart_http_server_runtime WebTransport session failed: {error}");
                    }
                });
            }
        }
    }
}

async fn handle_web_transport_incoming_session(
    incoming_session: wtransport::endpoint::IncomingSession,
    runtime_state: ServerRuntimeState,
) -> Result<(), String> {
    let session_request = incoming_session
        .await
        .map_err(|error| format!("Failed to read WebTransport session request: {error}"))?;
    let (path, query) = split_web_transport_path(session_request.path());
    let route_match = match match_route(
        &runtime_state,
        "GET",
        &path,
        RouteTransportKind::WebTransport,
    ) {
        Some(route_match) => route_match,
        None => {
            session_request.forbidden().await;
            return Ok(());
        }
    };
    let headers = session_request.headers().clone();
    let headers = collect_web_transport_headers(headers);
    let query = parse_query(query);

    if validate_string_map(
        &route_match.path_params,
        route_match.params_schema_id.as_deref(),
        "Path parameters",
        &runtime_state,
    )
    .is_err()
        || validate_query_map(
            &query_map(&query),
            route_match.query_schema_id.as_deref(),
            route_match.query_schema.as_deref(),
            &runtime_state,
        )
        .is_err()
        || validate_string_map(
            &headers,
            route_match.headers_schema_id.as_deref(),
            "Headers",
            &runtime_state,
        )
        .is_err()
    {
        session_request.forbidden().await;
        return Ok(());
    }

    let max_pending_messages = route_match.max_pending_messages;
    let max_pending_bytes = route_match.max_pending_bytes;
    let route_id = route_match.route_id;
    let path_params = route_match.path_params;
    let transport_request = TransportRequest {
        route_id: route_id.clone(),
        path_params: path_params.clone(),
        query: query.clone(),
        headers: headers.clone(),
        body: None,
        body_stream: None,
        request_kind: NativeRequestKind::WebTransport,
        body_kind: NativeBodyKind::None,
    };

    let (request_id, mut response_rx) =
        match dispatch_request_to_dart(transport_request, &runtime_state) {
            Ok(value) => value,
            Err(_) => {
                session_request.forbidden().await;
                return Ok(());
            }
        };
    let handshake = HandshakeAbandonGuard::new(request_id, &runtime_state);

    match response_rx.recv().await {
        Some(PendingResponseMessage::Http(_)) => {
            session_request.forbidden().await;
        }
        Some(PendingResponseMessage::WebSocketAccept {
            headers: response_headers,
        }) => {
            let connection = session_request
                .accept_with_headers(response_headers)
                .await
                .map_err(|error| format!("Failed to accept WebTransport session: {error}"))?;
            handle_web_transport_session(
                connection,
                handshake,
                request_id,
                route_id,
                path_params,
                query,
                headers,
                max_pending_messages,
                max_pending_bytes,
                runtime_state,
            )
            .await;
        }
        _ => {
            session_request.forbidden().await;
        }
    }

    Ok(())
}

async fn handle_web_transport_session(
    connection: WebTransportConnection,
    handshake: HandshakeAbandonGuard,
    request_id: i64,
    route_id: String,
    path_params: HashMap<String, String>,
    query: QueryPairs,
    headers: HashMap<String, String>,
    max_pending_messages: usize,
    max_pending_bytes: usize,
    runtime_state: ServerRuntimeState,
) {
    let session_id = NEXT_WEB_TRANSPORT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    let (command_tx, mut command_rx) = mpsc::unbounded_channel::<WebTransportCommand>();
    {
        let mut sessions = WEB_TRANSPORT_SESSIONS.lock().unwrap();
        sessions.insert(
            session_id,
            WebTransportSessionState {
                server_id: runtime_state.server_id,
                connection: Some(WebTransportConnectionInfo {
                    session_id,
                    request_id,
                    route_id,
                    path_params,
                    query,
                    headers,
                }),
                datagrams: VecDeque::new(),
                streams: VecDeque::new(),
                budget: IngressBudget::new(max_pending_messages, max_pending_bytes),
                outgoing_budget: IngressBudget::new(max_pending_messages, max_pending_bytes),
                stream_slots: IngressBudget::new(max_pending_messages, 0),
                max_pending_messages,
                max_pending_bytes,
                command_tx,
            },
        );
    }
    handshake.disarm();
    notify_transport_event(
        &runtime_state,
        TransportEventKind::WebTransportOpened,
        session_id,
    );

    loop {
        tokio::select! {
                    incoming = connection.receive_datagram() => {
                        match incoming {
                            Ok(datagram) => {
                                let accepted = push_web_transport_datagram(
                                    session_id,
                                    WebTransportIncomingDatagram {
                                        session_id,
                                        body: datagram.payload().to_vec(),
                                    permit: None,
        },
                                );
                                if !accepted {
                                    connection.close(
                                        VarInt::from_u32(REALTIME_OVERLOAD_CODE),
                                        b"incoming queue limit exceeded",
                                    );
                                    break;
                                }
                                notify_transport_event(
                                    &runtime_state,
                                    TransportEventKind::WebTransportDatagramReady,
                                    session_id,
                                );
                            }
                            Err(_) => break,
                        }
                    }
                    incoming = connection.accept_uni() => {
                        match incoming {
                            Ok(stream) => {
                                register_web_transport_receive_stream(
                                    session_id,
                                    WebTransportStreamKind::IncomingUnidirectional,
                                    stream,
                                    None,
                                    runtime_state.clone(),
                                    true,
                                    max_pending_messages,
                                    max_pending_bytes,
                                );
                            }
                            Err(_) => break,
                        }
                    }
                    incoming = connection.accept_bi() => {
                        match incoming {
                            Ok((send, receive)) => {
                                register_web_transport_receive_stream(
                                    session_id,
                                    WebTransportStreamKind::IncomingBidirectional,
                                    receive,
                                    Some(send),
                                    runtime_state.clone(),
                                    false,
                                    max_pending_messages,
                                    max_pending_bytes,
                                );
                            }
                            Err(_) => break,
                        }
                    }
                    command = command_rx.recv() => {
                        match command {
                            Some(WebTransportCommand::SendDatagram { body, _permit }) => {
                                if connection.send_datagram(body).is_err() {
                                    break;
                                }
                            }
                            Some(WebTransportCommand::SendStream { body, _permit }) => {
                                let result = tokio::time::timeout(runtime_state.stream_stall_timeout, async {
                                    let opening = connection.open_uni().await.map_err(|e| e.to_string())?;
                                    let mut stream = opening.await.map_err(|e| e.to_string())?;
                                    stream.write_all(&body).await.map_err(|e| e.to_string())?;
                                    stream.finish().await.map_err(|e| e.to_string())
                                }).await;
                                if !matches!(result, Ok(Ok(()))) {
                                    connection.close(VarInt::from_u32(REALTIME_OVERLOAD_CODE), b"outgoing stream stalled");
                                    break;
                                }
                            }
                            Some(WebTransportCommand::OpenUnidirectional { operation_id, _permit }) => {
                                let connection = connection.clone();
                                let runtime_state = runtime_state.clone();
                                tokio::spawn(async move {
                                    let _slot = _permit;
                                    open_web_transport_unidirectional_stream(
                                        connection,
                                        session_id,
                                        operation_id,
                                        runtime_state,
                                    ).await;
                                });
                            }
                            Some(WebTransportCommand::OpenBidirectional { operation_id, _permit }) => {
                                let connection = connection.clone();
                                let runtime_state = runtime_state.clone();
                                tokio::spawn(async move {
                                    let _slot = _permit;
                                    open_web_transport_bidirectional_stream(
                                        connection,
                                        session_id,
                                        operation_id,
                                        runtime_state,
                                    ).await;
                                });
                            }
                            Some(WebTransportCommand::Close { code, reason }) => {
                                let code = code.map(VarInt::from_u32).unwrap_or_else(|| VarInt::from_u32(0));
                                let reason = reason.unwrap_or_default();
                                connection.close(code, reason.as_bytes());
                                break;
                            }
                            None => break,
                        }
                    }
                }
    }

    for stream in WEB_TRANSPORT_STREAMS
        .lock()
        .unwrap()
        .values()
        .filter(|s| s.info.session_id == session_id)
    {
        stream.budget.close();
        if let Some(stop) = &stream.stop_tx {
            let _ = stop.send(0);
        }
    }
    let _ = WEB_TRANSPORT_SESSIONS.lock().unwrap().remove(&session_id);
    WEB_TRANSPORT_STREAMS
        .lock()
        .unwrap()
        .retain(|_, stream| stream.info.session_id != session_id);
    notify_transport_event(
        &runtime_state,
        TransportEventKind::WebTransportClosed,
        session_id,
    );
}

fn dispatch_request_to_dart(
    transport_request: TransportRequest,
    runtime_state: &ServerRuntimeState,
) -> Result<(i64, mpsc::UnboundedReceiver<PendingResponseMessage>), Response<Body>> {
    let request_id = NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
    let (response_tx, response_rx) = mpsc::unbounded_channel::<PendingResponseMessage>();
    PENDING_REQUESTS.insert(
        request_id,
        PendingRequest {
            server_id: runtime_state.server_id,
            request: Some(transport_request),
            response_tx,
            runtime_state: runtime_state.clone(),
        },
    );

    if !notify_transport_event(runtime_state, TransportEventKind::RequestReady, request_id) {
        let _ = PENDING_REQUESTS.remove(request_id);
        return Err(response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "text/plain; charset=utf-8",
            "No Dart callback registered".to_string(),
        ));
    }

    Ok((request_id, response_rx))
}

fn send_pending_response_message(
    request_id: i64,
    message: PendingResponseMessage,
    remove: bool,
) -> bool {
    let response_tx = if remove {
        PENDING_REQUESTS
            .remove(request_id)
            .map(|request| request.response_tx)
    } else {
        PENDING_REQUESTS.with(request_id, |request| request.response_tx.clone())
    };
    let Some(response_tx) = response_tx else {
        return false;
    };

    if response_tx.send(message).is_ok() {
        return true;
    }

    if !remove {
        let _ = PENDING_REQUESTS.remove(request_id);
    }
    false
}

fn notify_transport_event(
    runtime_state: &ServerRuntimeState,
    event_kind: TransportEventKind,
    event_id: i64,
) -> bool {
    // No lock: posting to a Dart port is thread safe and harmless after the
    // port closed, and a stopped server refuses new events.
    runtime_state.events.post(event_kind, event_id)
}

fn wants_web_socket_upgrade(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
}

fn append_headers(target: &mut HeaderMap, headers: &[(String, String)]) {
    for (name, value) in headers {
        let Ok(header_name) = HeaderName::try_from(name.as_str()) else {
            continue;
        };
        let Ok(header_value) = HeaderValue::from_str(value) else {
            continue;
        };
        target.append(header_name, header_value);
    }
}

fn response_body_with_headers(
    status: StatusCode,
    content_type: &str,
    headers: &[(String, String)],
    body: Body,
) -> Response<Body> {
    match response_header_map(content_type, headers) {
        Ok(header_map) => {
            let mut response = Response::new(body);
            *response.status_mut() = status;
            *response.headers_mut() = header_map;
            response
        }
        Err(error) => {
            eprintln!("dart_http_server_runtime rejected an invalid response header: {error}");
            let mut response = Response::new(Body::from("Internal Server Error"));
            *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            response
        }
    }
}

/// Builds response headers, replacing (not duplicating) the runtime's
/// Content-Type and any Content-Length when the handler supplies them.
fn response_header_map(
    content_type: &str,
    headers: &[(String, String)],
) -> Result<HeaderMap, String> {
    let mut header_map = HeaderMap::with_capacity(headers.len() + 1);
    let content_type = HeaderValue::from_str(content_type)
        .map_err(|_| format!("invalid Content-Type value {content_type:?}"))?;
    header_map.insert(header::CONTENT_TYPE, content_type);
    for (name, value) in headers {
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| format!("invalid header name {name:?}"))?;
        let header_value = HeaderValue::from_bytes(value.as_bytes())
            .map_err(|_| format!("invalid value for header {name:?}"))?;
        if header_name == header::CONTENT_TYPE || header_name == header::CONTENT_LENGTH {
            header_map.insert(header_name, header_value);
        } else {
            header_map.append(header_name, header_value);
        }
    }
    Ok(header_map)
}

async fn push_web_socket_message(session_id: i64, mut message: WebSocketIncomingMessage) -> bool {
    let budget = {
        let sessions = WEB_SOCKET_SESSIONS.lock().unwrap();
        let Some(session) = sessions.get(&session_id) else {
            return false;
        };
        if !session.accepting_messages {
            return false;
        }
        Arc::clone(&session.budget)
    };
    let Some(permit) = budget.reserve(message.body.len()).await else {
        return false;
    };
    let mut sessions = WEB_SOCKET_SESSIONS.lock().unwrap();
    let Some(session) = sessions.get_mut(&session_id) else {
        return false;
    };
    if !session.accepting_messages {
        return false;
    }
    message.permit = Some(permit);
    session.messages.push_back(message);
    true
}

fn push_web_transport_datagram(
    session_id: i64,
    mut datagram: WebTransportIncomingDatagram,
) -> bool {
    let mut sessions = WEB_TRANSPORT_SESSIONS.lock().unwrap();
    let Some(session) = sessions.get_mut(&session_id) else {
        return false;
    };
    let Some(permit) = session.budget.try_reserve(datagram.body.len()) else {
        return false;
    };
    datagram.permit = Some(permit);
    session.datagrams.push_back(datagram);
    true
}

fn push_web_transport_stream(session_id: i64, mut stream: WebTransportIncomingStream) -> bool {
    let mut sessions = WEB_TRANSPORT_SESSIONS.lock().unwrap();
    let Some(session) = sessions.get_mut(&session_id) else {
        return false;
    };
    if stream.permit.is_none() {
        let Some(permit) = session.budget.try_reserve(stream.body.len()) else {
            return false;
        };
        stream.permit = Some(permit);
    }
    session.streams.push_back(stream);
    true
}

fn register_web_transport_receive_stream(
    session_id: i64,
    kind: WebTransportStreamKind,
    receive: wtransport::stream::RecvStream,
    mut send: Option<wtransport::stream::SendStream>,
    runtime_state: ServerRuntimeState,
    collect_legacy_payload: bool,
    max_pending_messages: usize,
    max_pending_bytes: usize,
) {
    let Some(parent) = reserve_web_transport_stream_slot(session_id) else {
        receive.stop(VarInt::from_u32(REALTIME_OVERLOAD_CODE));
        if let Some(send) = send.as_mut() {
            let _ = send.reset(VarInt::from_u32(REALTIME_OVERLOAD_CODE));
        }
        return;
    };
    let (receive_mode_tx, receive_mode_rx) = watch::channel(0);
    let stream_id = NEXT_WEB_TRANSPORT_STREAM_HANDLE_ID.fetch_add(1, Ordering::Relaxed);
    let protocol_id = receive.id().into_u64() as i64;
    let info = WebTransportStreamInfo {
        session_id,
        stream_id,
        protocol_id,
        kind,
    };
    let (stop_tx, stop_rx) = mpsc::unbounded_channel();
    let send_tx =
        send.map(|send| spawn_web_transport_send_actor(info, send, runtime_state.clone()));
    let send_closed = send_tx.is_none();
    WEB_TRANSPORT_STREAMS.lock().unwrap().insert(
        stream_id,
        WebTransportStreamState {
            info,
            runtime_state: runtime_state.clone(),
            chunks: VecDeque::new(),
            budget: IngressBudget::with_parent(
                max_pending_messages,
                max_pending_bytes,
                parent,
                web_transport_input_budget(session_id),
            ),
            receive_mode_tx,
            terminal: None,
            send_tx,
            stop_tx: Some(stop_tx),
            send_closed,
            receive_closed: false,
        },
    );
    WEB_TRANSPORT_OPENED_STREAMS
        .lock()
        .unwrap()
        .insert(stream_id, info);
    notify_transport_event(
        &runtime_state,
        TransportEventKind::WebTransportPersistentStreamOpened,
        stream_id,
    );
    tokio::spawn(read_web_transport_stream_chunks(
        info,
        receive,
        stop_rx,
        runtime_state,
        collect_legacy_payload,
        max_pending_bytes,
        receive_mode_rx,
    ));
}

async fn open_web_transport_unidirectional_stream(
    connection: WebTransportConnection,
    session_id: i64,
    operation_id: i64,
    runtime_state: ServerRuntimeState,
) {
    let result = async {
        let opening = connection
            .open_uni()
            .await
            .map_err(|error| error.to_string())?;
        opening.await.map_err(|error| error.to_string())
    }
    .await;
    match result {
        Ok(send) => register_opened_web_transport_send_stream(
            session_id,
            operation_id,
            WebTransportStreamKind::OutgoingUnidirectional,
            WebTransportOperationKind::OpenUnidirectional,
            send,
            None,
            runtime_state,
        ),
        Err(error) => complete_web_transport_open_error(
            session_id,
            operation_id,
            WebTransportOperationKind::OpenUnidirectional,
            error,
            &runtime_state,
        ),
    }
}

async fn open_web_transport_bidirectional_stream(
    connection: WebTransportConnection,
    session_id: i64,
    operation_id: i64,
    runtime_state: ServerRuntimeState,
) {
    let result = async {
        let opening = connection
            .open_bi()
            .await
            .map_err(|error| error.to_string())?;
        opening.await.map_err(|error| error.to_string())
    }
    .await;
    match result {
        Ok((send, receive)) => register_opened_web_transport_send_stream(
            session_id,
            operation_id,
            WebTransportStreamKind::OutgoingBidirectional,
            WebTransportOperationKind::OpenBidirectional,
            send,
            Some(receive),
            runtime_state,
        ),
        Err(error) => complete_web_transport_open_error(
            session_id,
            operation_id,
            WebTransportOperationKind::OpenBidirectional,
            error,
            &runtime_state,
        ),
    }
}

fn register_opened_web_transport_send_stream(
    session_id: i64,
    operation_id: i64,
    kind: WebTransportStreamKind,
    operation_kind: WebTransportOperationKind,
    mut send: wtransport::stream::SendStream,
    mut receive: Option<wtransport::stream::RecvStream>,
    runtime_state: ServerRuntimeState,
) {
    let Some(parent) = reserve_web_transport_stream_slot(session_id) else {
        let _ = send.reset(VarInt::from_u32(REALTIME_OVERLOAD_CODE));
        if let Some(receive) = receive.take() {
            receive.stop(VarInt::from_u32(REALTIME_OVERLOAD_CODE));
        }
        complete_web_transport_open_error(
            session_id,
            operation_id,
            operation_kind,
            "WebTransport stream capacity exhausted".to_string(),
            &runtime_state,
        );
        return;
    };
    let (receive_mode_tx, receive_mode_rx) = watch::channel(0);
    let (max_pending_messages, max_pending_bytes) = web_transport_session_limits(session_id);
    let stream_id = NEXT_WEB_TRANSPORT_STREAM_HANDLE_ID.fetch_add(1, Ordering::Relaxed);
    let protocol_id = send.id().into_u64() as i64;
    let info = WebTransportStreamInfo {
        session_id,
        stream_id,
        protocol_id,
        kind,
    };
    let send_tx = spawn_web_transport_send_actor(info, send, runtime_state.clone());
    let (stop_tx, stop_rx) = if receive.is_some() {
        let (tx, rx) = mpsc::unbounded_channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    WEB_TRANSPORT_STREAMS.lock().unwrap().insert(
        stream_id,
        WebTransportStreamState {
            info,
            runtime_state: runtime_state.clone(),
            chunks: VecDeque::new(),
            budget: IngressBudget::with_parent(
                max_pending_messages,
                max_pending_bytes,
                parent,
                web_transport_input_budget(session_id),
            ),
            receive_mode_tx,
            terminal: None,
            send_tx: Some(send_tx),
            stop_tx,
            send_closed: false,
            receive_closed: receive.is_none(),
        },
    );
    push_web_transport_operation(
        WebTransportOperationResult {
            operation_id,
            session_id,
            stream_id,
            protocol_id,
            kind: operation_kind,
            error: None,
        },
        &runtime_state,
    );
    if let (Some(receive), Some(stop_rx)) = (receive, stop_rx) {
        tokio::spawn(read_web_transport_stream_chunks(
            info,
            receive,
            stop_rx,
            runtime_state,
            false,
            max_pending_bytes,
            receive_mode_rx,
        ));
    }
}

fn complete_web_transport_open_error(
    session_id: i64,
    operation_id: i64,
    kind: WebTransportOperationKind,
    error: String,
    runtime_state: &ServerRuntimeState,
) {
    push_web_transport_operation(
        WebTransportOperationResult {
            operation_id,
            session_id,
            stream_id: 0,
            protocol_id: 0,
            kind,
            error: Some(error),
        },
        runtime_state,
    );
}

fn spawn_web_transport_send_actor(
    info: WebTransportStreamInfo,
    mut send: wtransport::stream::SendStream,
    runtime_state: ServerRuntimeState,
) -> mpsc::Sender<WebTransportStreamCommand> {
    let (tx, mut rx) = mpsc::channel(8);
    tokio::spawn(async move {
        while let Some(command) = rx.recv().await {
            let (operation_id, kind, result, terminal) = match command {
                WebTransportStreamCommand::Write { operation_id, body } => (
                    operation_id,
                    WebTransportOperationKind::Write,
                    tokio::time::timeout(runtime_state.stream_stall_timeout, send.write_all(&body))
                        .await
                        .map_err(|_| "WebTransport stream write stalled".to_string())
                        .and_then(|result| result.map_err(|error| error.to_string())),
                    false,
                ),
                WebTransportStreamCommand::Finish { operation_id } => (
                    operation_id,
                    WebTransportOperationKind::Finish,
                    tokio::time::timeout(runtime_state.stream_stall_timeout, send.finish())
                        .await
                        .map_err(|_| "WebTransport stream finish stalled".to_string())
                        .and_then(|result| result.map_err(|error| error.to_string())),
                    true,
                ),
                WebTransportStreamCommand::Reset {
                    operation_id,
                    error_code,
                } => (
                    operation_id,
                    WebTransportOperationKind::Reset,
                    send.reset(VarInt::from_u32(error_code))
                        .map_err(|error| error.to_string()),
                    true,
                ),
            };
            push_web_transport_operation(
                WebTransportOperationResult {
                    operation_id,
                    session_id: info.session_id,
                    stream_id: info.stream_id,
                    protocol_id: info.protocol_id,
                    kind,
                    error: result.err(),
                },
                &runtime_state,
            );
            if terminal {
                if let Some(stream) = WEB_TRANSPORT_STREAMS
                    .lock()
                    .unwrap()
                    .get_mut(&info.stream_id)
                {
                    stream.send_closed = true;
                    stream.send_tx = None;
                }
                remove_web_transport_stream_if_complete(info.stream_id);
                break;
            }
        }
    });
    tx
}

async fn read_web_transport_stream_chunks(
    info: WebTransportStreamInfo,
    mut receive: wtransport::stream::RecvStream,
    mut stop_rx: mpsc::UnboundedReceiver<u32>,
    runtime_state: ServerRuntimeState,
    collect_legacy_payload: bool,
    max_pending_bytes: usize,
    mut receive_mode: watch::Receiver<u8>,
) {
    let mut legacy_payload: Option<Vec<u8>> = None;
    let mut legacy_permit: Option<IngressPermit> = None;
    let mut mode = 0;
    let mut buffer = [0u8; 16 * 1024];
    let budget = {
        let streams = WEB_TRANSPORT_STREAMS.lock().unwrap();
        let Some(stream) = streams.get(&info.stream_id) else {
            return;
        };
        Arc::clone(&stream.budget)
    };
    let terminal = 'read: loop {
        tokio::select! {
            changed = receive_mode.changed(), if mode == 0 => {
                if changed.is_err() { break WebTransportStreamTerminal { error_code: None, error: "receive mode closed".to_string() }; }
                mode = *receive_mode.borrow_and_update();
                if mode == 2 && collect_legacy_payload {
                    legacy_permit = web_transport_input_budget(info.session_id).and_then(|b| b.try_reserve(0));
                    if legacy_permit.is_none() { break WebTransportStreamTerminal { error_code: Some(REALTIME_OVERLOAD_CODE), error: "incoming compatibility stream capacity exhausted".to_string() }; }
                    legacy_payload = Some(Vec::new());
                }
            }
            stop = stop_rx.recv() => {
                let error_code = stop.unwrap_or_default();
                receive.stop(VarInt::from_u32(error_code));
                break WebTransportStreamTerminal { error_code: Some(error_code), error: "receive stopped locally".to_string() };
            }
            result = receive.read(&mut buffer[..max_pending_bytes.min(16 * 1024)]), if mode != 0 => {
                match result {
                    Ok(Some(bytes_read)) => {
                        let body = buffer[..bytes_read].to_vec();
                        if let Some(payload) = legacy_payload.as_mut() {
                            if payload.len().saturating_add(body.len()) > max_pending_bytes || !legacy_permit.as_mut().unwrap().grow(body.len()) {
                                receive.stop(VarInt::from_u32(REALTIME_OVERLOAD_CODE));
                                break WebTransportStreamTerminal {
                                    error_code: Some(REALTIME_OVERLOAD_CODE),
                                    error: "incoming legacy stream exceeded its byte limit".to_string(),
                                };
                            }
                            payload.extend_from_slice(&body);
                        }
                        if mode == 2 { continue; }
                        let permit = tokio::select! {
                            permit = budget.reserve(body.len()) => match permit { Some(permit) => permit, None => break 'read WebTransportStreamTerminal { error_code: None, error: "receive budget closed".to_string() } },
                            stop = stop_rx.recv() => {
                                let code = stop.unwrap_or_default();
                                receive.stop(VarInt::from_u32(code));
                                break 'read WebTransportStreamTerminal { error_code: Some(code), error: "receive stopped locally".to_string() };
                            }
                        };
                        if let Some(stream) = WEB_TRANSPORT_STREAMS.lock().unwrap().get_mut(&info.stream_id) {
                            stream.chunks.push_back(IncomingChunk { body, permit });
                        } else { return; }
                        notify_transport_event(&runtime_state, TransportEventKind::WebTransportStreamChunkReady, info.stream_id);
                    }
                    Ok(None) => break WebTransportStreamTerminal { error_code: None, error: String::new() },
                    Err(error) => {
                        let error_code = match error {
                            wtransport::error::StreamReadError::Reset(code) => Some(code.into_inner() as u32),
                            _ => None,
                        };
                        break WebTransportStreamTerminal { error_code, error: error.to_string() };
                    }
                }
            }
        }
    };
    if terminal.error.is_empty()
        && let Some(body) = legacy_payload
    {
        let accepted = push_web_transport_stream(
            info.session_id,
            WebTransportIncomingStream {
                session_id: info.session_id,
                body,
                permit: legacy_permit.take(),
            },
        );
        if accepted {
            notify_transport_event(
                &runtime_state,
                TransportEventKind::WebTransportStreamReady,
                info.session_id,
            );
        }
    }
    if let Some(stream) = WEB_TRANSPORT_STREAMS
        .lock()
        .unwrap()
        .get_mut(&info.stream_id)
    {
        stream.terminal = Some(terminal);
        stream.stop_tx = None;
        stream.receive_closed = true;
    }
    notify_transport_event(
        &runtime_state,
        TransportEventKind::WebTransportStreamFinished,
        info.stream_id,
    );
}

fn web_transport_input_budget(session_id: i64) -> Option<Arc<IngressBudget>> {
    WEB_TRANSPORT_SESSIONS
        .lock()
        .unwrap()
        .get(&session_id)
        .map(|s| Arc::clone(&s.budget))
}

fn reserve_web_transport_stream_slot(session_id: i64) -> Option<IngressPermit> {
    WEB_TRANSPORT_SESSIONS
        .lock()
        .unwrap()
        .get(&session_id)?
        .stream_slots
        .try_reserve(0)
}

#[unsafe(no_mangle)]
pub extern "C" fn dart_http_server_runtime_web_transport_stream_receive_mode(
    stream_id: i64,
    mode: u8,
) -> bool {
    let streams = WEB_TRANSPORT_STREAMS.lock().unwrap();
    let Some(stream) = streams.get(&stream_id) else {
        return false;
    };
    if mode != 1
        && !(mode == 2
            && matches!(
                stream.info.kind,
                WebTransportStreamKind::IncomingUnidirectional
            ))
    {
        return false;
    }
    let current = *stream.receive_mode_tx.borrow();
    if current != 0 {
        return current == mode;
    }
    stream.receive_mode_tx.send_replace(mode);
    true
}

fn web_transport_session_limits(session_id: i64) -> (usize, usize) {
    WEB_TRANSPORT_SESSIONS
        .lock()
        .unwrap()
        .get(&session_id)
        .map(|session| (session.max_pending_messages, session.max_pending_bytes))
        .unwrap_or((
            DEFAULT_REALTIME_MAX_PENDING_MESSAGES,
            DEFAULT_REALTIME_MAX_PENDING_BYTES,
        ))
}

fn submit_web_transport_session_operation(
    session_id: i64,
    command: impl FnOnce(i64, IngressPermit) -> WebTransportCommand,
) -> i64 {
    let operation_id = NEXT_WEB_TRANSPORT_OPERATION_ID.fetch_add(1, Ordering::Relaxed);
    let sessions = WEB_TRANSPORT_SESSIONS.lock().unwrap();
    let Some(session) = sessions.get(&session_id) else {
        return 0;
    };
    let Some(permit) = session.outgoing_budget.try_reserve(0) else {
        return 0;
    };
    if session
        .command_tx
        .send(command(operation_id, permit))
        .is_err()
    {
        0
    } else {
        operation_id
    }
}

fn submit_web_transport_send_operation(
    stream_id: i64,
    command: impl FnOnce(i64) -> WebTransportStreamCommand,
) -> i64 {
    let operation_id = NEXT_WEB_TRANSPORT_OPERATION_ID.fetch_add(1, Ordering::Relaxed);
    let streams = WEB_TRANSPORT_STREAMS.lock().unwrap();
    let Some(send_tx) = streams
        .get(&stream_id)
        .and_then(|stream| stream.send_tx.as_ref())
    else {
        return 0;
    };
    match send_tx.try_send(command(operation_id)) {
        Ok(()) => operation_id,
        Err(_) => 0,
    }
}

fn push_web_transport_operation(
    operation: WebTransportOperationResult,
    runtime_state: &ServerRuntimeState,
) {
    let operation_id = operation.operation_id;
    WEB_TRANSPORT_OPERATIONS
        .lock()
        .unwrap()
        .insert(operation_id, operation);
    notify_transport_event(
        runtime_state,
        TransportEventKind::WebTransportOperationReady,
        operation_id,
    );
}

fn remove_web_transport_stream_if_complete(stream_id: i64) {
    let mut streams = WEB_TRANSPORT_STREAMS.lock().unwrap();
    let remove = streams.get(&stream_id).is_some_and(|stream| {
        stream.send_closed
            && stream.receive_closed
            && stream.terminal.is_none()
            && stream.chunks.is_empty()
    });
    if remove {
        streams.remove(&stream_id);
    }
}

fn resolve_bind_address(host: &str, port: u16) -> Result<SocketAddr, String> {
    let ip = host
        .parse::<IpAddr>()
        .map_err(|error| format!("Invalid bind host '{host}': {error}"))?;
    Ok(SocketAddr::new(ip, port))
}

fn split_web_transport_path(value: &str) -> (String, Option<&str>) {
    match value.split_once('?') {
        Some((path, query)) => (path.to_string(), Some(query)),
        None => (value.to_string(), None),
    }
}

fn collect_web_transport_headers(headers: HashMap<String, String>) -> HashMap<String, String> {
    headers
        .into_iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value))
        .collect()
}

fn compile_manifest(routes_json: &str) -> Result<CompiledManifest, String> {
    let manifest: RouteManifest =
        serde_json::from_str(routes_json).map_err(|error| error.to_string())?;
    let query_registry = schema_registry_document(manifest.schemas.clone());
    let schemas = compile_schemas(manifest.schemas)?;
    let routes = manifest
        .routes
        .into_iter()
        .map(|route| compile_route(route, &schemas, &query_registry))
        .collect::<Result<Vec<_>, _>>()?;

    Ok(CompiledManifest { routes, schemas })
}

fn compile_body_limit(middlewares_json: &str) -> Result<usize, String> {
    let manifest: MiddlewareManifest =
        serde_json::from_str(middlewares_json).map_err(|e| e.to_string())?;
    let mut limit = 64 * 1024 * 1024;
    for middleware in manifest.middlewares {
        if middleware.name == "bodyLimit" {
            let bytes = middleware
                .configuration
                .get("maxBytes")
                .and_then(|value| value.as_u64())
                .and_then(|value| usize::try_from(value).ok())
                .filter(|value| *value > 0)
                .ok_or("bodyLimit.maxBytes must be a positive integer")?;
            limit = bytes;
        }
    }
    Ok(limit)
}

fn compile_cors_layer(middlewares_json: &str) -> Result<Option<CorsLayer>, String> {
    let manifest: MiddlewareManifest =
        serde_json::from_str(middlewares_json).map_err(|error| error.to_string())?;

    for middleware in manifest.middlewares {
        if middleware.name != "cors" {
            continue;
        }

        let configuration: CorsMiddlewareConfiguration =
            serde_json::from_value(middleware.configuration).map_err(|error| error.to_string())?;
        return Ok(Some(cors_layer(configuration)?));
    }

    Ok(None)
}

fn cors_layer(configuration: CorsMiddlewareConfiguration) -> Result<CorsLayer, String> {
    let mut layer = CorsLayer::new().allow_methods([
        Method::GET,
        Method::POST,
        Method::PUT,
        Method::PATCH,
        Method::DELETE,
        Method::HEAD,
        Method::OPTIONS,
    ]);

    layer = if configuration.allow_origins.is_empty()
        || configuration
            .allow_origins
            .iter()
            .any(|origin| origin == "*")
    {
        layer.allow_origin(Any)
    } else {
        let origins = configuration
            .allow_origins
            .iter()
            .map(|origin| {
                HeaderValue::from_str(origin)
                    .map_err(|error| format!("Invalid CORS origin '{origin}': {error}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        layer.allow_origin(origins)
    };

    layer = if configuration.allow_headers.is_empty()
        || configuration
            .allow_headers
            .iter()
            .any(|header| header == "*")
    {
        layer.allow_headers(Any)
    } else {
        let headers = configuration
            .allow_headers
            .iter()
            .map(|header| {
                HeaderName::try_from(header.as_str())
                    .map_err(|error| format!("Invalid CORS header '{header}': {error}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        layer.allow_headers(headers)
    };

    let exposed = configuration
        .expose_headers
        .iter()
        .map(|header| {
            HeaderName::try_from(header.as_str())
                .map_err(|error| format!("Invalid exposed CORS header '{header}': {error}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    layer = layer.expose_headers(exposed);
    Ok(layer)
}

fn compile_schemas(
    manifest_schemas: HashMap<String, serde_json::Value>,
) -> Result<HashMap<String, jsonschema::Validator>, String> {
    let schema_ids = manifest_schemas.keys().cloned().collect::<Vec<_>>();
    let registry_schema = schema_registry_document(manifest_schemas);
    let registry = jsonschema::Registry::new()
        .add(SCHEMA_REGISTRY_URI, registry_schema)
        .map_err(|error| format!("Invalid schema registry URI: {error}"))?
        .prepare()
        .map_err(|error| format!("Invalid schema registry: {error}"))?;
    let mut schemas = HashMap::with_capacity(schema_ids.len());

    for id in schema_ids {
        let schema = serde_json::json!({
            "$ref": format!("{SCHEMA_REGISTRY_URI}#/components/schemas/{id}"),
        });
        let validator = jsonschema::options()
            .with_registry(&registry)
            .build(&schema)
            .map_err(|error| format!("Invalid schema '{id}': {error}"))?;
        schemas.insert(id, validator);
    }

    Ok(schemas)
}

fn schema_registry_document(manifest_schemas: HashMap<String, serde_json::Value>) -> Value {
    Value::Object(
        [(
            "components".to_string(),
            Value::Object(
                [(
                    "schemas".to_string(),
                    Value::Object(
                        manifest_schemas
                            .into_iter()
                            .map(|(id, schema)| (id, strip_schema_ids(schema)))
                            .collect(),
                    ),
                )]
                .into_iter()
                .collect(),
            ),
        )]
        .into_iter()
        .collect(),
    )
}

fn strip_schema_ids(value: Value) -> Value {
    match value {
        Value::Array(values) => Value::Array(values.into_iter().map(strip_schema_ids).collect()),
        Value::Object(mut object) => {
            object.remove("$id");
            Value::Object(
                object
                    .into_iter()
                    .map(|(key, value)| (key, strip_schema_ids(value)))
                    .collect(),
            )
        }
        value => value,
    }
}

fn compile_route(
    route: RouteManifestEntry,
    schemas: &HashMap<String, jsonschema::Validator>,
    query_registry: &Value,
) -> Result<CompiledRoute, String> {
    if route.max_pending_messages == 0 {
        return Err(format!(
            "Route '{}' maxPendingMessages must be at least 1",
            route.route_id
        ));
    }
    if route.max_pending_bytes == 0 {
        return Err(format!(
            "Route '{}' maxPendingBytes must be at least 1",
            route.route_id
        ));
    }
    ensure_schema_exists(schemas, route.params_schema_id.as_deref())?;
    ensure_schema_exists(schemas, route.query_schema_id.as_deref())?;
    let query_schema = route.query_schema_id.as_ref().map(|id| {
        Arc::new(QuerySchema::compile(
            &query_registry["components"]["schemas"][id],
            query_registry,
        ))
    });
    ensure_schema_exists(schemas, route.headers_schema_id.as_deref())?;
    ensure_schema_exists(
        schemas,
        route
            .request_body
            .as_ref()
            .and_then(|request_body| request_body.schema_id.as_deref()),
    )?;

    let request_body = match route.kind {
        RouteTransportKind::Http => route.request_body.map(|request_body| {
            let mut content_types = vec![request_body.content_type.clone()];
            for content_type in request_body.content_types {
                if !content_types.contains(&content_type) {
                    content_types.push(content_type);
                }
            }
            RequestBodyValidation {
                kind: if request_body.binary {
                    RequestBodyKind::Binary
                } else {
                    body_kind(&request_body.content_type)
                },
                content_types,
                schema_id: request_body.schema_id,
                streaming: request_body.streaming,
                max_bytes: request_body.max_bytes,
            }
        }),
        RouteTransportKind::WebSocket | RouteTransportKind::WebTransport => None,
    };
    Ok(CompiledRoute {
        kind: route.kind,
        route_id: route.route_id,
        method: route.method,
        path_segments: compile_route_segments(route.path_segments),
        params_schema_id: route.params_schema_id,
        query_schema_id: route.query_schema_id,
        query_schema,
        headers_schema_id: route.headers_schema_id,
        request_body,
        max_pending_messages: route.max_pending_messages,
        max_pending_bytes: route.max_pending_bytes,
        keep_alive: WebSocketKeepAlive::from_millis(
            route.keep_alive_interval_ms,
            route.keep_alive_timeout_ms,
        ),
    })
}

const fn default_realtime_max_pending_messages() -> usize {
    DEFAULT_REALTIME_MAX_PENDING_MESSAGES
}

const fn default_realtime_max_pending_bytes() -> usize {
    DEFAULT_REALTIME_MAX_PENDING_BYTES
}

fn compile_route_segments(segments: Vec<RouteSegmentManifest>) -> Vec<CompiledRouteSegment> {
    segments
        .into_iter()
        .map(|segment| {
            if segment.is_wildcard {
                CompiledRouteSegment::Wildcard(segment.value)
            } else if segment.is_parameter {
                CompiledRouteSegment::Parameter(segment.value)
            } else {
                CompiledRouteSegment::Literal(segment.value)
            }
        })
        .collect()
}

fn ensure_schema_exists(
    schemas: &HashMap<String, jsonschema::Validator>,
    schema_id: Option<&str>,
) -> Result<(), String> {
    let Some(schema_id) = schema_id else {
        return Ok(());
    };

    if schemas.contains_key(schema_id) {
        Ok(())
    } else {
        Err(format!("Route references missing schema '{schema_id}'"))
    }
}

fn build_runtime(
    worker_count: usize,
    native_stream_workers: usize,
) -> Result<tokio::runtime::Runtime, std::io::Error> {
    if worker_count == 1 {
        return tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(native_stream_workers + RESERVED_BLOCKING_WORKERS)
            .enable_io()
            .enable_time()
            .build();
    }

    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_count)
        .max_blocking_threads(native_stream_workers + RESERVED_BLOCKING_WORKERS)
        .thread_stack_size(1024 * 1024)
        .enable_io()
        .enable_time()
        .build()
}

impl NativeTransportRequestHandle {
    fn from_transport_request(request: TransportRequest) -> Self {
        let route_id = OwnedBytes::from_vec(request.route_id.into_bytes());
        let path_params = owned_pairs_from_map(request.path_params);
        let path_param_pairs = native_pairs_from_owned(&path_params);
        let query = owned_pairs_from_vec(request.query);
        let query_pairs = native_pairs_from_owned(&query);
        let headers = owned_pairs_from_map(request.headers);
        let header_pairs = native_pairs_from_owned(&headers);
        let body = request.body.map(OwnedBytes::from_vec);
        let body_stream = request.body_stream;

        let native_request = NativeTransportRequest {
            route_id: route_id.as_native(),
            path_param_count: path_param_pairs.len() as isize,
            path_params: boxed_pairs_ptr(&path_param_pairs),
            query_count: query_pairs.len() as isize,
            query: boxed_pairs_ptr(&query_pairs),
            header_count: header_pairs.len() as isize,
            headers: boxed_pairs_ptr(&header_pairs),
            body: body
                .as_ref()
                .map(OwnedBytes::as_native)
                .unwrap_or_else(NativeBytes::empty),
            request_kind: request.request_kind as u8,
            body_kind: request.body_kind as u8,
        };

        Self {
            request: native_request,
            route_id,
            path_params,
            path_param_pairs,
            query,
            query_pairs,
            headers,
            header_pairs,
            body,
            body_stream,
        }
    }
}

impl NativeWebSocketConnectionHandle {
    fn from_connection(connection: WebSocketConnection) -> Self {
        let route_id = OwnedBytes::from_string(connection.route_id);
        let path_params = owned_pairs_from_map(connection.path_params);
        let path_param_pairs = native_pairs_from_owned(&path_params);
        let query = owned_pairs_from_vec(connection.query);
        let query_pairs = native_pairs_from_owned(&query);
        let headers = owned_pairs_from_map(connection.headers);
        let header_pairs = native_pairs_from_owned(&headers);

        let native_connection = NativeWebSocketConnection {
            session_id: connection.session_id,
            request_id: connection.request_id,
            route_id: route_id.as_native(),
            path_param_count: path_param_pairs.len() as isize,
            path_params: boxed_pairs_ptr(&path_param_pairs),
            query_count: query_pairs.len() as isize,
            query: boxed_pairs_ptr(&query_pairs),
            header_count: header_pairs.len() as isize,
            headers: boxed_pairs_ptr(&header_pairs),
        };

        Self {
            connection: native_connection,
            route_id,
            path_params,
            path_param_pairs,
            query,
            query_pairs,
            headers,
            header_pairs,
        }
    }
}

impl NativeWebSocketMessageHandle {
    fn from_message(message: WebSocketIncomingMessage) -> Self {
        let body = OwnedBytes::from_vec(message.body);
        let native_message = NativeWebSocketMessage {
            session_id: message.session_id,
            kind: message.kind as u8,
            body: body.as_native(),
        };

        Self {
            message: native_message,
            body,
            _permit: message.permit,
        }
    }
}

impl NativeWebTransportConnectionHandle {
    fn from_connection(connection: WebTransportConnectionInfo) -> Self {
        let route_id = OwnedBytes::from_string(connection.route_id);
        let path_params = owned_pairs_from_map(connection.path_params);
        let path_param_pairs = native_pairs_from_owned(&path_params);
        let query = owned_pairs_from_vec(connection.query);
        let query_pairs = native_pairs_from_owned(&query);
        let headers = owned_pairs_from_map(connection.headers);
        let header_pairs = native_pairs_from_owned(&headers);

        let native_connection = NativeWebTransportConnection {
            session_id: connection.session_id,
            request_id: connection.request_id,
            route_id: route_id.as_native(),
            path_param_count: path_param_pairs.len() as isize,
            path_params: boxed_pairs_ptr(&path_param_pairs),
            query_count: query_pairs.len() as isize,
            query: boxed_pairs_ptr(&query_pairs),
            header_count: header_pairs.len() as isize,
            headers: boxed_pairs_ptr(&header_pairs),
        };

        Self {
            connection: native_connection,
            route_id,
            path_params,
            path_param_pairs,
            query,
            query_pairs,
            headers,
            header_pairs,
        }
    }
}

impl NativeWebTransportDatagramHandle {
    fn from_datagram(datagram: WebTransportIncomingDatagram) -> Self {
        let body = OwnedBytes::from_vec(datagram.body);
        let native_datagram = NativeWebTransportDatagram {
            session_id: datagram.session_id,
            body: body.as_native(),
        };

        Self {
            datagram: native_datagram,
            body,
            _permit: datagram.permit,
        }
    }
}

impl NativeWebTransportStreamHandle {
    fn from_stream(stream: WebTransportIncomingStream) -> Self {
        let body = OwnedBytes::from_vec(stream.body);
        let native_stream = NativeWebTransportStream {
            session_id: stream.session_id,
            body: body.as_native(),
        };

        Self {
            stream: native_stream,
            body,
            _permit: stream.permit,
        }
    }
}

impl NativeWebTransportStreamChunkHandle {
    fn new(stream_id: i64, payload: IncomingChunk) -> Self {
        let body = OwnedBytes::from_vec(payload.body);
        let chunk = NativeWebTransportStreamChunk {
            stream_id,
            body: body.as_native(),
        };
        Self {
            chunk,
            body,
            _permit: Some(payload.permit),
        }
    }
}

impl NativeWebTransportStreamTerminalHandle {
    fn new(stream_id: i64, terminal: WebTransportStreamTerminal) -> Self {
        let error = OwnedBytes::from_vec(terminal.error.into_bytes());
        let native_terminal = NativeWebTransportStreamTerminal {
            stream_id,
            error_code: terminal.error_code.map(i64::from).unwrap_or(-1),
            error: error.as_native(),
        };
        Self {
            terminal: native_terminal,
            error,
        }
    }
}

impl NativeWebTransportOperationHandle {
    fn new(operation: WebTransportOperationResult) -> Self {
        let error = OwnedBytes::from_vec(operation.error.clone().unwrap_or_default().into_bytes());
        let native_operation = NativeWebTransportOperation {
            operation_id: operation.operation_id,
            session_id: operation.session_id,
            stream_id: operation.stream_id,
            protocol_id: operation.protocol_id,
            kind: operation.kind as u8,
            succeeded: operation.error.is_none(),
            error: error.as_native(),
        };
        Self {
            operation: native_operation,
            error,
        }
    }
}

impl OwnedMultipartField {
    fn new(name: String, value: String) -> Self {
        Self {
            name: OwnedBytes::from_string(name),
            value: OwnedBytes::from_string(value),
        }
    }

    fn as_native(&self) -> NativeMultipartField {
        NativeMultipartField {
            name: self.name.as_native(),
            value: self.value.as_native(),
        }
    }
}

impl OwnedMultipartFile {
    fn new(
        field_name: String,
        filename: Option<String>,
        content_type: Option<String>,
        body_ptr: *const u8,
        body_start: usize,
        body_len: usize,
    ) -> Self {
        let body = if body_len == 0 {
            NativeBytes::empty()
        } else {
            NativeBytes {
                ptr: unsafe { body_ptr.add(body_start) },
                len: body_len as isize,
            }
        };

        Self {
            field_name: OwnedBytes::from_string(field_name),
            filename: filename.map(OwnedBytes::from_string),
            content_type: content_type.map(OwnedBytes::from_string),
            body,
        }
    }

    fn as_native(&self) -> NativeMultipartFile {
        NativeMultipartFile {
            field_name: self.field_name.as_native(),
            filename: self
                .filename
                .as_ref()
                .map(OwnedBytes::as_native)
                .unwrap_or_else(NativeBytes::empty),
            content_type: self
                .content_type
                .as_ref()
                .map(OwnedBytes::as_native)
                .unwrap_or_else(NativeBytes::empty),
            body: self.body,
        }
    }
}

impl NativeMultipartFormHandle {
    fn from_parsed_form(form: ParsedMultipartForm, body_ptr: *const u8) -> Self {
        let fields = form
            .fields
            .into_iter()
            .map(|field| OwnedMultipartField::new(field.name, field.value))
            .collect::<Vec<_>>();
        let field_storage = fields
            .iter()
            .map(OwnedMultipartField::as_native)
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let files = form
            .files
            .into_iter()
            .map(|file| {
                OwnedMultipartFile::new(
                    file.field_name,
                    file.filename,
                    file.content_type,
                    body_ptr,
                    file.body_start,
                    file.body_len,
                )
            })
            .collect::<Vec<_>>();
        let file_storage = files
            .iter()
            .map(OwnedMultipartFile::as_native)
            .collect::<Vec<_>>()
            .into_boxed_slice();

        let native_form = NativeMultipartForm {
            field_count: field_storage.len() as isize,
            fields: boxed_ptr(&field_storage),
            file_count: file_storage.len() as isize,
            files: boxed_ptr(&file_storage),
        };

        Self {
            form: native_form,
            fields,
            field_storage,
            files,
            file_storage,
        }
    }
}

/// Why no route answers a request.
enum RouteMiss {
    MethodNotAllowed { allow: String },
    NotFound,
}

/// Resolves a request to a route, answering HEAD from the GET route when no
/// HEAD route exists and telling a wrong method apart from an unknown path.
///
/// The returned method is the route's own, which is GET when HEAD falls back.
fn lookup_route(
    runtime_state: &ServerRuntimeState,
    method: &str,
    path: &str,
    requested_kind: RouteTransportKind,
) -> Result<NativeRouteMatch, RouteMiss> {
    if let Some(route_match) = match_route(runtime_state, method, path, requested_kind) {
        return Ok(route_match);
    }
    if method == "HEAD"
        && let Some(route_match) = match_route(runtime_state, "GET", path, requested_kind)
    {
        return Ok(route_match);
    }

    let request_segments = path_segments(path);
    let mut allowed: Vec<&'static str> = Vec::new();
    for route in runtime_state.routes.iter() {
        if route_kind_matches(route.kind, requested_kind)
            && match_route_path(route, &request_segments).is_some()
            && !allowed.contains(&route.method.as_str())
        {
            allowed.push(route.method.as_str());
        }
    }
    if allowed.is_empty() {
        return Err(RouteMiss::NotFound);
    }
    if allowed.contains(&"GET") && !allowed.contains(&"HEAD") {
        allowed.push("HEAD");
    }
    Err(RouteMiss::MethodNotAllowed {
        allow: allowed.join(", "),
    })
}

fn match_route(
    runtime_state: &ServerRuntimeState,
    method: &str,
    path: &str,
    requested_kind: RouteTransportKind,
) -> Option<NativeRouteMatch> {
    let request_segments = path_segments(path);

    for route in runtime_state.routes.iter() {
        if !route_kind_matches(route.kind, requested_kind) {
            continue;
        }
        if route.method.as_str() != method {
            continue;
        }
        let Some(path_params) = match_route_path(route, &request_segments) else {
            continue;
        };

        return Some(NativeRouteMatch {
            kind: route.kind,
            route_id: route.route_id.clone(),
            path_params,
            params_schema_id: route.params_schema_id.clone(),
            query_schema_id: route.query_schema_id.clone(),
            query_schema: route.query_schema.clone(),
            headers_schema_id: route.headers_schema_id.clone(),
            request_body: route.request_body.clone(),
            max_pending_messages: route.max_pending_messages,
            max_pending_bytes: route.max_pending_bytes,
            keep_alive: route.keep_alive,
        });
    }

    None
}

/// Matches [route]'s path pattern and returns its path parameters.
fn match_route_path(
    route: &CompiledRoute,
    request_segments: &[&str],
) -> Option<HashMap<String, String>> {
    if !route_segment_count_matches(&route.path_segments, request_segments.len()) {
        return None;
    }

    let mut path_params = HashMap::new();
    for (index, route_segment) in route.path_segments.iter().enumerate() {
        match route_segment {
            CompiledRouteSegment::Literal(literal)
                if request_segments.get(index) == Some(&literal.as_str()) => {}
            CompiledRouteSegment::Literal(_) => return None,
            CompiledRouteSegment::Parameter(name) => {
                let request_segment = request_segments.get(index)?;
                path_params.insert(name.clone(), (*request_segment).to_string());
            }
            CompiledRouteSegment::Wildcard(name) => {
                path_params.insert(name.clone(), request_segments[index..].join("/"));
                break;
            }
        }
    }
    Some(path_params)
}

fn route_segment_count_matches(
    route_segments: &[CompiledRouteSegment],
    request_segment_count: usize,
) -> bool {
    match route_segments.last() {
        Some(CompiledRouteSegment::Wildcard(_)) => {
            request_segment_count >= route_segments.len() - 1
        }
        _ => route_segments.len() == request_segment_count,
    }
}

fn route_kind_matches(route_kind: RouteTransportKind, requested_kind: RouteTransportKind) -> bool {
    match requested_kind {
        RouteTransportKind::Http => route_kind == RouteTransportKind::Http,
        RouteTransportKind::WebSocket => route_kind == RouteTransportKind::WebSocket,
        RouteTransportKind::WebTransport => route_kind == RouteTransportKind::WebTransport,
    }
}

fn validate_and_read_body(
    headers: &HeaderMap,
    body: Bytes,
    request_body: Option<&RequestBodyValidation>,
) -> Result<ValidatedBody, Response<Body>> {
    if body.is_empty() {
        return Ok(ValidatedBody::none());
    }

    if let Some(request_body) = request_body {
        let actual_content_type = headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok());

        if !request_body.accepts(actual_content_type) {
            return Err(request_body.unsupported_media_type());
        }

        return match request_body.kind {
            RequestBodyKind::Binary => Ok(ValidatedBody {
                bytes: Some(body.to_vec()),
                kind: NativeBodyKind::Binary,
                json: None,
            }),
            RequestBodyKind::Json => parse_json_body(body),
            RequestBodyKind::Multipart => Ok(ValidatedBody {
                bytes: Some(body.to_vec()),
                kind: NativeBodyKind::Multipart,
                json: None,
            }),
            RequestBodyKind::Text | RequestBodyKind::Other => {
                parse_utf8_body(body, NativeBodyKind::Text)
            }
        };
    }

    parse_utf8_body(body, NativeBodyKind::Text)
}

fn parse_json_body(body: Bytes) -> Result<ValidatedBody, Response<Body>> {
    match serde_json::from_slice::<serde_json::Value>(body.as_ref()) {
        Ok(json) => Ok(ValidatedBody {
            bytes: Some(body.to_vec()),
            kind: NativeBodyKind::Json,
            json: Some(json),
        }),
        Err(_) => Err(response(
            StatusCode::BAD_REQUEST,
            "text/plain; charset=utf-8",
            "Invalid JSON body".to_string(),
        )),
    }
}

fn parse_utf8_body(body: Bytes, kind: NativeBodyKind) -> Result<ValidatedBody, Response<Body>> {
    match std::str::from_utf8(body.as_ref()) {
        Ok(_) => Ok(ValidatedBody {
            bytes: Some(body.to_vec()),
            kind,
            json: None,
        }),
        Err(_) => Err(response(
            StatusCode::BAD_REQUEST,
            "text/plain; charset=utf-8",
            "Request body must be valid UTF-8".to_string(),
        )),
    }
}

impl ValidatedBody {
    fn none() -> Self {
        Self {
            bytes: None,
            kind: NativeBodyKind::None,
            json: None,
        }
    }
}

fn validate_query_map(
    values: &HashMap<String, String>,
    schema_id: Option<&str>,
    query_schema: Option<&QuerySchema>,
    runtime_state: &ServerRuntimeState,
) -> Result<(), Response<Body>> {
    let Some(schema_id) = schema_id else {
        return Ok(());
    };
    let instance = query_schema
        .expect("Query schemas are compiled with their route")
        .convert(values);
    validate_schema_value(schema_id, &instance, "Query parameters", runtime_state)
}

fn validate_string_map(
    values: &HashMap<String, String>,
    schema_id: Option<&str>,
    label: &str,
    runtime_state: &ServerRuntimeState,
) -> Result<(), Response<Body>> {
    let Some(schema_id) = schema_id else {
        return Ok(());
    };

    let instance = serde_json::Value::Object(
        values
            .iter()
            .map(|(key, value)| (key.clone(), serde_json::Value::String(value.clone())))
            .collect(),
    );
    validate_schema_value(schema_id, &instance, label, runtime_state)
}

fn validate_request_body(
    body: &ValidatedBody,
    request_body: &RequestBodyValidation,
    runtime_state: &ServerRuntimeState,
) -> Result<(), Response<Body>> {
    // JSON Schema cannot validate an opaque binary payload as JSON text.
    if matches!(body.kind, NativeBodyKind::Binary) {
        return Ok(());
    }
    let Some(schema_id) = request_body.schema_id.as_deref() else {
        return Ok(());
    };
    let instance = match body.kind {
        NativeBodyKind::Json => body
            .json
            .as_ref()
            .cloned()
            .unwrap_or(serde_json::Value::Null),
        NativeBodyKind::Text => match body.bytes.as_ref() {
            Some(bytes) => {
                serde_json::Value::String(String::from_utf8_lossy(bytes.as_slice()).into_owned())
            }
            None => serde_json::Value::Null,
        },
        NativeBodyKind::Multipart | NativeBodyKind::None | NativeBodyKind::Binary => {
            serde_json::Value::Null
        }
    };

    validate_schema_value(schema_id, &instance, "Request body", runtime_state)
}

fn validate_schema_value(
    schema_id: &str,
    instance: &serde_json::Value,
    label: &str,
    runtime_state: &ServerRuntimeState,
) -> Result<(), Response<Body>> {
    let Some(validator) = runtime_state.schemas.get(schema_id) else {
        return Err(response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "text/plain; charset=utf-8",
            format!("Missing compiled schema '{schema_id}'"),
        ));
    };

    if validator.is_valid(instance) {
        return Ok(());
    }

    let detail = validator
        .iter_errors(instance)
        .next()
        .map(|error| error.to_string())
        .unwrap_or_else(|| "Unknown schema validation error".to_string());
    Err(response(
        StatusCode::UNPROCESSABLE_ENTITY,
        "text/plain; charset=utf-8",
        format!("{label} validation failed: {detail}"),
    ))
}

fn response(status: StatusCode, content_type: &str, body: String) -> Response<Body> {
    response_with_headers(status, content_type, &[], body)
}

fn response_with_headers(
    status: StatusCode,
    content_type: &str,
    headers: &[(String, String)],
    body: String,
) -> Response<Body> {
    response_body_with_headers(status, content_type, headers, Body::from(body))
}

fn path_segments(path: &str) -> Vec<&str> {
    if path == "/" {
        return Vec::new();
    }

    path.split('/')
        .filter(|segment| !segment.is_empty())
        .collect()
}

fn body_kind(content_type: &str) -> RequestBodyKind {
    match content_type_essence(content_type) {
        "application/json" => RequestBodyKind::Json,
        "multipart/form-data" => RequestBodyKind::Multipart,
        "text/plain" => RequestBodyKind::Text,
        _ => RequestBodyKind::Other,
    }
}

/// Whether [actual] matches one of [accepted], which may hold exact types or
/// the media ranges `type/*` and `*/*`. A request without a content type
/// matches nothing.
fn content_type_matches(actual: Option<&str>, accepted: &[String]) -> bool {
    let Some(actual) = actual else {
        return false;
    };
    let actual = content_type_essence(actual);
    let Some((actual_type, actual_subtype)) = actual.split_once('/') else {
        return false;
    };
    if actual_type.is_empty() || actual_subtype.is_empty() {
        return false;
    }
    accepted.iter().any(|pattern| {
        let pattern = content_type_essence(pattern);
        match pattern.split_once('/') {
            Some(("*", "*")) => true,
            Some((pattern_type, "*")) => pattern_type.eq_ignore_ascii_case(actual_type),
            _ => pattern.eq_ignore_ascii_case(actual),
        }
    })
}

fn content_type_essence(value: &str) -> &str {
    value.split(';').next().unwrap_or_default().trim()
}

fn parse_query(query: Option<&str>) -> QueryPairs {
    let mut result = Vec::new();
    if let Some(query) = query {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            result.push((decode_query_component(key), decode_query_component(value)));
        }
    }
    result
}

/// Single-valued query view used for schema validation; the last repeated
/// value wins, matching the single-valued Dart query map.
fn query_map(query: &[(String, String)]) -> HashMap<String, String> {
    let mut result = HashMap::with_capacity(query.len());
    for (key, value) in query {
        result.insert(key.clone(), value.clone());
    }
    result
}

fn owned_pairs_from_vec(values: QueryPairs) -> Vec<OwnedPair> {
    values.into_iter().map(OwnedPair::from).collect()
}

fn decode_query_component(value: &str) -> String {
    let mut decoded = Vec::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                if let (Some(high), Some(low)) =
                    (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
                {
                    decoded.push((high << 4) | low);
                    index += 3;
                } else {
                    decoded.push(bytes[index]);
                    index += 1;
                }
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Collects request headers into one value per name.
///
/// Repeated fields are joined as RFC 9110 allows (`, `), except `Cookie`,
/// which RFC 6265 joins with `; `. Values that are not visible ASCII are kept:
/// valid UTF-8 is decoded as such and anything else as ISO-8859-1.
fn collect_headers(headers: &HeaderMap) -> HashMap<String, String> {
    let mut result = HashMap::with_capacity(headers.keys_len());
    for name in headers.keys() {
        let separator = if name == header::COOKIE { "; " } else { ", " };
        let mut joined = String::new();
        for (index, value) in headers.get_all(name).iter().enumerate() {
            if index > 0 {
                joined.push_str(separator);
            }
            push_header_value(&mut joined, value);
        }
        result.insert(name.as_str().to_string(), joined);
    }
    result
}

fn push_header_value(target: &mut String, value: &HeaderValue) {
    match std::str::from_utf8(value.as_bytes()) {
        Ok(text) => target.push_str(text),
        Err(_) => target.extend(value.as_bytes().iter().map(|&byte| char::from(byte))),
    }
}

fn boxed_ptr<T>(values: &[T]) -> *const T {
    if values.is_empty() {
        std::ptr::null()
    } else {
        values.as_ptr()
    }
}

fn set_last_error(message: impl Into<String>) {
    *LAST_ERROR.lock().unwrap() = Some(message.into());
}

fn clear_last_error() {
    *LAST_ERROR.lock().unwrap() = None;
}

fn parse_multipart_boundary(content_type: &str) -> Result<String, String> {
    if !content_type_essence(content_type).eq_ignore_ascii_case("multipart/form-data") {
        return Err("Expected multipart/form-data request.".to_string());
    }

    for parameter in content_type.split(';').skip(1) {
        let Some((name, value)) = parameter.trim().split_once('=') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("boundary") {
            continue;
        }

        let boundary = trim_header_parameter(value.trim());
        if boundary.is_empty() {
            return Err("Multipart boundary must not be empty.".to_string());
        }
        return Ok(boundary.to_string());
    }

    Err("Missing multipart boundary.".to_string())
}

fn parse_multipart_form(body: &[u8], boundary: &str) -> Result<ParsedMultipartForm, String> {
    let boundary_marker = format!("--{boundary}").into_bytes();
    let part_delimiter = format!("\r\n--{boundary}").into_bytes();
    let mut cursor = 0;
    let mut fields = Vec::new();
    let mut files = Vec::new();

    if !body.starts_with(&boundary_marker) {
        return Err("Multipart body does not start with the declared boundary.".to_string());
    }

    loop {
        cursor += boundary_marker.len();

        if body.get(cursor..cursor + 2) == Some(b"--") {
            cursor += 2;
            if body.get(cursor..cursor + 2) == Some(b"\r\n") {
                cursor += 2;
            }
            if cursor != body.len() {
                return Err("Unexpected bytes after the closing multipart boundary.".to_string());
            }
            return Ok(ParsedMultipartForm { fields, files });
        }

        if body.get(cursor..cursor + 2) != Some(b"\r\n") {
            return Err("Invalid multipart boundary separator.".to_string());
        }
        cursor += 2;

        let Some(headers_end) = find_bytes(body, cursor, b"\r\n\r\n") else {
            return Err("Multipart part is missing a header terminator.".to_string());
        };
        let part_headers = parse_part_headers(&body[cursor..headers_end])?;
        cursor = headers_end + 4;

        let Some(content_disposition) = part_headers.get("content-disposition") else {
            return Err("Multipart part is missing Content-Disposition.".to_string());
        };
        let disposition = parse_content_disposition(content_disposition)?;

        let Some(part_end) = find_bytes(body, cursor, &part_delimiter) else {
            return Err("Multipart part is missing a closing boundary.".to_string());
        };
        let part_body = &body[cursor..part_end];

        if disposition.filename.is_some() {
            files.push(ParsedMultipartFile {
                field_name: disposition.name,
                filename: disposition.filename,
                content_type: part_headers.get("content-type").cloned(),
                body_start: cursor,
                body_len: part_body.len(),
            });
        } else {
            let value = std::str::from_utf8(part_body)
                .map_err(|_| {
                    format!(
                        "Multipart field '{}' must be valid UTF-8.",
                        disposition.name
                    )
                })?
                .to_string();
            fields.push(ParsedMultipartField {
                name: disposition.name,
                value,
            });
        }

        cursor = part_end + 2;
        if !body[cursor..].starts_with(&boundary_marker) {
            return Err("Multipart parser lost boundary alignment.".to_string());
        }
    }
}

fn parse_part_headers(header_block: &[u8]) -> Result<HashMap<String, String>, String> {
    let header_text = std::str::from_utf8(header_block)
        .map_err(|_| "Multipart part headers must be valid UTF-8.".to_string())?;
    let mut headers = HashMap::new();

    for line in header_text.split("\r\n") {
        if line.is_empty() {
            continue;
        }

        let Some((name, value)) = line.split_once(':') else {
            return Err(format!("Invalid multipart header line '{line}'."));
        };
        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
    }

    Ok(headers)
}

fn parse_content_disposition(value: &str) -> Result<ParsedContentDisposition, String> {
    let mut parts = value.split(';');
    let Some(kind) = parts.next() else {
        return Err("Empty Content-Disposition header.".to_string());
    };
    if !kind.trim().eq_ignore_ascii_case("form-data") {
        return Err("Multipart Content-Disposition must be form-data.".to_string());
    }

    let mut name = None;
    let mut filename = None;

    for part in parts {
        let Some((parameter_name, parameter_value)) = part.trim().split_once('=') else {
            continue;
        };
        let decoded_value = trim_header_parameter(parameter_value.trim()).to_string();
        if parameter_name.trim().eq_ignore_ascii_case("name") {
            name = Some(decoded_value);
            continue;
        }
        if parameter_name.trim().eq_ignore_ascii_case("filename")
            || parameter_name.trim().eq_ignore_ascii_case("filename*")
        {
            filename = Some(decoded_value);
        }
    }

    let Some(name) = name else {
        return Err("Multipart part is missing a field name.".to_string());
    };

    Ok(ParsedContentDisposition { name, filename })
}

fn trim_header_parameter(value: &str) -> &str {
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

fn find_bytes(haystack: &[u8], start: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || start > haystack.len() || haystack.len() - start < needle.len() {
        return None;
    }

    haystack[start..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| start + offset)
}

unsafe fn read_c_string(value: *const c_char) -> Option<String> {
    if value.is_null() {
        return None;
    }

    unsafe { CStr::from_ptr(value) }
        .to_str()
        .ok()
        .map(ToOwned::to_owned)
}

unsafe fn read_optional_c_string(value: *const c_char) -> Option<String> {
    if value.is_null() {
        return None;
    }

    unsafe { read_c_string(value) }
}

/// Route-level WebSocket keepalive: ping every `interval`, give up when no
/// frame arrives within `timeout` of a ping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WebSocketKeepAlive {
    interval: Duration,
    timeout: Duration,
}

impl WebSocketKeepAlive {
    fn from_millis(interval_ms: Option<u64>, timeout_ms: Option<u64>) -> Option<Self> {
        match (interval_ms, timeout_ms) {
            (Some(interval), Some(timeout)) if interval > 0 && timeout > 0 => Some(Self {
                interval: Duration::from_millis(interval),
                timeout: Duration::from_millis(timeout),
            }),
            _ => None,
        }
    }
}

enum KeepAliveDue {
    Ping,
    Dead,
}

enum OutgoingWebSocketEvent {
    Command(Option<WebSocketWrite>),
    KeepAlive(KeepAliveDue),
}

/// Schedules pings and detects a silent peer. `activity` counts received
/// frames; a ping is answered when the count moved before its deadline.
struct KeepAliveState {
    config: WebSocketKeepAlive,
    activity: Arc<AtomicU64>,
    next_ping: tokio::time::Instant,
    pending: Option<(tokio::time::Instant, u64)>,
}

impl KeepAliveState {
    fn new(config: WebSocketKeepAlive, activity: Arc<AtomicU64>) -> Self {
        Self {
            config,
            activity,
            next_ping: tokio::time::Instant::now() + config.interval,
            pending: None,
        }
    }

    /// Waits for the next ping or for a missed deadline. Cancel-safe: state
    /// changes only after a timer completes.
    async fn next(&mut self) -> KeepAliveDue {
        loop {
            if let Some((deadline, seen)) = self.pending
                && deadline <= self.next_ping
            {
                tokio::time::sleep_until(deadline).await;
                if self.activity.load(Ordering::Relaxed) == seen {
                    return KeepAliveDue::Dead;
                }
                self.pending = None;
                continue;
            }
            tokio::time::sleep_until(self.next_ping).await;
            self.next_ping = tokio::time::Instant::now() + self.config.interval;
            if self.pending.is_none() {
                return KeepAliveDue::Ping;
            }
        }
    }

    fn ping_sent(&mut self) {
        self.pending = Some((
            tokio::time::Instant::now() + self.config.timeout,
            self.activity.load(Ordering::Relaxed),
        ));
    }
}

async fn next_keep_alive(state: &mut Option<KeepAliveState>) -> KeepAliveDue {
    match state {
        Some(state) => state.next().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use native_exchange_rust::abi::{
        NEX_ABI_VERSION, NEX_CAPABILITY_CONCURRENT_CANCEL, NEX_STREAM_READ_CHUNK,
        NEX_STREAM_READ_DONE, NexBuffer, NexUtf8View,
    };
    use serde_json::json;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    fn test_runtime_state() -> ServerRuntimeState {
        ServerRuntimeState {
            server_id: 0,
            routes: Arc::new(Vec::new()),
            schemas: Arc::new(HashMap::new()),
            events: Arc::new(ServerEvents::new(0)),
            native_stream_slots: Arc::new(Semaphore::new(1)),
            stream_stall_timeout: Duration::from_secs(1),
            body_limit: 1024,
            web_socket_max_pending_messages: 2,
            web_socket_max_pending_bytes: 1024,
            web_socket_write_stall_timeout: Duration::from_secs(1),
        }
    }

    #[test]
    fn transport_events_pack_kind_and_signed_id_into_one_integer() {
        for id in [1_i64, 42, -42, (1 << 57) - 1, -(1 << 57)] {
            let packed = encode_transport_event(TransportEventKind::BinaryStreamCredit, id);
            assert_eq!(packed & 0x1f, TransportEventKind::BinaryStreamCredit as i64);
            assert_eq!(packed >> TRANSPORT_EVENT_KIND_BITS, id);
        }
    }

    #[test]
    fn stopped_servers_refuse_events_without_a_lock() {
        let events = ServerEvents::new(0);
        assert!(!events.post(TransportEventKind::RequestReady, 1));
        events.stop();
        assert!(events.stopped.load(Ordering::Acquire));
        assert!(!events.post(TransportEventKind::RequestReady, 1));
    }

    #[test]
    fn pending_requests_shard_by_id_and_drain_per_server() {
        let requests = PendingRequests::new();
        let mut receivers = Vec::new();
        for request_id in 1..=200_i64 {
            let (response_tx, response_rx) = mpsc::unbounded_channel();
            receivers.push(response_rx);
            requests.insert(
                request_id,
                PendingRequest {
                    server_id: request_id % 2,
                    request: None,
                    response_tx,
                    runtime_state: test_runtime_state(),
                },
            );
        }
        assert_eq!(requests.with(7, |request| request.server_id), Some(1));
        assert!(requests.remove(7).is_some());
        assert!(requests.remove(7).is_none());
        let drained = requests.drain_server(1);
        assert_eq!(drained.len(), 99);
        assert!(drained.iter().all(|request| request.server_id == 1));
        assert_eq!(requests.drain_server(0).len(), 100);
        assert!(requests.with(8, |_| ()).is_none());
    }

    #[test]
    fn invalid_response_header_yields_internal_server_error() {
        let response = response_with_headers(
            StatusCode::OK,
            "text/plain",
            &[("x-bad".to_string(), "line\r\nbreak".to_string())],
            "body".to_string(),
        );
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let response = response_with_headers(
            StatusCode::OK,
            "text/plain",
            &[("bad header".to_string(), "value".to_string())],
            "body".to_string(),
        );
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn user_content_headers_replace_runtime_defaults() {
        let response = response_body_with_headers(
            StatusCode::CREATED,
            "application/json",
            &[
                (
                    "Content-Type".to_string(),
                    "application/problem+json".to_string(),
                ),
                ("content-length".to_string(), "4".to_string()),
                ("x-multi".to_string(), "a".to_string()),
                ("x-multi".to_string(), "b".to_string()),
            ],
            Body::from("body"),
        );
        assert_eq!(response.status(), StatusCode::CREATED);
        let headers = response.headers();
        assert_eq!(
            headers
                .get_all(header::CONTENT_TYPE)
                .iter()
                .collect::<Vec<_>>(),
            vec!["application/problem+json"]
        );
        assert_eq!(headers.get_all(header::CONTENT_LENGTH).iter().count(), 1);
        assert_eq!(headers.get_all("x-multi").iter().count(), 2);
    }

    #[test]
    fn stream_capacity_follows_outstanding_chunk_ownership() {
        let slots = IngressBudget::new(1, 0);
        let budget = IngressBudget::with_parent(1, 4, slots.try_reserve(0).unwrap(), None);
        let chunk = budget.try_reserve(4).unwrap();
        drop(budget);
        assert!(slots.try_reserve(0).is_none());
        drop(chunk);
        assert!(slots.try_reserve(0).is_some());
    }

    #[tokio::test]
    async fn web_transport_receive_modes_bound_chunks_and_preserve_compatibility_payloads() {
        for mode in [1, 2] {
            let identity = wtransport::Identity::self_signed(["localhost", "127.0.0.1"]).unwrap();
            let hash = identity.certificate_chain().as_slice()[0].hash();
            let server = wtransport::Endpoint::server(
                wtransport::ServerConfig::builder()
                    .with_bind_address(SocketAddr::from(([127, 0, 0, 1], 0)))
                    .with_identity(identity)
                    .build(),
            )
            .unwrap();
            let client = wtransport::Endpoint::client(
                wtransport::ClientConfig::builder()
                    .with_bind_default()
                    .with_server_certificate_hashes([hash])
                    .build(),
            )
            .unwrap();
            let url = format!("https://127.0.0.1:{}", server.local_addr().unwrap().port());
            let (accepted, connected) = tokio::join!(
                async { server.accept().await.await.unwrap().accept().await.unwrap() },
                client.connect(&url)
            );
            let connected = connected.unwrap();
            let sender = tokio::spawn(async move {
                let mut stream = connected.open_uni().await.unwrap().await.unwrap();
                stream.write_all(&vec![42; 128 * 1024]).await.unwrap();
                stream.finish().await.unwrap();
                connected
            });
            let receive = accepted.accept_uni().await.unwrap();
            let session_id = NEXT_WEB_TRANSPORT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
            let (command_tx, _commands) = mpsc::unbounded_channel();
            WEB_TRANSPORT_SESSIONS.lock().unwrap().insert(
                session_id,
                WebTransportSessionState {
                    server_id: 0,
                    connection: None,
                    datagrams: VecDeque::new(),
                    streams: VecDeque::new(),
                    budget: IngressBudget::new(1, 256 * 1024),
                    outgoing_budget: IngressBudget::new(1, 256 * 1024),
                    stream_slots: IngressBudget::new(1, 0),
                    max_pending_messages: 1,
                    max_pending_bytes: 256 * 1024,
                    command_tx,
                },
            );
            register_web_transport_receive_stream(
                session_id,
                WebTransportStreamKind::IncomingUnidirectional,
                receive,
                None,
                test_runtime_state(),
                true,
                1,
                256 * 1024,
            );
            let stream_id = WEB_TRANSPORT_STREAMS
                .lock()
                .unwrap()
                .values()
                .find(|s| s.info.session_id == session_id)
                .unwrap()
                .info
                .stream_id;
            tokio::time::sleep(Duration::from_millis(10)).await;
            assert!(dart_http_server_runtime_take_web_transport_stream_chunk(stream_id).is_null());
            assert!(dart_http_server_runtime_web_transport_stream_receive_mode(
                stream_id, mode
            ));
            assert!(!dart_http_server_runtime_web_transport_stream_receive_mode(
                stream_id,
                if mode == 1 { 2 } else { 1 }
            ));
            if mode == 2 {
                let payload = tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        let payload =
                            dart_http_server_runtime_take_web_transport_stream(session_id);
                        if !payload.is_null() {
                            break payload as usize;
                        }
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .unwrap() as *mut NativeWebTransportStream;
                unsafe {
                    assert_eq!(
                        read_native_bytes((*payload).body).unwrap(),
                        vec![42; 128 * 1024]
                    );
                }
                dart_http_server_runtime_free_web_transport_stream(payload);
            } else {
                let mut bytes = Vec::new();
                while bytes.len() < 128 * 1024 {
                    let chunk = tokio::time::timeout(Duration::from_secs(3), async {
                        loop {
                            let chunk =
                                dart_http_server_runtime_take_web_transport_stream_chunk(stream_id);
                            if !chunk.is_null() {
                                break chunk as usize;
                            }
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                    })
                    .await
                    .unwrap() as *mut NativeWebTransportStreamChunk;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    assert!(
                        dart_http_server_runtime_take_web_transport_stream_chunk(stream_id)
                            .is_null(),
                        "retained chunk must keep the one-message budget occupied"
                    );
                    unsafe {
                        bytes.extend_from_slice(read_native_bytes((*chunk).body).unwrap());
                    }
                    dart_http_server_runtime_free_web_transport_stream_chunk(chunk);
                }
                assert_eq!(bytes, vec![42; 128 * 1024]);
            }
            dart_http_server_runtime_free_web_transport_stream_info(
                dart_http_server_runtime_take_web_transport_stream_info(stream_id),
            );
            let terminal = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let terminal =
                        dart_http_server_runtime_take_web_transport_stream_terminal(stream_id);
                    if !terminal.is_null() {
                        break terminal as usize;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap() as *mut NativeWebTransportStreamTerminal;
            dart_http_server_runtime_free_web_transport_stream_terminal(terminal);
            WEB_TRANSPORT_SESSIONS.lock().unwrap().remove(&session_id);
            let connected = sender.await.unwrap();
            connected.close(VarInt::from_u32(0), b"done");
        }
    }

    #[test]
    fn matches_exact_content_types_and_media_ranges() {
        let accepted =
            |patterns: &[&str]| patterns.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        let fhir = accepted(&["application/fhir+json"]);
        assert!(content_type_matches(
            Some("application/fhir+json; fhirVersion=5.0"),
            &fhir
        ));
        assert!(!content_type_matches(Some("application/pdf"), &fhir));
        assert!(content_type_matches(
            Some("application/pdf"),
            &accepted(&["*/*"])
        ));
        assert!(content_type_matches(
            Some("IMAGE/png"),
            &accepted(&["image/*"])
        ));
        assert!(!content_type_matches(
            Some("text/plain"),
            &accepted(&["image/*"])
        ));
        assert!(content_type_matches(
            Some("application/pdf"),
            &accepted(&["application/json", "application/pdf"])
        ));
        assert!(!content_type_matches(None, &accepted(&["*/*"])));
        assert!(!content_type_matches(
            Some("not-a-type"),
            &accepted(&["*/*"])
        ));
        assert!(!content_type_matches(Some("text/"), &accepted(&["*/*"])));
    }

    #[test]
    fn compiles_body_limits_and_rejects_invalid_configuration() {
        assert_eq!(
            compile_body_limit(r#"{"middlewares":[]}"#).unwrap(),
            64 * 1024 * 1024
        );
        assert_eq!(
            compile_body_limit(
                r#"{"middlewares":[{"name":"bodyLimit","configuration":{"maxBytes":1024}}]}"#
            )
            .unwrap(),
            1024
        );
        for value in [0, -1] {
            assert!(compile_body_limit(&json!({"middlewares": [{"name": "bodyLimit", "configuration": {"maxBytes": value}}]}).to_string()).is_err());
        }
    }

    #[tokio::test]
    async fn closed_ingress_budget_wakes_a_waiting_reader() {
        let budget = IngressBudget::new(1, 4);
        let permit = budget.try_reserve(4).unwrap();
        let pending_budget = Arc::clone(&budget);
        let waiting = tokio::spawn(async move { pending_budget.reserve(1).await });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        budget.close();
        assert!(waiting.await.unwrap().is_none());
        drop(permit);
        assert_eq!(budget.usage.lock().unwrap().0, 0);
    }

    #[tokio::test]
    async fn stream_credit_is_bounded_across_the_connection_and_wakes_other_streams() {
        let root = IngressBudget::new(1, 4);
        let slots = IngressBudget::new(2, 0);
        let first = IngressBudget::with_parent(
            2,
            4,
            slots.try_reserve(0).unwrap(),
            Some(Arc::clone(&root)),
        );
        let second = IngressBudget::with_parent(
            2,
            4,
            slots.try_reserve(0).unwrap(),
            Some(Arc::clone(&root)),
        );
        let mut permit = first.try_reserve(1).unwrap();
        assert!(permit.grow(3));
        assert!(!permit.grow(1));
        assert_eq!(root.usage.lock().unwrap().1, 4);
        assert!(second.try_reserve(1).is_none());
        let waiting_budget = Arc::clone(&second);
        let waiting = tokio::spawn(async move { waiting_budget.reserve(4).await });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        drop(permit);
        let next = tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(root.usage.lock().unwrap().1, 4);
        drop(next);
        drop(first);
        drop(second);
        assert_eq!(slots.usage.lock().unwrap().0, 0);
        assert_eq!(root.usage.lock().unwrap().1, 0);
    }

    #[test]
    fn web_socket_write_capacity_lasts_until_completion() {
        let session_id = NEXT_WEB_SOCKET_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let (close_tx, _close_rx) = watch::channel(None);
        let budget = IngressBudget::new(1, 4);
        WEB_SOCKET_SESSIONS.lock().unwrap().insert(
            session_id,
            WebSocketSessionState {
                server_id: 0,
                connection: None,
                messages: VecDeque::new(),
                budget: IngressBudget::new(1, 4),
                command_tx,
                close_tx,
                outgoing_budget: Arc::clone(&budget),
                runtime_state: test_runtime_state(),
                peer_closed: false,
                accepting_messages: true,
            },
        );
        assert!(submit_web_socket_write(session_id, 4, || Message::Binary(vec![1; 4].into())) > 0);
        let write = command_rx.try_recv().unwrap();
        assert_eq!(
            submit_web_socket_write(session_id, 1, || Message::Text("a".into())),
            0
        );
        drop(write);
        assert!(submit_web_socket_write(session_id, 1, || Message::Text("a".into())) > 0);
        assert!(dart_http_server_runtime_web_socket_close(
            session_id,
            1000,
            std::ptr::null()
        ));
        assert_eq!(
            submit_web_socket_write(session_id, 1, || Message::Text("a".into())),
            0
        );
        WEB_SOCKET_SESSIONS.lock().unwrap().remove(&session_id);
    }

    fn test_window(
        max_chunks: i64,
        max_bytes: i64,
    ) -> (
        Arc<DartStreamWindow>,
        mpsc::UnboundedReceiver<PendingResponseMessage>,
    ) {
        let (response_tx, response_rx) = mpsc::unbounded_channel();
        let window = Arc::new(DartStreamWindow::new(
            NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed),
            response_tx,
            Arc::new(ServerEvents::new(0)),
            max_chunks,
            max_bytes,
        ));
        (window, response_rx)
    }

    fn take_chunk(receiver: &mut mpsc::UnboundedReceiver<PendingResponseMessage>) -> Bytes {
        match receiver.try_recv() {
            Ok(PendingResponseMessage::BinaryChunk(bytes)) => bytes,
            _ => panic!("expected a chunk"),
        }
    }

    #[test]
    fn dart_stream_writes_ahead_until_the_window_fills() {
        let (window, mut receiver) = test_window(4, 1024);
        for _ in 0..3 {
            assert_eq!(
                window.write(Bytes::from_static(b"abc")),
                DART_STREAM_WRITE_ACCEPTED
            );
        }
        assert_eq!(
            window.write(Bytes::from_static(b"abc")),
            DART_STREAM_WRITE_WINDOW_FULL
        );
        assert!(window.writer_waiting.load(Ordering::SeqCst));
        // One pulled chunk leaves three queued: above the low watermark, so the
        // writer keeps waiting. The second pull reaches it and grants credit.
        window.consumed(take_chunk(&mut receiver).len());
        assert!(window.writer_waiting.load(Ordering::SeqCst));
        window.consumed(take_chunk(&mut receiver).len());
        assert!(!window.writer_waiting.load(Ordering::SeqCst));
        assert_eq!(window.queued_chunks.load(Ordering::SeqCst), 2);
        assert_eq!(
            window.write(Bytes::from_static(b"abc")),
            DART_STREAM_WRITE_ACCEPTED
        );
    }

    #[test]
    fn dart_stream_bounds_queued_bytes() {
        let (window, mut receiver) = test_window(64, 8);
        assert_eq!(
            window.write(Bytes::from_static(b"1234")),
            DART_STREAM_WRITE_ACCEPTED
        );
        assert_eq!(
            window.write(Bytes::from_static(b"5678")),
            DART_STREAM_WRITE_WINDOW_FULL
        );
        // Draining to half the byte budget grants the credit exactly once.
        window.consumed(take_chunk(&mut receiver).len());
        assert!(!window.writer_waiting.load(Ordering::SeqCst));
        assert_eq!(window.queued_bytes.load(Ordering::SeqCst), 4);
        window.consumed(take_chunk(&mut receiver).len());
        assert_eq!(window.queued_bytes.load(Ordering::SeqCst), 0);
        assert_eq!(window.queued_chunks.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn dart_stream_handles_reject_oversized_and_closed_writes() {
        let (window, mut receiver) = test_window(16, 1 << 20);
        let handle = Arc::into_raw(Arc::clone(&window)).cast_mut().cast();
        let bytes = vec![42; MAX_BINARY_STREAM_CHUNK_BYTES + 1];
        assert_eq!(
            dart_http_server_runtime_dart_stream_write(
                handle,
                bytes.as_ptr(),
                bytes.len() as isize
            ),
            DART_STREAM_WRITE_REJECTED
        );
        assert_eq!(
            dart_http_server_runtime_dart_stream_write(
                handle,
                bytes.as_ptr(),
                MAX_BINARY_STREAM_CHUNK_BYTES as isize
            ),
            DART_STREAM_WRITE_ACCEPTED
        );
        assert_eq!(
            take_chunk(&mut receiver),
            bytes[..MAX_BINARY_STREAM_CHUNK_BYTES]
        );
        assert!(dart_http_server_runtime_dart_stream_finish(handle));
        assert!(matches!(
            receiver.try_recv(),
            Ok(PendingResponseMessage::Close)
        ));
        assert_eq!(
            window.write(Bytes::from_static(b"late")),
            DART_STREAM_WRITE_REJECTED
        );
        assert!(!window.aborted.load(Ordering::Acquire));
        assert_eq!(Arc::strong_count(&window), 1);
    }

    #[tokio::test]
    async fn aborted_dart_streams_drop_unsent_chunks() {
        let (window, response_rx) = test_window(16, 1 << 20);
        let request_id = window.request_id;
        let handle = Arc::into_raw(Arc::clone(&window)).cast_mut().cast();
        assert_eq!(
            window.write(Bytes::from_static(b"sent")),
            DART_STREAM_WRITE_ACCEPTED
        );
        let body = dart_stream_body(
            response_rx,
            BinaryResponseLifetime {
                request_id,
                runtime_state: test_runtime_state(),
                window: Arc::clone(&window),
            },
        );
        let mut frames = body.into_data_stream();
        assert_eq!(
            frames.next().await.unwrap().unwrap(),
            Bytes::from_static(b"sent")
        );
        assert_eq!(window.queued_chunks.load(Ordering::SeqCst), 0);
        assert_eq!(
            window.write(Bytes::from_static(b"dropped")),
            DART_STREAM_WRITE_ACCEPTED
        );
        dart_http_server_runtime_dart_stream_abort(handle);
        assert!(frames.next().await.is_none());
        drop(frames);
        assert!(window.closed.load(Ordering::Acquire));
    }

    struct TestStreamContext {
        emitted: Arc<AtomicBool>,
        buffer_releases: Arc<AtomicUsize>,
        stream_releases: Arc<AtomicUsize>,
    }

    struct TestBufferContext {
        bytes: Vec<u8>,
        releases: Arc<AtomicUsize>,
    }

    unsafe extern "C" fn test_stream_next(
        context: *mut c_void,
        out_buffer: *mut NexBuffer,
        _out_error: *mut NexUtf8View,
    ) -> i32 {
        let context = unsafe { &*context.cast::<TestStreamContext>() };
        if context.emitted.swap(true, Ordering::AcqRel) {
            return NEX_STREAM_READ_DONE;
        }
        let mut buffer = Box::new(TestBufferContext {
            bytes: vec![1, 2, 3, 4],
            releases: Arc::clone(&context.buffer_releases),
        });
        let descriptor = NexBuffer {
            abi_version: NEX_ABI_VERSION,
            struct_size: size_of::<NexBuffer>(),
            capabilities: NEX_CAPABILITY_THREAD_SAFE,
            ptr: buffer.bytes.as_ptr(),
            len: buffer.bytes.len(),
            context: (&mut *buffer as *mut TestBufferContext).cast(),
            release: Some(test_buffer_release),
        };
        let _ = Box::into_raw(buffer);
        unsafe { out_buffer.write(descriptor) };
        NEX_STREAM_READ_CHUNK
    }

    unsafe extern "C" fn test_buffer_release(context: *mut c_void) {
        let context = unsafe { Box::from_raw(context.cast::<TestBufferContext>()) };
        context.releases.fetch_add(1, Ordering::AcqRel);
    }

    unsafe extern "C" fn test_stream_cancel(_context: *mut c_void) {}

    unsafe extern "C" fn test_stream_release(context: *mut c_void) {
        let context = unsafe { Box::from_raw(context.cast::<TestStreamContext>()) };
        context.stream_releases.fetch_add(1, Ordering::AcqRel);
    }

    #[test]
    fn cancels_native_reader_while_its_output_queue_is_full() {
        let buffer_releases = Arc::new(AtomicUsize::new(0));
        let stream_releases = Arc::new(AtomicUsize::new(0));
        let emitted = Arc::new(AtomicBool::new(false));
        let context = Box::new(TestStreamContext {
            emitted: Arc::clone(&emitted),
            buffer_releases: Arc::clone(&buffer_releases),
            stream_releases: Arc::clone(&stream_releases),
        });
        let descriptor = NexByteStream {
            abi_version: NEX_ABI_VERSION,
            struct_size: size_of::<NexByteStream>(),
            capabilities: NEX_CAPABILITY_THREAD_SAFE | NEX_CAPABILITY_CONCURRENT_CANCEL,
            context: Box::into_raw(context).cast(),
            next: Some(test_stream_next),
            cancel: Some(test_stream_cancel),
            release: Some(test_stream_release),
        };
        let stream = unsafe { AdoptedByteStream::adopt(descriptor) }.unwrap();
        let runtime = build_runtime(2, 1).unwrap();
        let (sender, mut receiver) = mpsc::channel(1);
        sender.try_send(Ok(Bytes::from_static(&[0]))).unwrap();
        let (stopped_tx, stopped_rx) = watch::channel(false);
        let (progress_tx, _progress_rx) = watch::channel(tokio::time::Instant::now());
        let handle = runtime.handle().clone();
        let worker = runtime.spawn_blocking(move || {
            run_native_response_worker(stream, sender, None, stopped_rx, progress_tx, handle);
        });
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(1), async {
                while !emitted.load(Ordering::Acquire) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(!worker.is_finished());
            stopped_tx.send_replace(true);
            tokio::time::timeout(Duration::from_secs(1), worker)
                .await
                .unwrap()
                .unwrap();
        });
        // No receiver progress was required to release the blocked worker and
        // its native buffer/source ownership.
        assert_eq!(buffer_releases.load(Ordering::Acquire), 1);
        assert_eq!(stream_releases.load(Ordering::Acquire), 1);
        assert_eq!(&receiver.try_recv().unwrap().unwrap()[..], &[0]);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn consumes_native_exchange_stream_without_copying_chunk_ownership() {
        let buffer_releases = Arc::new(AtomicUsize::new(0));
        let stream_releases = Arc::new(AtomicUsize::new(0));
        let context = Box::new(TestStreamContext {
            emitted: Arc::new(AtomicBool::new(false)),
            buffer_releases: Arc::clone(&buffer_releases),
            stream_releases: Arc::clone(&stream_releases),
        });
        let descriptor = NexByteStream {
            abi_version: NEX_ABI_VERSION,
            struct_size: size_of::<NexByteStream>(),
            capabilities: NEX_CAPABILITY_THREAD_SAFE | NEX_CAPABILITY_CONCURRENT_CANCEL,
            context: Box::into_raw(context).cast(),
            next: Some(test_stream_next),
            cancel: Some(test_stream_cancel),
            release: Some(test_stream_release),
        };
        let stream =
            unsafe { AdoptedByteStream::adopt(descriptor) }.expect("test stream should be adopted");

        let chunk = match stream.reader().read_next().expect("stream read succeeds") {
            StreamRead::Chunk(chunk) => chunk.into_bytes(),
            StreamRead::Done | StreamRead::Canceled => {
                panic!("stream ended before its chunk")
            }
        };
        assert_eq!(&chunk[..], &[1, 2, 3, 4]);
        assert_eq!(buffer_releases.load(Ordering::Acquire), 0);
        drop(chunk);
        assert_eq!(buffer_releases.load(Ordering::Acquire), 1);

        assert!(matches!(
            stream.reader().read_next().expect("terminal read succeeds"),
            StreamRead::Done,
        ));
        drop(stream);
        assert_eq!(stream_releases.load(Ordering::Acquire), 1);
    }

    #[test]
    fn compiles_installed_schemas_with_component_refs() {
        let schemas = HashMap::from([
            (
                "ListSort".to_string(),
                json!({
                    "$id": "ListSort",
                    "type": "array",
                    "items": {
                        "$ref": "#/components/schemas/ListSortItem",
                    },
                }),
            ),
            (
                "ListSortItem".to_string(),
                json!({
                    "$id": "ListSortItem",
                    "type": "object",
                    "properties": {
                        "field": {
                            "type": "string",
                        },
                    },
                    "required": ["field"],
                    "additionalProperties": false,
                }),
            ),
        ]);

        let validators = compile_schemas(schemas).expect("schemas compile");
        let validator = validators.get("ListSort").expect("ListSort validator");

        assert!(validator.is_valid(&json!([{ "field": "createdAt" }])));
        assert!(!validator.is_valid(&json!([{ "field": 42 }])));
    }

    #[test]
    fn parse_query_decodes_percent_encoded_components() {
        let query = query_map(&parse_query(Some(
            "callbackURL=http%3A%2F%2F127.0.0.1%3A51663%2Fcallback&name=Ada+Lovelace",
        )));

        assert_eq!(
            query.get("callbackURL").map(String::as_str),
            Some("http://127.0.0.1:51663/callback"),
        );
        assert_eq!(query.get("name").map(String::as_str), Some("Ada Lovelace"));
    }

    #[test]
    fn parse_query_preserves_invalid_percent_escapes() {
        let query = query_map(&parse_query(Some("value=bad%zz%2")));

        assert_eq!(query.get("value").map(String::as_str), Some("bad%zz%2"));
    }

    #[test]
    fn parse_query_keeps_every_repeated_value_in_order() {
        let query = parse_query(Some("a=1&b=x&a=2"));

        assert_eq!(
            query,
            vec![
                ("a".to_string(), "1".to_string()),
                ("b".to_string(), "x".to_string()),
                ("a".to_string(), "2".to_string()),
            ],
        );
        assert_eq!(query_map(&query).get("a").map(String::as_str), Some("2"));
    }

    #[test]
    fn collect_headers_joins_repeated_fields_and_keeps_non_ascii_values() {
        let mut headers = HeaderMap::new();
        headers.append(header::COOKIE, HeaderValue::from_static("a=1"));
        headers.append(header::COOKIE, HeaderValue::from_static("b=2"));
        headers.append("x-forwarded-for", HeaderValue::from_static("10.0.0.1"));
        headers.append("x-forwarded-for", HeaderValue::from_static("10.0.0.2"));
        headers.append(
            "x-utf8",
            HeaderValue::from_bytes("J\u{fc}rgen".as_bytes()).unwrap(),
        );
        headers.append("x-latin1", HeaderValue::from_bytes(b"J\xfcrgen").unwrap());

        let collected = collect_headers(&headers);

        assert_eq!(collected["cookie"], "a=1; b=2");
        assert_eq!(collected["x-forwarded-for"], "10.0.0.1, 10.0.0.2");
        assert_eq!(collected["x-utf8"], "J\u{fc}rgen");
        assert_eq!(collected["x-latin1"], "J\u{fc}rgen");
    }

    #[tokio::test]
    async fn bounds_web_socket_ingress_by_count_and_bytes() {
        let session_id = NEXT_WEB_SOCKET_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let (close_tx, _close_rx) = watch::channel(None);
        WEB_SOCKET_SESSIONS.lock().unwrap().insert(
            session_id,
            WebSocketSessionState {
                server_id: 1,
                connection: None,
                messages: VecDeque::new(),
                budget: IngressBudget::new(1, 4),
                command_tx,
                close_tx,
                outgoing_budget: IngressBudget::new(2, 1024),
                runtime_state: test_runtime_state(),
                peer_closed: false,
                accepting_messages: true,
            },
        );

        assert!(
            push_web_socket_message(
                session_id,
                WebSocketIncomingMessage {
                    session_id,
                    kind: WebSocketMessageKind::Binary,
                    body: vec![0; 4],
                    permit: None,
                },
            )
            .await
        );

        let blocked = tokio::spawn(push_web_socket_message(
            session_id,
            WebSocketIncomingMessage {
                session_id,
                kind: WebSocketMessageKind::Binary,
                body: vec![1],
                permit: None,
            },
        ));
        tokio::task::yield_now().await;
        assert!(!blocked.is_finished());

        let first = dart_http_server_runtime_take_web_socket_message(session_id);
        assert!(!first.is_null());
        tokio::task::yield_now().await;
        assert!(
            !blocked.is_finished(),
            "taking a frame must retain its reservation"
        );
        dart_http_server_runtime_free_web_socket_message(first);
        assert!(blocked.await.unwrap());

        assert!(
            !push_web_socket_message(
                session_id,
                WebSocketIncomingMessage {
                    session_id,
                    kind: WebSocketMessageKind::Binary,
                    body: vec![0; 5],
                    permit: None,
                },
            )
            .await
        );

        let session = WEB_SOCKET_SESSIONS
            .lock()
            .unwrap()
            .remove(&session_id)
            .unwrap();
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.budget.usage.lock().unwrap().1, 1);
    }

    #[test]
    fn bounds_combined_web_transport_compatibility_ingress() {
        let session_id = NEXT_WEB_TRANSPORT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        WEB_TRANSPORT_SESSIONS.lock().unwrap().insert(
            session_id,
            WebTransportSessionState {
                server_id: 1,
                connection: None,
                datagrams: VecDeque::new(),
                streams: VecDeque::new(),
                budget: IngressBudget::new(2, 4),
                outgoing_budget: IngressBudget::new(2, 4),
                stream_slots: IngressBudget::new(2, 0),
                max_pending_messages: 2,
                max_pending_bytes: 4,
                command_tx,
            },
        );

        assert!(push_web_transport_datagram(
            session_id,
            WebTransportIncomingDatagram {
                session_id,
                body: vec![0; 2],
                permit: None,
            },
        ));
        assert!(push_web_transport_stream(
            session_id,
            WebTransportIncomingStream {
                session_id,
                body: vec![0; 2],
                permit: None,
            },
        ));
        assert!(!push_web_transport_datagram(
            session_id,
            WebTransportIncomingDatagram {
                session_id,
                body: vec![0],
                permit: None,
            },
        ));

        let session = WEB_TRANSPORT_SESSIONS
            .lock()
            .unwrap()
            .remove(&session_id)
            .unwrap();
        assert_eq!(session.datagrams.len() + session.streams.len(), 2);
        assert_eq!(session.budget.usage.lock().unwrap().1, 4);
    }
}
