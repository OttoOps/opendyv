use opendyv_auth::{AuthError, AuthSource, BackendClient, Credentials};
use opendyv_lab::mock::{
    AnswerFuture, CACHE_EXPIRES_AT, CANNED_ANSWER_SDP, Endpoint, Fault, MockConfig, MockServer, REDIRECT_TRAP_PATH,
    RequestOutcome, SIGNALING_PATH, SdpAnswerer, TBO_PRIMARY_PATH, USAGE_PATH,
};
use opendyv_protocol::{MAX_BOOTSTRAP_BYTES, MAX_OFFER_BYTES, ProtocolError, ServerEvent, SkydiveAppBootstrap};
use opendyv_transceiver::{SignalingClient, TransceiverError, normalize_signaling_url};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};

const TOKEN: &str = "synthetic-test-token";
const ACCOUNT: &str = "acct-synthetic";
const OFFER_SDP: &str = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n";
const FAULT_STATUSES: [u16; 4] = [401, 403, 429, 500];

fn creds() -> Credentials {
    Credentials { access_token: TOKEN.into(), account_id: Some(ACCOUNT.into()), source: AuthSource::EnvVar }
}

async fn start() -> MockServer {
    MockServer::start(MockConfig::default()).await.unwrap()
}

fn backend(server: &MockServer) -> BackendClient {
    BackendClient::with_base_url(&server.backend_base_url()).unwrap()
}

fn signaling(server: &MockServer) -> SignalingClient {
    SignalingClient::new(Some(&server.signaling_url()), None).unwrap()
}

async fn offer(server: &MockServer) -> Result<opendyv_transceiver::SignalingResponse, TransceiverError> {
    signaling(server).exchange_offer(&creds(), SkydiveAppBootstrap::default(), OFFER_SDP.into()).await
}

fn http_status(err: &AuthError) -> Option<u16> {
    match err {
        AuthError::Http { status, .. } => Some(*status),
        _ => None,
    }
}

fn rejected_status(err: &TransceiverError) -> Option<u16> {
    match err {
        TransceiverError::SignalingRejected { status, .. } => Some(*status),
        _ => None,
    }
}

fn valid_offer_body() -> Vec<u8> {
    serde_json::to_vec(&json!({ "session": {}, "transport": { "type": "webrtc", "sdp": OFFER_SDP } })).unwrap()
}

fn raw_client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

async fn raw_post(server: &MockServer, headers: &[(&str, &str)], body: Vec<u8>) -> u16 {
    let mut request = raw_client().post(server.signaling_url()).body(body);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.send().await.unwrap().status().as_u16()
}

const VALID_HEADERS: [(&str, &str); 3] = [
    ("authorization", "Bearer synthetic-test-token"),
    ("content-type", "application/json"),
    ("user-agent", "Skydive/1.0 (Linux) SkydiveEvents/1"),
];

#[tokio::test]
async fn binds_loopback_on_an_ephemeral_port() {
    let server = start().await;
    assert!(server.addr().ip().is_loopback());
    assert_ne!(server.addr().port(), 0);
}

#[tokio::test]
async fn backend_client_reads_both_endpoints() {
    let server = start().await;
    let client = backend(&server);

    let engine = client.fetch_tbo_primary(&creds()).await.unwrap();
    let usage = client.fetch_usage(&creds()).await.unwrap();

    let primary = engine.primary_url.unwrap();
    assert_eq!(normalize_signaling_url(&primary).unwrap().as_str(), server.signaling_url());
    assert_eq!(engine.default_model.as_deref(), Some("synthetic-model"));
    assert_eq!(usage.plan_type.as_deref(), Some("synthetic"));
    assert_eq!(usage.rate_limit_reached, Some(false));

    let requests = server.requests();
    assert_eq!(requests.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(), [TBO_PRIMARY_PATH, USAGE_PATH]);
    for request in &requests {
        assert_eq!(request.method, "GET");
        assert_eq!(request.outcome, RequestOutcome::Responded(200));
        assert_eq!(request.header("authorization"), Some("Bearer synthetic-test-token"));
        assert_eq!(request.header("chatgpt-account-id"), Some(ACCOUNT));
        assert!(request.header("user-agent").is_some_and(|ua| ua.starts_with("Skydive/")));
    }
}

