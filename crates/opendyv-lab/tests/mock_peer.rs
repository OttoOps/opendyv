use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use opendyv_auth::{AuthSource, Credentials};
use opendyv_lab::mock::{
    DEFAULT_SESSION_ID, Endpoint, Fault, MockConfig, MockPeer, MockServer, PeerAction, RequestOutcome, SIGNALING_PATH,
    SdpAnswerer,
};
use opendyv_protocol::{
    ClientEvent, CloseReason, CommandBody, CommandExecutionResult, CommandUpdate, CommandUpdateOp, OfferRequest,
    OfferTransport, ServerEvent, SkydiveAppBootstrap, TelemetryRecord, TelemetryReport,
};
use opendyv_transceiver::{PeerConfig, SessionConfig, SkydiveSession, TransceiverError, TransceiverPeer};
use serde_json::json;
use webrtc::peer_connection::RTCPeerConnectionState;

const TOKEN: &str = "synthetic-test-token";
const WAIT: Duration = Duration::from_secs(10);

fn creds() -> Credentials {
    Credentials { access_token: TOKEN.into(), account_id: Some("acct-synthetic".into()), source: AuthSource::EnvVar }
}

struct Lab {
    server: MockServer,
    peer: MockPeer,
}

impl Lab {
    async fn start(peer: MockPeer) -> Self {
        Self::start_with(MockConfig::default(), peer).await
    }

    async fn start_with(config: MockConfig, peer: MockPeer) -> Self {
        let config = MockConfig { answerer: Arc::new(peer.clone()), ..config };
        Self { server: MockServer::start(config).await.unwrap(), peer }
    }

    fn session_config(&self) -> SessionConfig {
        SessionConfig {
            signaling_url: Some(self.server.signaling_url()),
            peer: PeerConfig { ice_servers: vec![], loopback_only: true, ..PeerConfig::default() },
            session_created_timeout: WAIT,
            ..SessionConfig::default()
        }
    }

    async fn connect(&self) -> Result<SkydiveSession, TransceiverError> {
        SkydiveSession::connect(&creds(), self.session_config()).await
    }

    async fn shutdown(self) {
        self.peer.shutdown().await;
        self.server.shutdown().await;
    }
}

async fn next_event(session: &mut SkydiveSession) -> ServerEvent {
    tokio::time::timeout(WAIT, session.next_event()).await.expect("timed out waiting for a server event").unwrap()
}

fn update(op: CommandUpdateOp, id: &str, command: Option<CommandBody>, append: Option<&str>) -> CommandUpdate {
    CommandUpdate {
        op,
        id: id.into(),
        input_video_capture_ntp_ms: None,
        command,
        preview: None,
        append: append.map(Into::into),
        field: None,
        command_type: None,
    }
}

fn move_to(x: f64, y: f64) -> CommandBody {
    serde_json::from_value(json!({ "type": "move", "x": x, "y": y })).unwrap()
}

fn input_text(event: &ClientEvent) -> &str {
    match event {
        ClientEvent::InputTextAppend { text, .. } => text,
        other => panic!("expected input.text.append, got {other:?}"),
    }
}

#[tokio::test]
async fn connects_over_loopback_and_confirms_the_session() {
    let lab = Lab::start(MockPeer::new()).await;
    let session = lab.connect().await.unwrap();

    assert_eq!(session.session_id, DEFAULT_SESSION_ID);
    let offers = lab.server.requests_to(SIGNALING_PATH);
    assert_eq!(offers.len(), 1, "{offers:?}");
    assert_eq!(offers[0].outcome, RequestOutcome::Responded(200));
    assert_eq!(offers[0].header("authorization"), Some(format!("Bearer {TOKEN}").as_str()));
    let seen = lab.peer.observation();
    assert_eq!(seen.answered, 1);
    assert!(seen.channel_opened);
    assert!(seen.send_errors.is_empty(), "{:?}", seen.send_errors);

    session.close().await.unwrap();
    lab.shutdown().await;
}

