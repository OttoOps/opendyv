use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use opendyv_lab::mock::{
    AnswerFuture, Endpoint, Fault, MockConfig, MockPeer, MockServer, PeerAction, SIGNALING_PATH, SdpAnswerer,
    TBO_PRIMARY_PATH, USAGE_PATH,
};
use opendyv_protocol::{CloseReason, OfferRequest};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::Command;

const TOKEN: &str = "synthetic-test-token";
const ACCOUNT: &str = "acct-synthetic";
const CLI_TIMEOUT: Duration = Duration::from_secs(20);

struct RecordingAnswerer {
    inner: MockPeer,
    models: Arc<Mutex<Vec<Option<String>>>>,
}

impl SdpAnswerer for RecordingAnswerer {
    fn answer<'a>(&'a self, offer: &'a OfferRequest, session_id: &'a str) -> AnswerFuture<'a> {
        self.models.lock().unwrap().push(offer.session.model.clone());
        self.inner.answer(offer, session_id)
    }
}

fn cli_command(args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_opendyv"));
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("RUST_LOG", "info")
        .env("OPENDYV_ACCESS_TOKEN", TOKEN)
        .env("OPENDYV_ACCOUNT_ID", ACCOUNT)
        .env_remove("OPENDYV_SIGNALING_URL")
        .env_remove("OPENDYV_BACKEND_URL")
        .env_remove("CODEX_HOME")
        .env_remove("CODEX_CLI_PATH");
    cmd
}

async fn run_cli(args: &[&str]) -> std::process::Output {
    let child = cli_command(args).spawn().expect("failed to spawn opendyv");
    tokio::time::timeout(CLI_TIMEOUT, child.wait_with_output())
        .await
        .expect("opendyv CLI timed out")
        .expect("failed to wait on opendyv")
}

fn assert_no_secrets(output: &std::process::Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stdout.contains(TOKEN), "stdout leaked access token:\n{stdout}");
    assert!(!stderr.contains(TOKEN), "stderr leaked access token:\n{stderr}");
    assert!(!stdout.contains(ACCOUNT), "stdout leaked account_id:\n{stdout}");
    assert!(!stderr.contains(ACCOUNT), "stderr leaked account_id:\n{stderr}");
}