#[tokio::test]
async fn backend_serves_configured_payloads() {
    let config = MockConfig {
        tbo_primary: Some(json!({ "signaling_url": "https+skydive-v1://lab.example.test/realtime/sd" })),
        usage: json!({ "plan_type": "synthetic-pro", "rate_limit_reached": true }),
        ..MockConfig::default()
    };
    let server = MockServer::start(config).await.unwrap();
    let client = backend(&server);

    let engine = client.fetch_tbo_primary(&creds()).await.unwrap();
    let usage = client.fetch_usage(&creds()).await.unwrap();

    assert_eq!(engine.primary_url.as_deref(), Some("https+skydive-v1://lab.example.test/realtime/sd"));
    assert_eq!(engine.default_model, None);
    assert_eq!(usage.plan_type.as_deref(), Some("synthetic-pro"));
    assert_eq!(usage.rate_limit_reached, Some(true));
}

#[tokio::test]
async fn backend_refuses_an_unexpected_token_with_401() {
    let config = MockConfig { expected_token: Some("synthetic-other-token".into()), ..MockConfig::default() };
    let server = MockServer::start(config).await.unwrap();

    let err = backend(&server).fetch_usage(&creds()).await.unwrap_err();

    assert_eq!(http_status(&err), Some(401), "{err}");
}

#[tokio::test]
async fn backend_refuses_a_different_account_with_403() {
    let config = MockConfig { expected_account_id: Some("acct-other".into()), ..MockConfig::default() };
    let server = MockServer::start(config).await.unwrap();

    let err = backend(&server).fetch_tbo_primary(&creds()).await.unwrap_err();

    assert_eq!(http_status(&err), Some(403), "{err}");
}

#[tokio::test]
async fn backend_reports_scripted_status_faults() {
    let server = start().await;
    let client = backend(&server);
    for status in FAULT_STATUSES {
        server.push_fault(Endpoint::TboPrimary, Fault::Status(status));
        server.push_fault(Endpoint::Usage, Fault::Status(status));

        let tbo = client.fetch_tbo_primary(&creds()).await.unwrap_err();
        let usage = client.fetch_usage(&creds()).await.unwrap_err();

        assert_eq!(http_status(&tbo), Some(status), "{tbo}");
        assert_eq!(http_status(&usage), Some(status), "{usage}");
    }
}

#[tokio::test]
async fn faults_apply_once_in_order() {
    let server = start().await;
    let client = backend(&server);
    server.push_fault(Endpoint::Usage, Fault::Status(429));
    server.push_fault(Endpoint::Usage, Fault::Status(500));

    assert_eq!(http_status(&client.fetch_usage(&creds()).await.unwrap_err()), Some(429));
    assert!(client.fetch_tbo_primary(&creds()).await.is_ok());
    assert_eq!(http_status(&client.fetch_usage(&creds()).await.unwrap_err()), Some(500));
    assert!(client.fetch_usage(&creds()).await.is_ok());
}

#[tokio::test]
async fn backend_does_not_follow_a_redirect() {
    let server = start().await;
    server.push_fault(Endpoint::TboPrimary, Fault::Redirect);

    let err = backend(&server).fetch_tbo_primary(&creds()).await.unwrap_err();

    assert_eq!(http_status(&err), Some(302), "{err}");
    assert!(server.requests_to(REDIRECT_TRAP_PATH).is_empty());
}

#[tokio::test]
async fn redirect_trap_records_a_client_that_follows_with_authorization() {
    let server = start().await;
    server.push_fault(Endpoint::Usage, Fault::Redirect);

    let url = format!("{}/wham/usage", server.backend_base_url());
    let resp = raw_client().get(url).bearer_auth(TOKEN).send().await.unwrap();

    assert_eq!(resp.status().as_u16(), 404);
    let trapped = server.requests_to(REDIRECT_TRAP_PATH);
    assert_eq!(trapped.len(), 1);
    assert_eq!(trapped[0].header("authorization"), Some("Bearer synthetic-test-token"));
}

