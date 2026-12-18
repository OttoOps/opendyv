mod answer;
mod audio;
mod http;
mod peer;
mod video;

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

pub use answer::{AnswerFuture, CANNED_ANSWER_SDP, CannedAnswerer, SdpAnswerer};
pub use audio::{
    AudioObservation, MAX_AUDIO_ERRORS, MOCK_OPUS_CHANNELS, MOCK_OPUS_FRAME_DURATION,
    MOCK_OPUS_FRAME_SAMPLES_PER_CHANNEL, MOCK_OPUS_SAMPLE_RATE, encode_synthetic_opus_tone,
};
pub use http::CACHE_EXPIRES_AT;
pub use peer::{MockPeer, PeerAction, PeerObservation};
pub use video::{DecodedVideoFrame, MAX_VIDEO_ERRORS, VideoFrameInspector, VideoObservation};

pub const TBO_PRIMARY_PATH: &str = "/backend-api/tbo/primary";
pub const USAGE_PATH: &str = "/backend-api/wham/usage";
pub const SIGNALING_PATH: &str = "/realtime/sd";
pub const REDIRECT_TRAP_PATH: &str = "/redirect-trap";
pub const OVERSIZED_ERROR_BODY_BYTES: usize = 128 * 1024;
pub const DEFAULT_SESSION_ID: &str = "sess_synthetic_0001";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Endpoint {
    TboPrimary,
    Usage,
    Signaling,
}

/// A scripted response that replaces the next request's normal handling on one endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// Answers with this HTTP status and a small synthetic JSON error body.
    Status(u16),
    /// Answers `302 Found` pointing at `REDIRECT_TRAP_PATH` on the mock, which records anyone who follows it.
    Redirect,
    /// Answers `500` with a JSON body of `OVERSIZED_ERROR_BODY_BYTES`.
    OversizedErrorBody,
    /// Signaling only: answers `200` with an empty SDP.
    EmptySdp,
    /// Signaling only: answers `200` with a session ID that differs from the one `session.created` announces.
    SessionIdMismatch,
}

impl Fault {
    fn signaling_only(&self) -> bool {
        matches!(self, Fault::EmptySdp | Fault::SessionIdMismatch)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestOutcome {
    Pending,
    Responded(u16),
    Cancelled,
}

#[derive(Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    /// Bytes read when handling ended. Pending requests and unread bodies have no count.
    pub body_len: Option<usize>,
    pub outcome: RequestOutcome,
}

const SENSITIVE_HEADERS: [&str; 3] = ["authorization", "chatgpt-account-id", "cookie"];

impl fmt::Debug for RecordedRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(name, value)| {
                let sensitive = SENSITIVE_HEADERS.iter().any(|s| name.eq_ignore_ascii_case(s));
                (name.as_str(), if sensitive { "<redacted>" } else { value.as_str() })
            })
            .collect();
        f.debug_struct("RecordedRequest")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("headers", &headers)
            .field("body_len", &self.body_len)
            .field("outcome", &self.outcome)
            .finish()
    }
}

impl RecordedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
    }
}

pub struct MockConfig {
    /// `GET /backend-api/tbo/primary` payload; `None` serves one whose `url` names this mock's signaling endpoint.
    pub tbo_primary: Option<Value>,
    pub usage: Value,
    pub session_id: String,
    /// When set, a bearer token other than this one is refused with `401`.
    pub expected_token: Option<String>,
    /// When set, a missing or different `ChatGPT-Account-Id` is refused with `403`.
    pub expected_account_id: Option<String>,
    pub answerer: Arc<dyn SdpAnswerer>,
    /// How long the signaling endpoint waits for a complete offer body before answering `408`.
    pub body_timeout: Duration,
    pub answer_timeout: Duration,
}

impl Default for MockConfig {
    fn default() -> Self {
        Self {
            tbo_primary: None,
            usage: json!({ "plan_type": "synthetic", "rate_limit": { "limit_reached": false } }),
            session_id: DEFAULT_SESSION_ID.to_string(),
            expected_token: None,
            expected_account_id: None,
            answerer: Arc::new(CannedAnswerer::default()),
            body_timeout: Duration::from_secs(30),
            answer_timeout: Duration::from_secs(30),
        }
    }
}