#[tokio::test]
async fn run_discovers_primary_url_and_default_model_from_tbo_primary() {
    let models = Arc::new(Mutex::new(Vec::new()));
    let peer = MockPeer::with_open_script(vec![
        PeerAction::SessionCreated,
        PeerAction::session_closed(CloseReason::ServerClosed, "done"),
    ]);
    let answerer = Arc::new(RecordingAnswerer { inner: peer.clone(), models: Arc::clone(&models) });
    let server = MockServer::start(MockConfig {
        expected_token: Some(TOKEN.into()),
        expected_account_id: Some(ACCOUNT.into()),
        answerer,
        ..MockConfig::default()
    })
    .await
    .unwrap();

    let output = run_cli(&[
        "run",
        "--backend-url",
        &server.backend_base_url(),
        "--no-ice-servers",
        "--no-video",
        "--no-audio",
        "--dry-run",
    ])
    .await;

    assert!(
        output.status.success(),
        "opendyv run failed: {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert_no_secrets(&output);
    assert_eq!(server.requests_to(TBO_PRIMARY_PATH).len(), 1);
    assert_eq!(server.requests_to(SIGNALING_PATH).len(), 1);
    assert_eq!(*models.lock().unwrap(), vec![Some("synthetic-model".to_string())]);

    peer.shutdown().await;
    server.shutdown().await;
}

#[tokio::test]
async fn run_preserves_explicit_model_over_discovered_default_model() {
    let models = Arc::new(Mutex::new(Vec::new()));
    let peer = MockPeer::with_open_script(vec![
        PeerAction::SessionCreated,
        PeerAction::session_closed(CloseReason::ServerClosed, "done"),
    ]);
    let answerer = Arc::new(RecordingAnswerer { inner: peer.clone(), models: Arc::clone(&models) });
    let server = MockServer::start(MockConfig { answerer, ..MockConfig::default() }).await.unwrap();

    let output = run_cli(&[
        "run",
        "--backend-url",
        &server.backend_base_url(),
        "--model",
        "explicit-override-model",
        "--no-ice-servers",
        "--no-video",
        "--no-audio",
        "--dry-run",
    ])
    .await;

    assert!(
        output.status.success(),
        "opendyv run failed: {:?}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    assert_no_secrets(&output);
    assert_eq!(server.requests_to(TBO_PRIMARY_PATH).len(), 1);
    assert_eq!(*models.lock().unwrap(), vec![Some("explicit-override-model".to_string())]);

    peer.shutdown().await;
    server.shutdown().await;
}

#[tokio::test]
async fn run_skips_tbo_primary_discovery_when_signaling_url_is_set() {
    let peer = MockPeer::with_open_script(vec![
        PeerAction::SessionCreated,
        PeerAction::session_closed(CloseReason::ServerClosed, "done"),
    ]);
    let server =
        MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..MockConfig::default() }).await.unwrap();
    // If discovery were attempted, this fault would abort the run.
    server.push_fault(Endpoint::TboPrimary, Fault::Status(403));

    let output = run_cli(&[
        "run",
        "--backend-url",
        &server.backend_base_url(),
        "--signaling-url",
        &server.signaling_url(),
        "--no-ice-servers",
        "--no-video",
        "--no-audio",
        "--dry-run",
    ])
    .await;

    assert!(
        output.status.success(),
        "opendyv run failed: {:?}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    assert_no_secrets(&output);
    assert!(server.requests_to(TBO_PRIMARY_PATH).is_empty());
    assert_eq!(server.requests_to(SIGNALING_PATH).len(), 1);

    peer.shutdown().await;
    server.shutdown().await;
}

#[tokio::test]
async fn run_no_discovery_skips_tbo_primary_without_signaling_url() {
    let server = MockServer::start(MockConfig::default()).await.unwrap();
    // Loopback backend bypasses proxies, so if --no-discovery failed to bypass discovery
    // this 403 fault would be hit and recorded.
    server.push_fault(Endpoint::TboPrimary, Fault::Status(403));

    // Offline local proxy trap: accepts the default-target signaling connect attempt and closes it
    // immediately so no traffic ever leaves loopback.
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let proxy_hits_bg = Arc::clone(&proxy_hits);
    let proxy_task = tokio::spawn(async move {
        if let Ok((mut stream, _)) = proxy_listener.accept().await {
            proxy_hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf).await;
            let _ =
                stream.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        }
    });

    let mut cmd = cli_command(&[
        "run",
        "--backend-url",
        &server.backend_base_url(),
        "--no-discovery",
        "--no-ice-servers",
        "--no-video",
        "--no-audio",
        "--dry-run",
    ]);
    cmd.env("HTTPS_PROXY", format!("http://{proxy_addr}"))
        .env("ALL_PROXY", format!("http://{proxy_addr}"))
        .env("NO_PROXY", "");
    let child = cmd.spawn().expect("failed to spawn opendyv");
    let output = tokio::time::timeout(CLI_TIMEOUT, child.wait_with_output())
        .await
        .expect("opendyv CLI timed out")
        .expect("failed to wait on opendyv");

    let _ = tokio::time::timeout(Duration::from_secs(2), proxy_task).await;

    assert!(!output.status.success(), "expected offline proxy trap failure");
    assert_no_secrets(&output);
    assert!(server.requests_to(TBO_PRIMARY_PATH).is_empty(), "--no-discovery must skip tbo/primary");
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 1, "expected signaling attempt to reach offline proxy trap");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("403 Forbidden"), "tbo/primary 403 must not have been hit:\n{stderr}");

    server.shutdown().await;
}

struct EchoErrorServer {
    origin: String,
    served: Arc<AtomicUsize>,
    handle: tokio::task::JoinHandle<()>,
}

impl EchoErrorServer {
    async fn start(status_line: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = Arc::new(AtomicUsize::new(0));
        let served_bg = Arc::clone(&served);
        let handle = tokio::spawn(async move {
            let body = format!(
                r#"{{"error":{{"message":"echo plain {TOKEN} escaped \u0073ynthetic-test-token acct {ACCOUNT}"}}}}"#
            );
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                served_bg.fetch_add(1, Ordering::SeqCst);
            }
        });
        Self { origin: format!("http://{addr}"), served, handle }
    }

    fn stop(self) -> usize {
        self.handle.abort();
        self.served.load(Ordering::SeqCst)
    }
}