#[tokio::test]
async fn backend_withholds_an_oversized_error_body() {
    let server = start().await;
    server.push_fault(Endpoint::Usage, Fault::OversizedErrorBody);

    let err = backend(&server).fetch_usage(&creds()).await.unwrap_err();

    assert_eq!(http_status(&err), Some(500), "{err}");
    assert!(err.to_string().len() < 1024);
}

#[tokio::test]
async fn signaling_client_exchanges_an_offer() {
    let server = start().await;

    let bootstrap = SkydiveAppBootstrap { model: Some("synthetic-model".into()), ..SkydiveAppBootstrap::default() };
    let resp = signaling(&server).exchange_offer(&creds(), bootstrap, OFFER_SDP.into()).await.unwrap();

    assert_eq!(resp.answer.session.id, server.session_id());
    assert_eq!(resp.answer.transport.kind, "answer");
    assert_eq!(resp.answer.transport.sdp, CANNED_ANSWER_SDP);
    assert_eq!(resp.cache_expires_at.as_deref(), Some(CACHE_EXPIRES_AT));

    let requests = server.requests_to(SIGNALING_PATH);
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.outcome, RequestOutcome::Responded(200));
    assert!(request.body_len.is_some_and(|len| len > OFFER_SDP.len()));
    assert_eq!(request.header("authorization"), Some("Bearer synthetic-test-token"));
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert_eq!(request.header("chatgpt-account-id"), Some(ACCOUNT));
    assert!(request.header("user-agent").is_some_and(|ua| ua.starts_with("Skydive/")));
}

#[tokio::test]
async fn signaling_reports_scripted_status_faults() {
    let server = start().await;
    for status in FAULT_STATUSES {
        server.push_fault(Endpoint::Signaling, Fault::Status(status));

        let err = offer(&server).await.unwrap_err();

        assert_eq!(rejected_status(&err), Some(status), "{err}");
    }
}

#[tokio::test]
async fn signaling_refuses_an_unexpected_token_with_401() {
    let config = MockConfig { expected_token: Some("synthetic-other-token".into()), ..MockConfig::default() };
    let server = MockServer::start(config).await.unwrap();

    let err = offer(&server).await.unwrap_err();

    assert_eq!(rejected_status(&err), Some(401), "{err}");
}

#[tokio::test]
async fn signaling_does_not_follow_a_redirect() {
    let server = start().await;
    server.push_fault(Endpoint::Signaling, Fault::Redirect);

    let err = offer(&server).await.unwrap_err();

    assert_eq!(rejected_status(&err), Some(302), "{err}");
    assert!(server.requests_to(REDIRECT_TRAP_PATH).is_empty());
    assert_eq!(server.requests_to(SIGNALING_PATH)[0].body_len, None);
}

#[tokio::test]
async fn request_debug_output_redacts_credentials() {
    let server = start().await;
    offer(&server).await.unwrap();

    let shown = format!("{:?}", server.requests());

    assert!(!shown.contains(TOKEN) && !shown.contains(ACCOUNT), "{shown}");
    assert!(shown.contains("<redacted>") && shown.contains("Skydive/"), "{shown}");
}

#[tokio::test]
async fn signaling_withholds_an_oversized_error_body() {
    let server = start().await;
    server.push_fault(Endpoint::Signaling, Fault::OversizedErrorBody);

    let err = offer(&server).await.unwrap_err();

    assert_eq!(rejected_status(&err), Some(500), "{err}");
    assert!(err.to_string().len() < 1024);
}

#[tokio::test]
async fn signaling_rejects_an_empty_sdp_answer() {
    let server = start().await;
    server.push_fault(Endpoint::Signaling, Fault::EmptySdp);

    let err = offer(&server).await.unwrap_err();

    assert!(matches!(&err, TransceiverError::InvalidAnswer(msg) if msg.contains("empty SDP")), "{err}");
}

#[tokio::test]
async fn session_id_mismatch_answers_with_an_id_session_created_does_not_announce() {
    let server = start().await;
    server.push_fault(Endpoint::Signaling, Fault::SessionIdMismatch);

    let resp = offer(&server).await.unwrap();
    let event = ServerEvent::parse_wire(&serde_json::to_vec(&server.session_created_event()).unwrap()).unwrap();

    let ServerEvent::SessionCreated { session, .. } = event else { panic!("unexpected event: {event:?}") };
    assert_eq!(session["id"], server.session_id());
    assert_ne!(resp.answer.session.id, server.session_id());
    assert_eq!(offer(&server).await.unwrap().answer.session.id, server.session_id());
}