#[tokio::test]
async fn text_prompts_reach_the_peer() {
    let lab = Lab::start(MockPeer::new()).await;
    let session = lab.connect().await.unwrap();

    session.send_text("open the synthetic notes app").await.unwrap();
    session.send_text("then close it").await.unwrap();

    assert_eq!(input_text(&lab.peer.wait_for_received(1, WAIT).await.unwrap()), "open the synthetic notes app");
    assert_eq!(input_text(&lab.peer.wait_for_received(2, WAIT).await.unwrap()), "then close it");
    session.close().await.unwrap();
    lab.shutdown().await;
}

#[tokio::test]
async fn scripted_commands_answer_a_prompt_and_results_reach_the_peer() {
    let lab = Lab::start(MockPeer::new()).await;
    let updates = vec![
        update(CommandUpdateOp::Begin, "cmd-1", None, None),
        update(CommandUpdateOp::Delta, "cmd-1", None, Some("move 10")),
        update(CommandUpdateOp::Ready, "cmd-1", Some(move_to(10.0, 20.0)), None),
        update(CommandUpdateOp::Begin, "cmd-2", None, None),
        update(CommandUpdateOp::Cancelled, "cmd-2", None, None),
    ];
    lab.peer.push_reply(vec![PeerAction::commands(7, updates.clone())]);
    let mut session = lab.connect().await.unwrap();

    session.send_text("move the pointer").await.unwrap();
    match next_event(&mut session).await {
        ServerEvent::ComputerCommands { batch_seq, updates: received } => {
            assert_eq!(batch_seq, Some(7));
            assert_eq!(received, updates);
        }
        other => panic!("expected computer.commands, got {other:?}"),
    }

    let result = CommandExecutionResult {
        command_id: "cmd-1".into(),
        ok: true,
        error: None,
        output: Some("synthetic".into()),
        timing: None,
    };
    session.send_command_results(Some(7), vec![result]).await.unwrap();
    session.send_nack(Some(8), "synthetic nack").await.unwrap();
    session.send_event(&ClientEvent::AnnotationsClear {}).await.unwrap();
    session.clear_audio().await.unwrap();
    let report = TelemetryReport {
        event_id: "evt-synthetic".into(),
        records: vec![TelemetryRecord { kind: "synthetic".into(), observed_at_ntp_ms: 1, data: json!({}) }],
    };
    session.send_event(&ClientEvent::TelemetryReport(report)).await.unwrap();

    let seen = lab.peer.wait_until(WAIT, |o| o.received.len() >= 6).await.unwrap();
    assert_eq!(input_text(&seen.received[0]), "move the pointer");
    match &seen.received[1] {
        ClientEvent::ComputerCommandResults { batch_seq, results } => {
            assert_eq!(*batch_seq, Some(7));
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].command_id, "cmd-1");
            assert!(results[0].ok);
        }
        other => panic!("expected computer.command.results, got {other:?}"),
    }
    assert!(
        matches!(&seen.received[2], ClientEvent::ComputerInputNack { batch_seq: Some(8), reason } if reason == "synthetic nack"),
        "{:?}",
        seen.received[2]
    );
    assert!(matches!(seen.received[3], ClientEvent::AnnotationsClear {}), "{:?}", seen.received[3]);
    assert!(matches!(seen.received[4], ClientEvent::AudioClear {}), "{:?}", seen.received[4]);
    assert!(
        matches!(&seen.received[5], ClientEvent::TelemetryReport(r) if r.event_id == "evt-synthetic"),
        "{:?}",
        seen.received[5]
    );
    assert!(seen.unparsed.is_empty(), "{:?}", seen.unparsed);
    session.close().await.unwrap();
    lab.shutdown().await;
}

#[tokio::test]
async fn prompts_without_a_scripted_reply_get_none() {
    let lab = Lab::start(MockPeer::new()).await;
    let mut session = lab.connect().await.unwrap();

    session.send_text("unscripted").await.unwrap();
    lab.peer.wait_for_received(1, WAIT).await.unwrap();
    lab.peer.act(vec![PeerAction::error("synthetic_marker", "after the prompt")]).await.unwrap();

    assert!(
        matches!(next_event(&mut session).await, ServerEvent::Error { code: Some(code), .. } if code == "synthetic_marker")
    );
    session.close().await.unwrap();
    lab.shutdown().await;
}