#[tokio::test]
async fn cli_redacts_echoed_credentials_in_401_403_429_responses_across_run_and_probe() {
    for (status_line, label, hint) in [
        ("401 Unauthorized", "401 Unauthorized", "opendyv auth login"),
        ("403 Forbidden", "403 Forbidden", "OPENDYV_ACCOUNT_ID"),
        ("429 Too Many Requests", "429 Too Many Requests", "Wait before retrying"),
    ] {
        // 1. opendyv run discovery rejection echoing credentials.
        let server = EchoErrorServer::start(status_line).await;
        let run_disc = run_cli(&[
            "run",
            "--backend-url",
            &format!("{}/backend-api", server.origin),
            "--no-ice-servers",
            "--no-video",
            "--no-audio",
            "--dry-run",
        ])
        .await;
        assert_eq!(server.stop(), 1);
        assert!(!run_disc.status.success());
        assert_no_secrets(&run_disc);
        let stderr = String::from_utf8_lossy(&run_disc.stderr);
        assert!(stderr.contains(label) && stderr.contains(hint) && stderr.contains("<redacted>"), "{stderr}");

        // 2. opendyv run direct signaling rejection echoing credentials.
        let server = EchoErrorServer::start(status_line).await;
        let run_sig = run_cli(&[
            "run",
            "--signaling-url",
            &format!("{}/realtime/sd", server.origin),
            "--no-ice-servers",
            "--no-video",
            "--no-audio",
            "--dry-run",
        ])
        .await;
        assert_eq!(server.stop(), 1);
        assert!(!run_sig.status.success());
        assert_no_secrets(&run_sig);
        let stderr = String::from_utf8_lossy(&run_sig.stderr);
        assert!(stderr.contains(label) && stderr.contains(hint) && stderr.contains("<redacted>"), "{stderr}");

        // 3. opendyv probe rejecting both tbo/primary and wham/usage while echoing credentials.
        let server = EchoErrorServer::start(status_line).await;
        let probe = run_cli(&["probe", "--backend-url", &format!("{}/backend-api", server.origin)]).await;
        assert_eq!(server.stop(), 2, "probe must query both tbo/primary and wham/usage");
        assert!(!probe.status.success());
        assert_no_secrets(&probe);
        let stdout = String::from_utf8_lossy(&probe.stdout);
        let tbo_line =
            stdout.lines().find(|line| line.starts_with("tbo/primary error:")).unwrap_or_else(|| panic!("{stdout}"));
        let usage_line =
            stdout.lines().find(|line| line.starts_with("wham/usage error:")).unwrap_or_else(|| panic!("{stdout}"));
        for line in [tbo_line, usage_line] {
            assert!(line.contains(label) && line.contains(hint) && line.contains("<redacted>"), "{line}");
        }
    }
}

#[tokio::test]
async fn run_reports_redacted_actionable_errors_on_tbo_primary_401_403_429() {
    let server = MockServer::start(MockConfig::default()).await.unwrap();

    for (status, expected_status_label, expected_hint) in [
        (401u16, "401 Unauthorized", "opendyv auth login"),
        (403u16, "403 Forbidden", "OPENDYV_ACCOUNT_ID"),
        (429u16, "429 Too Many Requests", "Wait before retrying"),
    ] {
        server.push_fault(Endpoint::TboPrimary, Fault::Status(status));

        let output = run_cli(&[
            "run",
            "--backend-url",
            &server.backend_base_url(),
            "--no-ice-servers",
            "--no-video",
            "--no-audio",
            "--dry-run",
        ])
        .await;

        assert!(!output.status.success(), "expected failure for HTTP {status}");
        assert_no_secrets(&output);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected_status_label), "missing {expected_status_label} in stderr:\n{stderr}");
        assert!(stderr.contains(expected_hint), "missing {expected_hint} in stderr:\n{stderr}");
        assert!(stderr.contains("--signaling-url"), "missing --signaling-url hint in stderr:\n{stderr}");
        assert!(
            !stderr.contains("--no-discovery"),
            "custom backend error must not suggest bare --no-discovery:\n{stderr}"
        );
        assert!(!stderr.contains("/backend-api/tbo/primary"), "custom backend path must not be logged:\n{stderr}");
    }

    assert!(server.requests_to(SIGNALING_PATH).is_empty(), "signaling must not be contacted after 401/403/429");
    server.shutdown().await;
}