#[tokio::test]
async fn client_refuses_an_oversized_bootstrap_before_sending() {
    let server = start().await;
    let bootstrap =
        SkydiveAppBootstrap { context: Some("x".repeat(MAX_BOOTSTRAP_BYTES)), ..SkydiveAppBootstrap::default() };
    let expected_size = serde_json::to_vec(&bootstrap).unwrap().len();
    assert!(expected_size > MAX_BOOTSTRAP_BYTES);

    let err = signaling(&server).exchange_offer(&creds(), bootstrap, OFFER_SDP.into()).await.unwrap_err();

    assert!(
        matches!(err, TransceiverError::Protocol(ProtocolError::BootstrapTooLarge { size }) if size == expected_size),
        "{err}"
    );
    let shown = err.to_string();
    assert!(shown.contains("8 MiB"), "{shown}");
    assert!(!shown.contains("10 MiB"), "{shown}");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn client_refuses_an_oversized_offer_before_sending() {
    let server = start().await;
    let sdp = "x".repeat(MAX_OFFER_BYTES);
    let expected_size = serde_json::to_vec(&opendyv_protocol::OfferRequest {
        session: SkydiveAppBootstrap::default(),
        transport: opendyv_protocol::OfferTransport::offer(sdp.clone()),
    })
    .unwrap()
    .len();
    assert!(expected_size > MAX_OFFER_BYTES);

    let err = signaling(&server).exchange_offer(&creds(), SkydiveAppBootstrap::default(), sdp).await.unwrap_err();

    assert!(
        matches!(err, TransceiverError::Protocol(ProtocolError::OfferTooLarge { size }) if size == expected_size),
        "{err}"
    );
    let shown = err.to_string();
    assert!(shown.contains("10 MiB"), "{shown}");
    assert!(!shown.contains("8 MiB"), "{shown}");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn client_sends_exact_bootstrap_and_offer_limits_to_signaling() {
    let server = start().await;
    let empty_context_overhead =
        serde_json::to_vec(&SkydiveAppBootstrap { context: Some(String::new()), ..SkydiveAppBootstrap::default() })
            .unwrap()
            .len();
    let bootstrap = SkydiveAppBootstrap {
        context: Some("a".repeat(MAX_BOOTSTRAP_BYTES - empty_context_overhead)),
        ..SkydiveAppBootstrap::default()
    };
    assert_eq!(serde_json::to_vec(&bootstrap).unwrap().len(), MAX_BOOTSTRAP_BYTES);

    let empty_sdp_offer_len = serde_json::to_vec(&opendyv_protocol::OfferRequest {
        session: bootstrap.clone(),
        transport: opendyv_protocol::OfferTransport::offer(String::new()),
    })
    .unwrap()
    .len();
    let sdp = "b".repeat(MAX_OFFER_BYTES - empty_sdp_offer_len);

    let resp = signaling(&server).exchange_offer(&creds(), bootstrap, sdp).await.unwrap();

    assert_eq!(resp.answer.session.id, server.session_id());
    let requests = server.requests_to(SIGNALING_PATH);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body_len, Some(MAX_OFFER_BYTES));
}

#[tokio::test]
async fn mock_refuses_an_offer_over_max_offer_bytes() {
    let server = start().await;

    for len in [MAX_OFFER_BYTES + 1, 3 * MAX_OFFER_BYTES] {
        assert_eq!(raw_post(&server, &VALID_HEADERS, vec![b' '; len]).await, 413, "{len}");
    }
}

async fn raw_tcp_exchange(server: &MockServer, request: &str) -> String {
    let mut stream = TcpStream::connect(server.addr()).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = vec![0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut response)).await.unwrap().unwrap();
    String::from_utf8_lossy(&response[..n]).into_owned()
}

fn offer_head(server: &MockServer, content_length: usize) -> String {
    format!(
        "POST {SIGNALING_PATH} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {TOKEN}\r\n\
         Content-Type: application/json\r\nUser-Agent: Skydive/1.0\r\nContent-Length: {content_length}\r\n\r\n",
        server.addr()
    )
}