struct Shared {
    addr: SocketAddr,
    tbo_primary: Value,
    usage: Value,
    session_id: String,
    expected_token: Option<String>,
    expected_account_id: Option<String>,
    answerer: Arc<dyn SdpAnswerer>,
    body_timeout: Duration,
    answer_timeout: Duration,
    faults: Mutex<HashMap<Endpoint, VecDeque<Fault>>>,
    requests: Mutex<Vec<RecordedRequest>>,
}

impl Shared {
    fn take_fault(&self, endpoint: Endpoint) -> Option<Fault> {
        lock(&self.faults).get_mut(&endpoint).and_then(VecDeque::pop_front)
    }

    fn record(&self, request: RecordedRequest) -> PendingRequest<'_> {
        let mut requests = lock(&self.requests);
        let index = requests.len();
        requests.push(request);
        PendingRequest { shared: self, index, body_len: None, outcome: RequestOutcome::Cancelled }
    }
}

struct PendingRequest<'a> {
    shared: &'a Shared,
    index: usize,
    body_len: Option<usize>,
    outcome: RequestOutcome,
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        let mut requests = lock(&self.shared.requests);
        let request = &mut requests[self.index];
        request.body_len = self.body_len;
        request.outcome = self.outcome;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub struct MockServer {
    shared: Arc<Shared>,
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl MockServer {
    pub async fn start(config: MockConfig) -> io::Result<Self> {
        Self::start_on(config, 0).await
    }

    /// Binds `127.0.0.1:<port>`; port 0 picks an ephemeral one. The mock never listens beyond loopback.
    pub async fn start_on(config: MockConfig, port: u16) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
        let addr = listener.local_addr()?;
        let tbo_primary = config.tbo_primary.unwrap_or_else(
            || json!({ "url": format!("http+skydive-v1://{addr}{SIGNALING_PATH}"), "model": "synthetic-model" }),
        );
        let shared = Arc::new(Shared {
            addr,
            tbo_primary,
            usage: config.usage,
            session_id: config.session_id,
            expected_token: config.expected_token,
            expected_account_id: config.expected_account_id,
            answerer: config.answerer,
            body_timeout: config.body_timeout,
            answer_timeout: config.answer_timeout,
            faults: Mutex::new(HashMap::new()),
            requests: Mutex::new(Vec::new()),
        });
        let (shutdown, stopped) = oneshot::channel();
        let task = tokio::spawn(http::serve(listener, Arc::clone(&shared), stopped));
        Ok(Self { shared, shutdown: Some(shutdown), task: Some(task) })
    }

    pub fn addr(&self) -> SocketAddr {
        self.shared.addr
    }

    /// The base to hand `BackendClient::with_base_url`.
    pub fn backend_base_url(&self) -> String {
        format!("http://{}/backend-api", self.shared.addr)
    }

    /// The endpoint to hand `SignalingClient::new` or `SessionConfig::signaling_url`.
    pub fn signaling_url(&self) -> String {
        format!("http://{}{SIGNALING_PATH}", self.shared.addr)
    }

    /// The session ID that `session.created` announces; answers carry it too unless a fault says otherwise.
    pub fn session_id(&self) -> &str {
        &self.shared.session_id
    }

    /// The `session.created` event a peer behind this mock sends once the data channel opens.
    pub fn session_created_event(&self) -> Value {
        json!({ "type": "session.created", "session": { "id": self.shared.session_id } })
    }

    /// Queues a fault for the next request to `endpoint`; queued faults apply one per request, in order.
    pub fn push_fault(&self, endpoint: Endpoint, fault: Fault) {
        assert!(
            endpoint == Endpoint::Signaling || !fault.signaling_only(),
            "{fault:?} applies only to the signaling endpoint"
        );
        lock(&self.shared.faults).entry(endpoint).or_default().push_back(fault);
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        lock(&self.shared.requests).clone()
    }

    pub fn requests_to(&self, path: &str) -> Vec<RecordedRequest> {
        self.requests().into_iter().filter(|r| r.path == path).collect()
    }

    pub async fn shutdown(mut self) {
        self.stop();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }

    fn stop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop();
    }
}