#[tokio::test]
async fn session_id_mismatch_fails_the_connect() {
    let lab = Lab::start(MockPeer::new()).await;
    lab.server.push_fault(Endpoint::Signaling, Fault::SessionIdMismatch);

    let err = lab.connect().await.err().expect("connect should fail on a session ID mismatch");
    match err {
        TransceiverError::SessionIdMismatch { expected, received } => {
            assert_eq!(expected, format!("{DEFAULT_SESSION_ID}-mismatch"));
            assert_eq!(received, DEFAULT_SESSION_ID);
        }
        other => panic!("expected SessionIdMismatch, got {other:?}"),
    }
    lab.shutdown().await;
}

#[tokio::test]
async fn server_error_before_session_created_fails_the_connect() {
    let peer = MockPeer::with_open_script(vec![PeerAction::error("synthetic_denied", "no session")]);
    let lab = Lab::start(peer).await;

    let err = lab.connect().await.err().expect("connect should fail on a server error");
    match err {
        TransceiverError::InvalidAnswer(message) => {
            assert!(message.contains("synthetic_denied"), "{message}");
        }
        other => panic!("expected InvalidAnswer, got {other:?}"),
    }
    lab.shutdown().await;
}

#[tokio::test]
async fn server_error_mid_session_reaches_the_event_stream() {
    let lab = Lab::start(MockPeer::new()).await;
    let mut session = lab.connect().await.unwrap();

    lab.peer.act(vec![PeerAction::error("synthetic_overload", "try again")]).await.unwrap();

    match next_event(&mut session).await {
        ServerEvent::Error { code, message } => {
            assert_eq!(code.as_deref(), Some("synthetic_overload"));
            assert_eq!(message.as_deref(), Some("try again"));
        }
        other => panic!("expected error, got {other:?}"),
    }
    session.send_text("still open").await.unwrap();
    assert_eq!(input_text(&lab.peer.wait_for_received(1, WAIT).await.unwrap()), "still open");
    session.close().await.unwrap();
    lab.shutdown().await;
}

#[tokio::test]
async fn session_closed_reaches_the_event_stream() {
    let lab = Lab::start(MockPeer::new()).await;
    let mut session = lab.connect().await.unwrap();

    lab.peer.act(vec![PeerAction::session_closed(CloseReason::Expired, "synthetic expiry")]).await.unwrap();

    match next_event(&mut session).await {
        ServerEvent::SessionClosed { reason, message } => {
            assert_eq!(reason, Some(CloseReason::Expired));
            assert_eq!(message.as_deref(), Some("synthetic expiry"));
        }
        other => panic!("expected session.closed, got {other:?}"),
    }
    session.close().await.unwrap();
    lab.shutdown().await;
}

async fn disconnected_session() -> (Lab, SkydiveSession) {
    let lab = Lab::start(MockPeer::new()).await;
    let session = lab.connect().await.unwrap();
    lab.peer.act(vec![PeerAction::Disconnect]).await.unwrap();
    let seen = lab
        .peer
        .wait_until(WAIT, |o| o.channel_closed && o.connection_state == Some(RTCPeerConnectionState::Closed))
        .await
        .unwrap();
    assert!(seen.send_errors.is_empty(), "{:?}", seen.send_errors);
    (lab, session)
}