struct WaitingAnswerer(mpsc::UnboundedSender<oneshot::Sender<String>>);

impl SdpAnswerer for WaitingAnswerer {
    fn answer<'a>(&'a self, _: &'a opendyv_protocol::OfferRequest, _: &'a str) -> AnswerFuture<'a> {
        let (send, receive) = oneshot::channel();
        self.0.send(send).unwrap();
        Box::pin(async move { Ok(receive.await?) })
    }
}

async fn pending_offer(pipeline: &[u8], answer_timeout: Duration) -> (MockServer, TcpStream, oneshot::Sender<String>) {
    let (send, mut receive) = mpsc::unbounded_channel();
    let config = MockConfig { answerer: Arc::new(WaitingAnswerer(send)), answer_timeout, ..MockConfig::default() };
    let server = MockServer::start(config).await.unwrap();
    let mut stream = TcpStream::connect(server.addr()).await.unwrap();
    let body = valid_offer_body();
    let mut request = offer_head(&server, body.len()).into_bytes();
    request.extend_from_slice(&body);
    request.extend_from_slice(pipeline);
    stream.write_all(&request).await.unwrap();
    let answer = tokio::time::timeout(Duration::from_secs(5), receive.recv()).await.unwrap().unwrap();
    (server, stream, answer)
}

#[tokio::test]
async fn pending_offer_survives_disconnect_in_the_log() {
    let (server, stream, mut answer) = pending_offer(b"", Duration::from_secs(30)).await;
    assert_eq!(server.requests_to(SIGNALING_PATH)[0].outcome, RequestOutcome::Pending);
    drop(stream);
    tokio::time::timeout(Duration::from_secs(5), answer.closed()).await.unwrap();
    let requests = server.requests_to(SIGNALING_PATH);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body_len, Some(valid_offer_body().len()));
    assert_eq!(requests[0].outcome, RequestOutcome::Cancelled);
}

#[tokio::test]
async fn stalled_answerer_returns_gateway_timeout() {
    let (server, mut stream, answer) = pending_offer(b"", Duration::from_millis(500)).await;
    let mut status = [0; 12];
    tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut status)).await.unwrap().unwrap();
    assert_eq!(&status, b"HTTP/1.1 504");
    assert!(answer.is_closed());
    assert_eq!(server.requests_to(SIGNALING_PATH)[0].outcome, RequestOutcome::Responded(504));
}

#[tokio::test]
async fn pipelined_disconnect_releases_the_pending_answerer() {
    let next = b"GET /backend-api/wham/usage HTTP/1.1\r\nHost: localhost\r\n\r\n";
    let (server, stream, mut answer) = pending_offer(next, Duration::from_millis(500)).await;
    drop(stream);
    tokio::time::timeout(Duration::from_secs(5), answer.closed()).await.unwrap();
    let requests = server.requests_to(SIGNALING_PATH);
    assert_eq!(requests.len(), 1);
    assert!(matches!(requests[0].outcome, RequestOutcome::Cancelled | RequestOutcome::Responded(504)));
}

#[tokio::test]
async fn shutdown_waits_for_pending_offer_cleanup() {
    let (server, _stream, answer) = pending_offer(b"", Duration::from_secs(30)).await;
    tokio::time::timeout(Duration::from_secs(5), server.shutdown()).await.unwrap();
    assert!(answer.is_closed());
}

#[tokio::test]
async fn mock_refuses_a_declared_length_past_the_drain_ceiling_unread() {
    let server = start().await;

    let response = raw_tcp_exchange(&server, &offer_head(&server, 5 * MAX_OFFER_BYTES)).await;

    assert!(response.starts_with("HTTP/1.1 413"), "{response}");
    assert_eq!(server.requests_to(SIGNALING_PATH)[0].body_len, None);
}

