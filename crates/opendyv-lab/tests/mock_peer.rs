use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use opendyv_auth::{AuthSource, Credentials};
use opendyv_lab::mock::{
    AnswerFuture, DEFAULT_SESSION_ID, Endpoint, Fault, MockConfig, MockPeer, MockServer, PeerAction, RequestOutcome,
    SIGNALING_PATH, SdpAnswerer,
};
use opendyv_protocol::{
    ClientEvent, CloseReason, CommandBody, CommandExecutionResult, CommandKind, CommandUpdate, CommandUpdateOp,
    OfferRequest, OfferTransport, ServerEvent, SkydiveAppBootstrap, TelemetryRecord, TelemetryReport,
};
use opendyv_transceiver::{PeerConfig, SessionConfig, SkydiveSession, TransceiverError, TransceiverPeer};
use serde_json::json;
use webrtc::peer_connection::{RTCIceConnectionState, RTCPeerConnectionState};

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
        ClientEvent::ComputerCommandResults { event_id, results, .. } => {
            assert!(!event_id.is_empty());
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].command_id, "cmd-1");
            assert!(results[0].ok);
        }
        other => panic!("expected computer.command.results, got {other:?}"),
    }
    assert!(
        matches!(&seen.received[2], ClientEvent::ComputerInputNack { event_id, reason, .. } if !event_id.is_empty() && reason == "synthetic nack"),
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
async fn server_error_then_disconnect_during_startup_preserves_error() {
    let peer = MockPeer::with_open_script(vec![
        PeerAction::error("synthetic_denied", &format!("quota exhausted for {TOKEN}")),
        PeerAction::Disconnect,
    ]);
    let lab = Lab::start(peer).await;

    let err = tokio::time::timeout(WAIT, lab.connect())
        .await
        .expect("connect hung on startup error followed by disconnect")
        .err()
        .expect("connect should fail on startup server error");
    match err {
        TransceiverError::InvalidAnswer(message) => {
            assert!(message.contains("synthetic_denied"), "{message}");
            assert!(message.contains("quota exhausted for <redacted>"), "{message}");
            assert!(!message.contains(TOKEN), "startup error leaked bearer token: {message}");
        }
        other => panic!("expected InvalidAnswer carrying startup error, got {other:?}"),
    }
    lab.peer
        .wait_until(WAIT, |o| o.channel_closed && o.connection_state == Some(RTCPeerConnectionState::Closed))
        .await
        .expect("peer should be closed after startup error and disconnect");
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

    // Queue non-diagnostic, non-terminal events before disconnecting without calling next_event().
    lab.peer
        .act(vec![
            PeerAction::Event(ServerEvent::ComputerLabelUpdated {
                label_id: Some("lbl-1".into()),
                title: Some("working".into()),
            }),
            PeerAction::commands(1, vec![update(CommandUpdateOp::Ready, "cmd-1", Some(move_to(10.0, 20.0)), None)]),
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
async fn peer_disconnect_preserves_buffered_error_diagnostic_once_then_reaches_eof() {
    let lab = Lab::start(MockPeer::new()).await;
    let mut session = lab.connect().await.unwrap();

    lab.peer
        .act(vec![
            PeerAction::Event(ServerEvent::ComputerLabelUpdated {
                label_id: Some("lbl-1".into()),
                title: Some("before error".into()),
            }),
            PeerAction::error("synthetic_disconnect_err", "upstream failed"),
            PeerAction::commands(2, vec![update(CommandUpdateOp::Ready, "cmd-2", Some(move_to(20.0, 30.0)), None)]),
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

    match next_event(&mut session).await {
        ServerEvent::Error { code, message } => {
            assert_eq!(code.as_deref(), Some("synthetic_disconnect_err"));
            assert_eq!(message.as_deref(), Some("upstream failed"));
        }
        other => panic!("expected buffered error diagnostic, got {other:?}"),
    }
    let ended = tokio::time::timeout(WAIT, session.next_event()).await;
    assert!(matches!(ended, Ok(None)), "event stream did not reach EOF after draining error: {ended:?}");
    let _ = session.close().await;
    lab.shutdown().await;
}

#[tokio::test]
async fn peer_disconnect_preserves_buffered_error_and_session_closed_once_then_reaches_eof() {
    let lab = Lab::start(MockPeer::new()).await;
    let mut session = lab.connect().await.unwrap();

    lab.peer
        .act(vec![
            PeerAction::Event(ServerEvent::ComputerLabelUpdated {
                label_id: Some("lbl-1".into()),
                title: Some("before diagnostics".into()),
            }),
            PeerAction::error("synthetic_before_close", &format!("details {TOKEN}")),
            PeerAction::commands(3, vec![update(CommandUpdateOp::Ready, "cmd-3", Some(move_to(30.0, 40.0)), None)]),
            PeerAction::session_closed(CloseReason::Expired, &format!("session timed out {TOKEN}")),
            PeerAction::Event(ServerEvent::ComputerLabelUpdated {
                label_id: Some("lbl-2".into()),
                title: Some("trailing".into()),
            }),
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

    match next_event(&mut session).await {
        ServerEvent::Error { code, message } => {
            assert_eq!(code.as_deref(), Some("synthetic_before_close"));
            assert_eq!(message.as_deref(), Some("details <redacted>"));
        }
        other => panic!("expected buffered error diagnostic first, got {other:?}"),
    }
    match next_event(&mut session).await {
        ServerEvent::SessionClosed { reason, message } => {
            assert_eq!(reason, Some(CloseReason::Expired));
            assert_eq!(message.as_deref(), Some("session timed out <redacted>"));
        }
        other => panic!("expected buffered session.closed diagnostic second, got {other:?}"),
    }
    let ended = tokio::time::timeout(WAIT, session.next_event()).await;
    assert!(matches!(ended, Ok(None)), "event stream did not reach EOF after draining diagnostics: {ended:?}");
    let ended_again = tokio::time::timeout(WAIT, session.next_event()).await;
    assert!(matches!(ended_again, Ok(None)), "subsequent next_event must stay at EOF: {ended_again:?}");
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

struct ShutdownAfterAnswer(MockPeer);

impl SdpAnswerer for ShutdownAfterAnswer {
    fn answer<'a>(&'a self, offer: &'a OfferRequest, session_id: &'a str) -> AnswerFuture<'a> {
        let peer = self.0.clone();
        let offer = offer.clone();
        let session_id = session_id.to_string();
        Box::pin(async move {
            let sdp = peer.answer(&offer, &session_id).await?;
            peer.shutdown().await;
            Ok(sdp)
        })
    }
}

fn fast_ice_failure_peer_config() -> PeerConfig {
    PeerConfig {
        ice_servers: vec![],
        loopback_only: true,
        ice_disconnected_timeout: Some(Duration::from_millis(150)),
        ice_failed_timeout: Some(Duration::from_millis(150)),
        ice_keepalive_interval: Some(Duration::from_millis(50)),
        ..PeerConfig::default()
    }
}

#[tokio::test]
async fn wait_for_data_channel_open_handles_already_open_and_already_closed() {
    let peer = MockPeer::new();
    let mut client =
        TransceiverPeer::create(PeerConfig { loopback_only: true, ..PeerConfig::default() }).await.unwrap();
    let mut events = client.take_event_receiver().unwrap();
    let sdp = client.create_offer_sdp(WAIT).await.unwrap();
    let offer = OfferRequest { session: SkydiveAppBootstrap::default(), transport: OfferTransport::offer(sdp) };
    let answer = peer.answer(&offer, DEFAULT_SESSION_ID).await.unwrap();
    client.apply_answer_sdp(answer).await.unwrap();

    // Wait until the DataChannel is already open and has delivered session.created BEFORE calling
    // wait_for_data_channel_open(), exercising the immediate-open path.
    let first = tokio::time::timeout(WAIT, events.recv())
        .await
        .expect("timed out waiting for session.created")
        .expect("event stream ended before session.created");
    assert!(matches!(first, ServerEvent::SessionCreated { .. }), "{first:?}");
    peer.wait_until(WAIT, |o| o.channel_opened).await.unwrap();

    tokio::time::timeout(Duration::from_secs(1), client.wait_for_data_channel_open(Duration::ZERO))
        .await
        .expect("wait_for_data_channel_open hung when channel was already open")
        .unwrap();

    // Closing transitions lifecycle state to closed, ends the event stream, and makes subsequent
    // wait_for_data_channel_open calls fail immediately without waiting for the timeout.
    client.close().await.unwrap();
    assert_eq!(client.connection_state(), RTCPeerConnectionState::Closed);
    assert_eq!(client.ice_connection_state(), RTCIceConnectionState::Closed);
    let ended = tokio::time::timeout(Duration::from_secs(1), events.recv()).await;
    assert!(matches!(ended, Ok(None)), "event stream did not end after client.close(): {ended:?}");
    let open_err =
        tokio::time::timeout(Duration::from_secs(1), client.wait_for_data_channel_open(Duration::from_secs(15)))
            .await
            .expect("wait_for_data_channel_open hung after close")
            .unwrap_err();
    assert!(matches!(open_err, TransceiverError::DataChannelClosed), "{open_err:?}");
    peer.wait_until(WAIT, |o| o.channel_closed).await.unwrap();
    peer.shutdown().await;
}

#[tokio::test]
async fn peer_shutdown_ends_the_event_stream() {
    let lab = Lab::start(MockPeer::new()).await;
    let mut session = lab.connect().await.unwrap();

    lab.peer.shutdown().await;

    let ended = tokio::time::timeout(WAIT, session.next_event()).await;
    assert!(matches!(ended, Ok(None)), "event stream did not end after peer shutdown: {ended:?}");
    let _ = session.close().await;
    lab.shutdown().await;
}

#[tokio::test]
async fn ice_failure_wakes_wait_for_data_channel_open_and_ends_event_stream() {
    let peer = MockPeer::new();
    let mut client = TransceiverPeer::create(fast_ice_failure_peer_config()).await.unwrap();
    let mut events = client.take_event_receiver().unwrap();
    let sdp = client.create_offer_sdp(WAIT).await.unwrap();
    let offer = OfferRequest { session: SkydiveAppBootstrap::default(), transport: OfferTransport::offer(sdp) };
    let answer = peer.answer(&offer, DEFAULT_SESSION_ID).await.unwrap();
    // Shut down the mock peer before applying the answer so ICE checks target a dead endpoint and fail.
    peer.shutdown().await;
    client.apply_answer_sdp(answer).await.unwrap();

    // Must wake promptly with a connection failure rather than waiting out the 15s open timeout.
    let err = tokio::time::timeout(Duration::from_secs(5), client.wait_for_data_channel_open(Duration::from_secs(15)))
        .await
        .expect("wait_for_data_channel_open hung instead of waking on ICE/peer failure")
        .unwrap_err();
    assert!(matches!(err, TransceiverError::ConnectionFailed(_)), "{err:?}");
    assert_eq!(client.ice_connection_state(), RTCIceConnectionState::Failed);
    assert_eq!(client.connection_state(), RTCPeerConnectionState::Failed);

    let ended = tokio::time::timeout(Duration::from_secs(2), events.recv()).await;
    assert!(matches!(ended, Ok(None)), "event stream did not end on ICE/peer failure: {ended:?}");
    client.close().await.unwrap();
}

#[tokio::test]
async fn connect_wakes_promptly_on_ice_failure() {
    let peer = MockPeer::new();
    let config = MockConfig { answerer: Arc::new(ShutdownAfterAnswer(peer)), ..MockConfig::default() };
    let server = MockServer::start(config).await.unwrap();
    let session_cfg = SessionConfig {
        signaling_url: Some(server.signaling_url()),
        peer: PeerConfig { channel_open_timeout: Duration::from_secs(15), ..fast_ice_failure_peer_config() },
        session_created_timeout: Duration::from_secs(15),
        ..SessionConfig::default()
    };

    let err = tokio::time::timeout(Duration::from_secs(5), SkydiveSession::connect(&creds(), session_cfg))
        .await
        .expect("connect hung instead of failing promptly on ICE failure")
        .err()
        .expect("connect should fail when ICE fails");
    assert!(matches!(err, TransceiverError::ConnectionFailed(_)), "{err:?}");
    server.shutdown().await;
}

#[tokio::test]
async fn remote_disconnect_before_session_created_fails_connect_promptly() {
    let lab = Lab::start(MockPeer::with_open_script(vec![PeerAction::Disconnect])).await;
    let mut cfg = lab.session_config();
    cfg.peer.channel_open_timeout = Duration::from_secs(15);
    cfg.session_created_timeout = Duration::from_secs(15);

    let err = tokio::time::timeout(Duration::from_secs(5), SkydiveSession::connect(&creds(), cfg))
        .await
        .expect("connect hung instead of failing promptly when remote peer disconnected")
        .err()
        .expect("connect should fail when remote peer disconnects before session.created");
    assert!(matches!(err, TransceiverError::DataChannelClosed | TransceiverError::ConnectionFailed(_)), "{err:?}");
    lab.shutdown().await;
}

#[tokio::test]
async fn connect_closes_peer_on_session_created_timeout() {
    let lab = Lab::start(MockPeer::with_open_script(vec![])).await;
    let mut cfg = lab.session_config();
    cfg.session_created_timeout = Duration::from_millis(200);

    let err = SkydiveSession::connect(&creds(), cfg)
        .await
        .err()
        .expect("connect should time out when session.created never arrives");
    assert!(matches!(err, TransceiverError::Timeout(_)), "{err:?}");

    let seen = lab
        .peer
        .wait_until(WAIT, |o| o.channel_closed && o.connection_state == Some(RTCPeerConnectionState::Closed))
        .await
        .expect("connect timeout left the WebRTC peer open");
    assert!(seen.channel_closed);
    lab.shutdown().await;
}

#[tokio::test]
async fn connect_closes_peer_on_session_id_mismatch_and_server_error() {
    // SessionIdMismatch closes the peer before returning Err.
    let lab = Lab::start(MockPeer::new()).await;
    lab.server.push_fault(Endpoint::Signaling, Fault::SessionIdMismatch);
    let err = lab.connect().await.err().expect("connect should fail on session ID mismatch");
    assert!(matches!(err, TransceiverError::SessionIdMismatch { .. }), "{err:?}");
    lab.peer
        .wait_until(WAIT, |o| o.channel_closed && o.connection_state == Some(RTCPeerConnectionState::Closed))
        .await
        .expect("SessionIdMismatch error left the WebRTC peer open");
    lab.shutdown().await;

    // Server error before session.created also closes the peer before returning Err.
    let lab = Lab::start(MockPeer::with_open_script(vec![PeerAction::error("synthetic_denied", "no session")])).await;
    let err = lab.connect().await.err().expect("connect should fail on server error");
    assert!(matches!(err, TransceiverError::InvalidAnswer(_)), "{err:?}");
    lab.peer
        .wait_until(WAIT, |o| o.channel_closed && o.connection_state == Some(RTCPeerConnectionState::Closed))
        .await
        .expect("server error during connect left the WebRTC peer open");
    lab.shutdown().await;
}

#[tokio::test]
async fn normal_session_close_closes_peer_and_ends_event_stream() {
    let lab = Lab::start(MockPeer::new()).await;
    let mut session = lab.connect().await.unwrap();

    session.close().await.unwrap();

    assert_eq!(session.connection_state(), RTCPeerConnectionState::Closed);
    assert_eq!(session.ice_connection_state(), RTCIceConnectionState::Closed);
    let ended = tokio::time::timeout(Duration::from_secs(1), session.next_event()).await;
    assert!(matches!(ended, Ok(None)), "event stream did not end after session.close(): {ended:?}");
    lab.peer
        .wait_until(WAIT, |o| o.channel_closed && o.connection_state == Some(RTCPeerConnectionState::Closed))
        .await
        .expect("normal session.close() did not close remote peer connection");
    lab.shutdown().await;
}

#[tokio::test]
async fn backpressured_event_queue_detects_remote_disconnect_and_fails_readiness() {
    let peer = MockPeer::new();
    let mut client =
        TransceiverPeer::create(PeerConfig { loopback_only: true, ..PeerConfig::default() }).await.unwrap();
    let mut events = client.take_event_receiver().unwrap();
    let sdp = client.create_offer_sdp(WAIT).await.unwrap();
    let offer = OfferRequest { session: SkydiveAppBootstrap::default(), transport: OfferTransport::offer(sdp) };
    let answer = peer.answer(&offer, DEFAULT_SESSION_ID).await.unwrap();
    client.apply_answer_sdp(answer).await.unwrap();
    client.wait_for_data_channel_open(WAIT).await.unwrap();
    peer.wait_until(WAIT, |o| o.channel_opened).await.unwrap();

    // Fill the bounded inbound event queue without draining `events`, send a trailing
    // `session.closed`, then disconnect from MockPeer.
    let mut burst: Vec<PeerAction> = (0..269).map(|_| PeerAction::error("synthetic_burst", "fill")).collect();
    burst.push(PeerAction::session_closed(CloseReason::ServerClosed, "done"));
    peer.act(burst).await.unwrap();
    tokio::time::timeout(WAIT, async {
        while events.len() < events.max_capacity() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("inbound event queue never reached capacity");
    tokio::time::sleep(Duration::from_millis(20)).await;
    peer.act(vec![PeerAction::Disconnect]).await.unwrap();
    peer.wait_until(WAIT, |o| o.channel_closed).await.unwrap();

    let open_err = tokio::time::timeout(WAIT, async {
        loop {
            match client.wait_for_data_channel_open(Duration::from_secs(15)).await {
                Err(err) => break err,
                Ok(()) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("wait_for_data_channel_open kept returning Ok(()) after remote disconnect");
    assert!(
        matches!(open_err, TransceiverError::DataChannelClosed | TransceiverError::ConnectionFailed(_)),
        "{open_err:?}"
    );

    let mut drained = 0usize;
    let mut last = None;
    let ended = tokio::time::timeout(WAIT, async {
        while let Some(ev) = events.recv().await {
            drained += 1;
            last = Some(ev);
        }
    })
    .await;
    assert!(ended.is_ok(), "event stream did not end after remote disconnect under backpressure (drained={drained})");
    assert_eq!(drained, 271, "expected session.created + 269 errors + session.closed before EOF");
    assert!(matches!(last, Some(ServerEvent::SessionClosed { .. })), "missing trailing session.closed: {last:?}");

    client.close().await.unwrap();
    peer.shutdown().await;
}

#[tokio::test]
async fn live_wire_command_envelope_roundtrips_over_mock_peer() {
    let lab = Lab::start(MockPeer::new()).await;
    let mut session = lab.connect().await.unwrap();

    let live_envelope = r#"{
        "type": "computer.commands",
        "batch_seq": 1,
        "updates": [
            {"op": "begin", "command_id": "live-1", "command_type": "computer.label", "preview": {"at": [10, 20]}},
            {"op": "ready", "command_id": "live-2", "command": {"type": "computer.move", "x": {"absolute": 100}, "y": {"absolute": 200}}},
            {"op": "ready", "command_id": "live-3", "command": {"type": "computer.hangup"}}
        ]
    }"#;
    lab.peer.act(vec![PeerAction::Raw(live_envelope.into())]).await.unwrap();

    match next_event(&mut session).await {
        ServerEvent::ComputerCommands { batch_seq: Some(1), updates } => {
            assert_eq!(updates.len(), 3);
            assert_eq!(updates[0].id, "live-1");
            assert_eq!(updates[1].id, "live-2");
            let mv = updates[1].command.as_ref().unwrap();
            assert_eq!(mv.kind, CommandKind::Move);
            assert_eq!(mv.x, Some(100.0));
            assert_eq!(mv.y, Some(200.0));
            assert_eq!(mv.absolute, Some(true));
            assert_eq!(updates[2].id, "live-3");
            assert_eq!(updates[2].command.as_ref().unwrap().kind, CommandKind::Hangup);
        }
        other => panic!("expected live computer.commands, got {other:?}"),
    }

    session.close().await.unwrap();
    lab.shutdown().await;
}