async fn first_failed_send(session: &SkydiveSession) -> TransceiverError {
    tokio::time::timeout(WAIT, async {
        loop {
            match session.send_text("after the peer went away").await {
                Err(err) => break err,
                Ok(()) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .expect("sends kept succeeding after the peer went away")
}

#[tokio::test]
async fn peer_disconnect_makes_client_sends_fail() {
    let (lab, session) = disconnected_session().await;

    let failed = first_failed_send(&session).await;
    assert!(matches!(failed, TransceiverError::WebRtc(_)), "{failed:?}");
    assert!(lab.peer.act(vec![PeerAction::SessionCreated]).await.is_err());
    let _ = session.close().await;
    lab.shutdown().await;
}

#[tokio::test]
async fn peer_disconnect_ends_the_event_stream() {
    let (lab, mut session) = disconnected_session().await;

    let ended = tokio::time::timeout(WAIT, session.next_event()).await;
    assert!(matches!(ended, Ok(None)), "event stream did not end after the peer disconnected: {ended:?}");
    let _ = session.close().await;
    lab.shutdown().await;
}

#[tokio::test]
async fn peer_disconnect_signals_eof_even_with_buffered_non_terminal_events() {
    let lab = Lab::start(MockPeer::new()).await;
    let mut session = lab.connect().await.unwrap();

    // Queue non-terminal events before disconnecting without calling next_event().
    lab.peer
        .act(vec![
            PeerAction::error("buffered_1", "before disconnect"),
            PeerAction::error("buffered_2", "before disconnect"),
            PeerAction::Disconnect,
        ])
        .await
        .unwrap();
    lab.peer
        .wait_until(WAIT, |o| o.channel_closed && o.connection_state == Some(RTCPeerConnectionState::Closed))
        .await
        .unwrap();
    tokio::time::timeout(WAIT, session.wait_for_transport_closed())
        .await
        .expect("transport closed signal did not fire");

    let ended = tokio::time::timeout(WAIT, session.next_event()).await;
    assert!(matches!(ended, Ok(None)), "buffered events delayed disconnect EOF: {ended:?}");
    let _ = session.close().await;
    lab.shutdown().await;
}

#[tokio::test]
async fn peer_shutdown_closes_the_transport_and_refuses_later_offers() {
    let lab = Lab::start(MockPeer::new()).await;
    let session = lab.connect().await.unwrap();

    lab.peer.shutdown().await;

    let seen = lab.peer.observation();
    assert!(seen.channel_closed);
    assert_eq!(seen.connection_state, Some(RTCPeerConnectionState::Closed));
    let failed = first_failed_send(&session).await;
    assert!(matches!(failed, TransceiverError::WebRtc(_)), "{failed:?}");
    assert!(lab.peer.act(vec![PeerAction::SessionCreated]).await.is_err());
    let refused = lab.connect().await.err().expect("an offer after shutdown should fail");
    assert!(matches!(refused, TransceiverError::SignalingRejected { status: 500, .. }), "{refused:?}");
    assert_eq!(lab.peer.observation().answered, 1);
    let _ = session.close().await;
    lab.shutdown().await;
}

#[tokio::test]
async fn act_reaches_the_newest_session_still_open() {
    let lab = Lab::start(MockPeer::new()).await;
    let mut first = lab.connect().await.unwrap();
    let second = lab.connect().await.unwrap();

    second.close().await.unwrap();
    lab.peer.wait_until(WAIT, |o| o.channel_closed).await.unwrap();
    lab.peer.act(vec![PeerAction::error("synthetic_marker", "to the first session")]).await.unwrap();

    assert!(
        matches!(next_event(&mut first).await, ServerEvent::Error { code: Some(code), .. } if code == "synthetic_marker")
    );
    first.close().await.unwrap();
    lab.shutdown().await;
}

#[tokio::test]
async fn act_skips_a_session_still_connecting() {
    let lab = Lab::start(MockPeer::new()).await;
    let mut first = lab.connect().await.unwrap();
    let connecting =
        TransceiverPeer::create(PeerConfig { loopback_only: true, ..PeerConfig::default() }).await.unwrap();
    let sdp = connecting.create_offer_sdp(WAIT).await.unwrap();
    let offer = OfferRequest { session: SkydiveAppBootstrap::default(), transport: OfferTransport::offer(sdp) };
    lab.peer.answer(&offer, DEFAULT_SESSION_ID).await.unwrap();
    assert_eq!(lab.peer.observation().answered, 2);

    lab.peer.act(vec![PeerAction::error("synthetic_marker", "to the open session")]).await.unwrap();

    assert!(
        matches!(next_event(&mut first).await, ServerEvent::Error { code: Some(code), .. } if code == "synthetic_marker")
    );
    connecting.close().await.unwrap();
    first.close().await.unwrap();
    lab.shutdown().await;
}

#[tokio::test]
async fn shutdown_does_not_wait_on_an_answer_its_caller_stopped_polling() {
    let client = TransceiverPeer::create(PeerConfig { loopback_only: true, ..PeerConfig::default() }).await.unwrap();
    let sdp = client.create_offer_sdp(WAIT).await.unwrap();
    let offer = OfferRequest { session: SkydiveAppBootstrap::default(), transport: OfferTransport::offer(sdp) };
    let peer = MockPeer::new();
    let mut answer = peer.answer(&offer, DEFAULT_SESSION_ID);
    let first_poll = std::future::poll_fn(|cx| Poll::Ready(answer.as_mut().poll(cx).is_pending())).await;
    assert!(first_poll, "the answer finished on its first poll");

    tokio::time::timeout(WAIT, peer.shutdown()).await.expect("shutdown waited on the held answer");

    assert!(answer.await.is_err());
    assert_eq!(peer.observation().answered, 0);
    client.close().await.unwrap();
}

#[tokio::test]
async fn an_answer_dropped_after_its_peer_was_built_never_goes_live() {
    let client = TransceiverPeer::create(PeerConfig { loopback_only: true, ..PeerConfig::default() }).await.unwrap();
    let sdp = client.create_offer_sdp(WAIT).await.unwrap();
    let offer = OfferRequest { session: SkydiveAppBootstrap::default(), transport: OfferTransport::offer(sdp) };
    let peer = MockPeer::new();
    let mut answer = peer.answer(&offer, DEFAULT_SESSION_ID);
    let first_poll = std::future::poll_fn(|cx| Poll::Ready(answer.as_mut().poll(cx).is_pending())).await;
    assert!(first_poll, "the answer finished on its first poll");
    tokio::time::sleep(Duration::from_millis(500)).await;

    drop(answer);

    let refused = peer.act(vec![PeerAction::Disconnect]).await;
    assert!(refused.is_err(), "an abandoned answer's peer took an action");
    assert_eq!(peer.observation().answered, 0);
    tokio::time::timeout(WAIT, peer.shutdown()).await.expect("shutdown waited on the abandoned peer");
    client.close().await.unwrap();
}

#[tokio::test]
async fn shutdown_finishes_after_a_cancelled_call_and_when_called_concurrently() {
    let lab = Lab::start(MockPeer::new()).await;
    let first = lab.connect().await.unwrap();
    let second = lab.connect().await.unwrap();

    let _ = tokio::time::timeout(Duration::ZERO, lab.peer.shutdown()).await;
    tokio::join!(lab.peer.shutdown(), lab.peer.shutdown());

    let seen = lab.peer.observation();
    assert_eq!(seen.answered, 2);
    assert!(seen.channel_closed);
    assert_eq!(seen.connection_state, Some(RTCPeerConnectionState::Closed));
    for session in [&first, &second] {
        let failed = first_failed_send(session).await;
        assert!(matches!(failed, TransceiverError::WebRtc(_)), "{failed:?}");
    }
    let _ = first.close().await;
    let _ = second.close().await;
    lab.shutdown().await;
}

#[tokio::test]
async fn a_custom_session_id_reaches_both_the_answer_and_session_created() {
    let config = MockConfig { session_id: "sess_synthetic_custom".into(), ..MockConfig::default() };
    let lab = Lab::start_with(config, MockPeer::new()).await;

    let session = lab.connect().await.unwrap();

    assert_eq!(session.session_id, "sess_synthetic_custom");
    session.close().await.unwrap();
    lab.shutdown().await;
}

#[tokio::test]
async fn an_empty_sdp_fault_skips_the_peer() {
    let lab = Lab::start(MockPeer::new()).await;
    lab.server.push_fault(Endpoint::Signaling, Fault::EmptySdp);

    let err = lab.connect().await.err().expect("connect should fail on an empty SDP answer");

    assert!(matches!(err, TransceiverError::InvalidAnswer(_)), "{err:?}");
    assert_eq!(lab.peer.observation().answered, 0);
    lab.shutdown().await;
}