#[tokio::test]
async fn mock_answers_408_when_an_offer_body_stalls() {
    let config = MockConfig { body_timeout: Duration::from_millis(200), ..MockConfig::default() };
    let server = MockServer::start(config).await.unwrap();

    let response = raw_tcp_exchange(&server, &(offer_head(&server, 100) + r#"{"session""#)).await;

    assert!(response.starts_with("HTTP/1.1 408"), "{response}");
    assert_eq!(server.requests_to(SIGNALING_PATH)[0].body_len, Some(10));
}

#[tokio::test]
async fn mock_refuses_a_bootstrap_over_max_bootstrap_bytes() {
    let server = start().await;
    let body = json!({
        "session": { "context": "x".repeat(MAX_BOOTSTRAP_BYTES) },
        "transport": { "type": "webrtc", "sdp": OFFER_SDP },
    });
    let body = serde_json::to_vec(&body).unwrap();
    assert!(body.len() < MAX_OFFER_BYTES);

    assert_eq!(raw_post(&server, &VALID_HEADERS, body).await, 413);
}

#[tokio::test]
async fn mock_measures_the_bootstrap_as_sent() {
    let server = start().await;
    let escaped = "\\u0078".repeat(MAX_BOOTSTRAP_BYTES / 6 + 1);
    let body = format!(r#"{{"session":{{"context":"{escaped}"}},"transport":{{"type":"webrtc","sdp":"v=0"}}}}"#);
    assert!(body.len() < MAX_OFFER_BYTES);

    assert_eq!(raw_post(&server, &VALID_HEADERS, body.into_bytes()).await, 413);
}

#[tokio::test]
async fn mock_validates_signaling_headers() {
    let config = MockConfig { expected_account_id: Some(ACCOUNT.into()), ..MockConfig::default() };
    let server = MockServer::start(config).await.unwrap();
    let [auth, content_type, agent] = VALID_HEADERS;
    let account = ("chatgpt-account-id", ACCOUNT);

    assert_eq!(raw_post(&server, &[auth, content_type, agent, account], valid_offer_body()).await, 200);
    assert_eq!(raw_post(&server, &[content_type, agent, account], valid_offer_body()).await, 401);
    assert_eq!(
        raw_post(&server, &[("authorization", "Bearer "), content_type, agent, account], valid_offer_body()).await,
        401
    );
    assert_eq!(
        raw_post(&server, &[auth, ("content-type", "text/plain"), agent, account], valid_offer_body()).await,
        415
    );
    assert_eq!(raw_post(&server, &[auth, content_type, account], valid_offer_body()).await, 400);
    assert_eq!(raw_post(&server, &[auth, content_type, agent], valid_offer_body()).await, 403);
}

#[tokio::test]
async fn mock_refuses_malformed_offers() {
    let server = start().await;
    let empty_sdp = json!({ "session": {}, "transport": { "type": "webrtc", "sdp": " " } });
    let wrong_kind = json!({ "session": {}, "transport": { "type": "answer", "sdp": OFFER_SDP } });

    assert_eq!(raw_post(&server, &VALID_HEADERS, b"not json".to_vec()).await, 400);
    assert_eq!(raw_post(&server, &VALID_HEADERS, serde_json::to_vec(&empty_sdp).unwrap()).await, 400);
    assert_eq!(raw_post(&server, &VALID_HEADERS, serde_json::to_vec(&wrong_kind).unwrap()).await, 400);
    assert_eq!(raw_post(&server, &VALID_HEADERS, b"{}".to_vec()).await, 400);
    let positional = json!([{}, { "type": "webrtc", "sdp": OFFER_SDP }]);
    assert_eq!(raw_post(&server, &VALID_HEADERS, serde_json::to_vec(&positional).unwrap()).await, 400);
    let duplicate = br#"{"session":{},"session":{},"transport":{"type":"webrtc","sdp":"v=0"}}"#;
    assert_eq!(raw_post(&server, &VALID_HEADERS, duplicate.to_vec()).await, 400);
    let positional_transport = json!({ "session": {}, "transport": ["webrtc", OFFER_SDP] });
    assert_eq!(raw_post(&server, &VALID_HEADERS, serde_json::to_vec(&positional_transport).unwrap()).await, 400);
    let positional_session = json!({ "session": [], "transport": { "type": "webrtc", "sdp": OFFER_SDP } });
    assert_eq!(raw_post(&server, &VALID_HEADERS, serde_json::to_vec(&positional_session).unwrap()).await, 400);
}