#[tokio::test]
async fn run_reports_redacted_actionable_errors_on_signaling_401_403_429() {
    let server = MockServer::start(MockConfig::default()).await.unwrap();

    for (status, expected_status_label, expected_hint) in [
        (401u16, "401 Unauthorized", "opendyv auth login"),
        (403u16, "403 Forbidden", "OPENDYV_ACCOUNT_ID"),
        (429u16, "429 Too Many Requests", "Wait before retrying"),
    ] {
        server.push_fault(Endpoint::Signaling, Fault::Status(status));

        let output = run_cli(&[
            "run",
            "--signaling-url",
            &server.signaling_url(),
            "--no-ice-servers",
            "--no-video",
            "--no-audio",
            "--dry-run",
        ])
        .await;

        assert!(!output.status.success(), "expected failure for signaling HTTP {status}");
        assert_no_secrets(&output);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected_status_label), "missing {expected_status_label} in stderr:\n{stderr}");
        assert!(stderr.contains(expected_hint), "missing {expected_hint} in stderr:\n{stderr}");
    }

    server.shutdown().await;
}

#[tokio::test]
async fn probe_surfaces_plan_rate_limit_entitlement_and_error_hints_without_leaking_secrets() {
    // 1. Healthy tbo/primary + usage with window metrics and credits.
    let healthy_server = MockServer::start(MockConfig {
        usage: json!({
            "plan_type": "pro",
            "rate_limit": {
                "limit_reached": false,
                "primary_window": { "used_percent": 35, "reset_after_seconds": 900 }
            },
            "credits": { "has_credits": true, "unlimited": false }
        }),
        ..MockConfig::default()
    })
    .await
    .unwrap();

    let healthy = run_cli(&["probe", "--backend-url", &healthy_server.backend_base_url()]).await;
    assert!(healthy.status.success(), "stderr: {}", String::from_utf8_lossy(&healthy.stderr));
    assert_no_secrets(&healthy);
    let stdout = String::from_utf8_lossy(&healthy.stdout);
    assert!(stdout.contains("Primary URL   :"), "{stdout}");
    assert!(stdout.contains("Default model : synthetic-model"), "{stdout}");
    assert!(stdout.contains("Plan          : pro"), "{stdout}");
    assert!(stdout.contains("Rate limit    : ok (used=35%, resets in 900s)"), "{stdout}");
    assert!(stdout.contains("Credits       : available"), "{stdout}");
    assert!(stdout.contains("Entitlement hint:"), "{stdout}");
    assert_eq!(healthy_server.requests_to(TBO_PRIMARY_PATH).len(), 1);
    assert_eq!(healthy_server.requests_to(USAGE_PATH).len(), 1);
    healthy_server.shutdown().await;

    // 2. tbo/primary 403 + wham/usage rate-limited.
    let limited_server = MockServer::start(MockConfig {
        usage: json!({
            "plan_type": "plus",
            "rate_limit": {
                "limit_reached": true,
                "primary_window": { "used_percent": 100, "reset_after_seconds": 180 }
            }
        }),
        ..MockConfig::default()
    })
    .await
    .unwrap();
    limited_server.push_fault(Endpoint::TboPrimary, Fault::Status(403));

    let limited = run_cli(&["probe", "--backend-url", &limited_server.backend_base_url()]).await;
    assert!(!limited.status.success(), "stderr: {}", String::from_utf8_lossy(&limited.stderr));
    assert_no_secrets(&limited);
    let limited_out = String::from_utf8_lossy(&limited.stdout);
    assert!(limited_out.contains("403 Forbidden"), "{limited_out}");
    assert!(limited_out.contains("Rate-limit hint:"), "{limited_out}");
    assert!(limited_out.contains("resets in 180s"), "{limited_out}");
    assert!(limited_out.contains("Entitlement hint:"), "{limited_out}");
    limited_server.shutdown().await;

    // 3. tbo/primary 401 + wham/usage 429.
    let fault_server = MockServer::start(MockConfig::default()).await.unwrap();
    fault_server.push_fault(Endpoint::TboPrimary, Fault::Status(401));
    fault_server.push_fault(Endpoint::Usage, Fault::Status(429));

    let faulted = run_cli(&["probe", "--backend-url", &fault_server.backend_base_url()]).await;
    assert!(!faulted.status.success(), "stderr: {}", String::from_utf8_lossy(&faulted.stderr));
    assert_no_secrets(&faulted);
    let faulted_out = String::from_utf8_lossy(&faulted.stdout);
    assert!(faulted_out.contains("401 Unauthorized"), "{faulted_out}");
    assert!(faulted_out.contains("opendyv auth login"), "{faulted_out}");
    assert!(faulted_out.contains("429 Too Many Requests"), "{faulted_out}");
    assert!(faulted_out.contains("Wait before retrying"), "{faulted_out}");
    fault_server.shutdown().await;
}
