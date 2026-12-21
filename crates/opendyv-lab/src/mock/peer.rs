use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::Context;
use async_trait::async_trait;
use bytes::Bytes;
use opendyv_protocol::{
    ClientEvent, CloseReason, CommandUpdate, DATACHANNEL_ID, DATACHANNEL_LABEL, OfferRequest, ServerEvent,
};
use rtc::ice::mdns::MulticastDnsMode;
use rtc::media::Sample;
use rtc::peer_connection::configuration::media_engine::MIME_TYPE_OPUS;
use rtc::rtp_transceiver::rtp_sender::{RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind};
use rtc::sdp::SessionDescription;
use serde_json::json;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use webrtc::data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit, RTCDataChannelMessage};
use webrtc::media_stream::MediaStreamTrack;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_remote::TrackRemote;
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceGatheringState, RTCPeerConnectionState, RTCSessionDescription, Registry, SettingEngineBuilder,
    register_default_interceptors,
};
use webrtc::rtp_transceiver::RtpSender;

use opendyv_transceiver::loopback_candidates_only;

use super::answer::{AnswerFuture, SdpAnswerer};
use super::audio::{self, AudioObservation, MOCK_OPUS_CHANNELS, MOCK_OPUS_SAMPLE_RATE};
use super::lock;
use super::video::{self, VideoObservation};

const ICE_GATHER_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_OPUS_PAYLOAD_TYPE: u8 = 111;

/// One step a [`MockPeer`] takes on its data channel or outbound media tracks.
#[derive(Debug, Clone)]
pub enum PeerAction {
    /// Sends `session.created` with the peer's session ID.
    SessionCreated,
    Event(ServerEvent),
    /// Sends this text as it is, for events the protocol types cannot express.
    Raw(String),
    /// Writes one Opus audio packet onto the peer's outbound audio track.
    SendAudio {
        opus: Bytes,
        duration: Duration,
    },
    /// Closes the peer connection, as a server that drops mid-session would.
    Disconnect,
}

impl PeerAction {
    pub fn commands(batch_seq: u64, updates: Vec<CommandUpdate>) -> Self {
        Self::Event(ServerEvent::ComputerCommands { batch_seq: Some(batch_seq), updates })
    }

    pub fn audio_frame(opus: impl Into<Bytes>, duration: Duration) -> Self {
        Self::SendAudio { opus: opus.into(), duration }
    }

    pub fn audio_clear() -> Self {
        Self::Event(ServerEvent::AudioClear {})
    }

    pub fn error(code: &str, message: &str) -> Self {
        Self::Event(ServerEvent::Error { code: Some(code.into()), message: Some(message.into()) })
    }

    pub fn session_closed(reason: CloseReason, message: &str) -> Self {
        Self::Event(ServerEvent::SessionClosed { reason: Some(reason), message: Some(message.into()) })
    }
}

/// What the peer has seen so far, across every connection it answered.
#[derive(Debug, Clone, Default)]
pub struct PeerObservation {
    /// Answers that reached their caller.
    pub answered: usize,
    /// Whether each answered offer negotiated an active `m=audio` media section.
    pub offered_audio: Vec<bool>,
    pub channel_opened: bool,
    pub channel_closed: bool,
    pub connection_state: Option<RTCPeerConnectionState>,
    pub connection_failed: bool,
    pub received: Vec<ClientEvent>,
    pub command_result_messages: Vec<Bytes>,
    /// Data channel messages that did not parse as a client event.
    pub unparsed: Vec<String>,
    /// Sends the peer attempted that the data channel refused.
    pub send_errors: Vec<String>,
    /// One entry per inbound video track, in the order the tracks arrived.
    pub video: Vec<VideoObservation>,
    /// One entry per inbound audio track, in the order the tracks arrived.
    pub audio: Vec<AudioObservation>,
}

struct PeerShared {
    check_frame: Option<video::VideoFrameInspector>,
    open_script: Vec<PeerAction>,
    replies: Mutex<VecDeque<Vec<PeerAction>>>,
    observed: watch::Sender<PeerObservation>,
    connections: Mutex<Connections>,
    /// Peer connections not yet closed: pending answers and live connections alike.
    active: Arc<watch::Sender<usize>>,
}

/// Counts one peer connection in `PeerShared::active` until it is closed.
struct Active(Arc<watch::Sender<usize>>);

impl Active {
    fn new(active: &Arc<watch::Sender<usize>>) -> Self {
        active.send_modify(|n| *n += 1);
        Self(Arc::clone(active))
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

/// Live connections are the ones whose answer reached its caller. A provisional connection waits for
/// its caller to take the answer, under the claim that caller holds.
#[derive(Default)]
struct Connections {
    shut_down: bool,
    live: Vec<Connection>,
    provisional: HashMap<u64, Connection>,
    claims: HashSet<u64>,
    next_claim: u64,
}

impl Connections {
    fn close(&mut self) {
        self.shut_down = true;
        for connection in self.live.drain(..).chain(self.provisional.drain().map(|(_, c)| c)) {
            let _ = connection.inputs.send(Input::Shutdown);
        }
    }
}

/// A caller's hold on the connection its answer builds. Dropped without `promote`, it closes that
/// connection if the answer task already registered it.
struct Claim {
    shared: Arc<PeerShared>,
    id: u64,
    settled: bool,
}

impl Claim {
    fn new(shared: &Arc<PeerShared>) -> Self {
        let mut connections = lock(&shared.connections);
        let id = connections.next_claim;
        connections.next_claim += 1;
        connections.claims.insert(id);
        Self { shared: Arc::clone(shared), id, settled: false }
    }

    fn promote(mut self, offered_audio: bool) -> anyhow::Result<()> {
        self.settled = true;
        let mut connections = lock(&self.shared.connections);
        connections.claims.remove(&self.id);
        let connection = connections.provisional.remove(&self.id).context("the mock peer has shut down")?;
        connections.live.retain(|live| !live.inputs.is_closed());
        connections.live.push(connection);
        drop(connections);
        self.shared.observed.send_modify(|o| {
            o.answered += 1;
            o.offered_audio.push(offered_audio);
        });
        Ok(())
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let mut connections = lock(&self.shared.connections);
        connections.claims.remove(&self.id);
        if let Some(connection) = connections.provisional.remove(&self.id) {
            let _ = connection.inputs.send(Input::Shutdown);
        }
    }
}

struct Connection {
    inputs: mpsc::UnboundedSender<Input>,
    /// Set once the open script has run, and cleared when the connection closes.
    ready: Arc<AtomicBool>,
    dc_open: Arc<AtomicBool>,
}

impl Connection {
    fn is_ready(&self) -> bool {
        !self.inputs.is_closed() && self.ready.load(Ordering::Acquire) && self.dc_open.load(Ordering::Acquire)
    }
}

impl Drop for PeerShared {
    fn drop(&mut self) {
        lock(&self.connections).close();
    }
}

enum Input {
    Open,
    Message(RTCDataChannelMessage),
    Closed,
    State(RTCPeerConnectionState),
    Act(Vec<PeerAction>, oneshot::Sender<Result<(), String>>),
    Shutdown,
}

struct MockPeerHandle {
    pc: Arc<dyn PeerConnection>,
    gathering: Arc<watch::Sender<RTCIceGatheringState>>,
    state: Arc<watch::Sender<RTCPeerConnectionState>>,
}

impl MockPeerHandle {
    fn connection_state(&self) -> RTCPeerConnectionState {
        *self.state.borrow()
    }

    async fn close(&self) -> webrtc::error::Result<()> {
        let result = self.pc.close().await;
        self.state.send_replace(RTCPeerConnectionState::Closed);
        result
    }
}

struct MockPeerEvents {
    inputs: mpsc::UnboundedSender<Input>,
    gathering: Arc<watch::Sender<RTCIceGatheringState>>,
    state: Arc<watch::Sender<RTCPeerConnectionState>>,
    connection: u64,
    shared: Weak<PeerShared>,
}

#[async_trait]
impl PeerConnectionEventHandler for MockPeerEvents {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        self.gathering.send_replace(state);
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if state == RTCPeerConnectionState::Failed
            && let Some(shared) = self.shared.upgrade()
        {
            shared.observed.send_modify(|o| o.connection_failed = true);
        }
        self.state.send_replace(state);
        let _ = self.inputs.send(Input::State(state));
    }

    /// Receives each inbound track until the connection closes. A track that arrives once `shutdown` has begun is
    /// ignored, so `shutdown` never returns while a track it did not count is still starting.
    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        if let Some(shared) = self.shared.upgrade() {
            let active = {
                let connections = lock(&shared.connections);
                if connections.shut_down {
                    return;
                }
                Active::new(&shared.active)
            };
            match track.kind().await {
                RtpCodecKind::Video => {
                    video::watch_track(
                        track,
                        self.connection,
                        shared.observed.clone(),
                        active,
                        shared.check_frame.clone(),
                    )
                    .await;
                }
                RtpCodecKind::Audio => {
                    audio::watch_track(track, self.connection, shared.observed.clone(), active).await;
                }
                _ => {}
            }
        }
    }
}

/// A real WebRTC answerer for the mock's signaling endpoint. Each offer gets its own peer connection
/// that matches the client's pre-negotiated data channel (`id=0`, ordered, empty label), uses only
/// loopback ICE candidates on both sides, and lives on after the answer until [`MockPeer::shutdown`].
#[derive(Clone)]
pub struct MockPeer {
    shared: Arc<PeerShared>,
    ice_failure_timeout: Option<Duration>,
}

impl Default for MockPeer {
    fn default() -> Self {
        Self::new()
    }
}

impl MockPeer {
    /// A peer that sends `session.created` with the mock's session ID as soon as the data channel opens.
    pub fn new() -> Self {
        Self::with_open_script(vec![PeerAction::SessionCreated])
    }

    pub fn checking_frames(check: fn(&crate::fiducial::Frame) -> anyhow::Result<()>) -> Self {
        Self::inspecting_frames(Arc::new(move |frame| check(frame.rgb)))
    }

    /// A peer that runs `inspector` on every decoded H.264 video frame (including YUV planes and
    /// IDR metadata) through track drain. Any `Err` increments `VideoObservation::error_count`.
    pub fn inspecting_frames(inspector: video::VideoFrameInspector) -> Self {
        Self::build(vec![PeerAction::SessionCreated], Some(inspector))
    }

    /// A peer that runs `open_script` in place of the plain `session.created` when the data channel opens.
    pub fn with_open_script(open_script: Vec<PeerAction>) -> Self {
        Self::build(open_script, None)
    }

    fn build(open_script: Vec<PeerAction>, check_frame: Option<video::VideoFrameInspector>) -> Self {
        Self {
            ice_failure_timeout: None,
            shared: Arc::new(PeerShared {
                check_frame,
                open_script,
                replies: Mutex::new(VecDeque::new()),
                observed: watch::Sender::new(PeerObservation::default()),
                connections: Mutex::new(Connections::default()),
                active: Arc::new(watch::Sender::new(0)),
            }),
        }
    }

    pub fn with_ice_failure_timeout(mut self, timeout: Duration) -> Self {
        self.ice_failure_timeout = Some(timeout);
        self
    }

    /// Queues the actions the peer runs for the next `input.text.append` it receives; one entry per prompt.
    pub fn push_reply(&self, actions: Vec<PeerAction>) {
        lock(&self.shared.replies).push_back(actions);
    }

    /// Runs `actions` now on the newest connection that has run its open script and is still open, and waits until
    /// they were sent. Fails on the first action the data channel refuses, without running the rest.
    pub async fn act(&self, actions: Vec<PeerAction>) -> anyhow::Result<()> {
        let inputs = {
            let mut connections = lock(&self.shared.connections);
            connections.live.retain(|live| !live.inputs.is_closed());
            connections
                .live
                .iter()
                .rev()
                .find(|connection| connection.is_ready())
                .map(|connection| connection.inputs.clone())
                .context("the mock peer has no live connection")?
        };
        let (done, sent) = oneshot::channel();
        inputs.send(Input::Act(actions, done)).ok().context("the mock peer connection has shut down")?;
        sent.await.context("the mock peer connection has shut down")?.map_err(anyhow::Error::msg)
    }

    /// Writes one Opus audio packet onto the newest ready connection's outbound audio track.
    pub async fn send_audio_frame(&self, opus: impl Into<Bytes>, duration: Duration) -> anyhow::Result<()> {
        self.act(vec![PeerAction::audio_frame(opus, duration)]).await
    }

    pub async fn send_opus_tone(&self, hz: f32, amplitude: f32, frames: usize) -> anyhow::Result<()> {
        let packets = audio::encode_synthetic_opus_tone(hz, amplitude, frames)?;
        self.act(packets.into_iter().map(|p| PeerAction::audio_frame(p, audio::MOCK_OPUS_FRAME_DURATION)).collect())
            .await
    }

    pub fn observation(&self) -> PeerObservation {
        self.shared.observed.borrow().clone()
    }

    /// A receiver of the newest observation. It may skip changes that happen between two reads.
    pub fn subscribe(&self) -> watch::Receiver<PeerObservation> {
        self.shared.observed.subscribe()
    }

    /// Waits until `condition` holds for what the peer has observed, and returns that observation.
    pub async fn wait_until(
        &self,
        timeout: Duration,
        condition: impl FnMut(&PeerObservation) -> bool,
    ) -> anyhow::Result<PeerObservation> {
        let mut observed = self.shared.observed.subscribe();
        let seen = tokio::time::timeout(timeout, observed.wait_for(condition))
            .await
            .context("timed out waiting on the mock peer")?
            .context("the mock peer stopped")?;
        Ok(seen.clone())
    }

    /// Waits for the `n`th client event (counting from 1) and returns it.
    pub async fn wait_for_received(&self, n: usize, timeout: Duration) -> anyhow::Result<ClientEvent> {
        let seen = self.wait_until(timeout, |o| o.received.len() >= n).await?;
        Ok(seen.received[n - 1].clone())
    }

    /// Closes every peer connection, including those of answers still in flight, and waits until all of
    /// them are closed. Offers answered after this fail. Safe to call again, concurrently, or after a
    /// cancelled call.
    pub async fn shutdown(&self) {
        lock(&self.shared.connections).close();
        let _ = self.shared.active.subscribe().wait_for(|n| *n == 0).await;
    }

    async fn answer_offer(&self, offer: &OfferRequest, session_id: &str, claim: u64) -> anyhow::Result<(String, bool)> {
        let active = {
            let connections = lock(&self.shared.connections);
            anyhow::ensure!(!connections.shut_down, "the mock peer has shut down");
            Active::new(&self.shared.active)
        };
        let (inputs, rx) = mpsc::unbounded_channel();
        let pc = PendingPeer {
            peer: Some((
                new_peer_connection(&inputs, claim, Arc::downgrade(&self.shared), self.ice_failure_timeout).await?,
                active,
            )),
            runtime: Handle::current(),
        };
        let dc = pc.get().pc.create_data_channel(DATACHANNEL_LABEL, Some(data_channel_init())).await?;
        let dc_open = Arc::new(AtomicBool::new(false));
        let dc_task = AbortOnDrop(watch_data_channel(Arc::clone(&dc), inputs.clone(), Arc::clone(&dc_open)));

        let offered_audio = offer_has_audio(&offer.transport.sdp);
        let remote = RTCSessionDescription::offer(loopback_candidates_only(&offer.transport.sdp)?)?;
        pc.get().pc.set_remote_description(remote).await?;
        let pending_audio = if offered_audio { Some(attach_outbound_audio(&pc.get().pc, claim).await?) } else { None };
        let answer = pc.get().pc.create_answer(None).await?;
        let mut gathered = pc.get().gathering.subscribe();
        pc.get().pc.set_local_description(answer).await?;
        let _ =
            tokio::time::timeout(ICE_GATHER_TIMEOUT, gathered.wait_for(|s| *s == RTCIceGatheringState::Complete)).await;
        let sdp = pc.get().pc.local_description().await.context("the mock peer has no local description")?.sdp;
        let outbound_audio = match pending_audio {
            Some((track, sender, ssrc)) => {
                let payload_type = negotiated_opus_payload_type(&sender).await.unwrap_or(DEFAULT_OPUS_PAYLOAD_TYPE);
                Some(OutboundAudioTrack { track, _sender: sender, ssrc, payload_type })
            }
            None => None,
        };

        let mut connections = lock(&self.shared.connections);
        anyhow::ensure!(!connections.shut_down, "the mock peer has shut down");
        anyhow::ensure!(connections.claims.contains(&claim), "the caller abandoned the answer");
        let (pc, active) = pc.commit();
        let ready = Arc::new(AtomicBool::new(false));
        let connection = Connection { inputs, ready: Arc::clone(&ready), dc_open };
        let peer = ConnectionPeer {
            session_id: session_id.to_string(),
            observed: self.shared.observed.clone(),
            pc,
            dc,
            outbound_audio,
            ready,
            dc_task,
        };
        tokio::spawn(run_connection(Arc::downgrade(&self.shared), peer, rx, active));
        connections.provisional.insert(claim, connection);
        Ok((sdp, offered_audio))
    }
}

impl SdpAnswerer for MockPeer {
    /// Builds the answer on its own task, so `shutdown` never waits on a caller that holds the answer
    /// future without polling it. The connection goes live only once this future returns the answer;
    /// dropping the future before then aborts the task or closes the connection it built.
    fn answer<'a>(&'a self, offer: &'a OfferRequest, session_id: &'a str) -> AnswerFuture<'a> {
        let (peer, offer, session_id) = (self.clone(), offer.clone(), session_id.to_string());
        Box::pin(async move {
            let claim = Claim::new(&peer.shared);
            let id = claim.id;
            let mut task = AbortOnDrop(tokio::spawn(async move { peer.answer_offer(&offer, &session_id, id).await }));
            let (sdp, offered_audio) = (&mut task.0).await.context("the mock peer's answer task failed")??;
            claim.promote(offered_audio)?;
            Ok(sdp)
        })
    }
}

struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Closes a peer connection whose answer failed or was abandoned, such as when the signaling request
/// timed out or the peer shut down first. The close runs on the runtime that started the answer, even
/// when the answer future is dropped outside it.
struct PendingPeer {
    peer: Option<(Arc<MockPeerHandle>, Active)>,
    runtime: Handle,
}

impl PendingPeer {
    fn get(&self) -> &MockPeerHandle {
        &self.peer.as_ref().expect("pending peer already committed").0
    }

    fn commit(mut self) -> (Arc<MockPeerHandle>, Active) {
        self.peer.take().expect("pending peer already committed")
    }
}

impl Drop for PendingPeer {
    fn drop(&mut self) {
        if let Some((pc, active)) = self.peer.take() {
            self.runtime.spawn(async move {
                let _ = pc.close().await;
                drop(active);
            });
        }
    }
}

fn data_channel_init() -> RTCDataChannelInit {
    RTCDataChannelInit { ordered: true, negotiated: Some(DATACHANNEL_ID), ..Default::default() }
}

async fn new_peer_connection(
    inputs: &mpsc::UnboundedSender<Input>,
    connection: u64,
    shared: Weak<PeerShared>,
    ice_failure_timeout: Option<Duration>,
) -> anyhow::Result<Arc<MockPeerHandle>> {
    let mut media = MediaEngine::default();
    media.register_default_codecs()?;
    let registry = register_default_interceptors(Registry::new(), &mut media)?;

    let settings = SettingEngineBuilder::default()
        .with_include_loopback_candidate(true)
        .with_ice_timeouts(None, ice_failure_timeout, None)
        .with_multicast_dns_mode(MulticastDnsMode::Disabled)
        .build();

    let gathering = Arc::new(watch::Sender::new(RTCIceGatheringState::New));
    let state = Arc::new(watch::Sender::new(RTCPeerConnectionState::New));
    let handler = Arc::new(MockPeerEvents {
        inputs: inputs.clone(),
        gathering: Arc::clone(&gathering),
        state: Arc::clone(&state),
        connection,
        shared,
    });

    let pc: Arc<dyn PeerConnection> = Arc::new(
        PeerConnectionBuilder::new()
            .with_configuration(RTCConfigurationBuilder::new().build())
            .with_media_engine(media)
            .with_interceptor_registry(registry)
            .with_setting_engine(settings)
            .with_handler(handler)
            .with_udp_addrs(vec!["127.0.0.1:0"])
            .build()
            .await?,
    );

    Ok(Arc::new(MockPeerHandle { pc, gathering, state }))
}

fn watch_data_channel(
    dc: Arc<dyn DataChannel>,
    inputs: mpsc::UnboundedSender<Input>,
    dc_open: Arc<AtomicBool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(event) = dc.poll().await {
            match event {
                DataChannelEvent::OnOpen => {
                    dc_open.store(true, Ordering::Release);
                    let _ = inputs.send(Input::Open);
                }
                DataChannelEvent::OnMessage(message) => {
                    let _ = inputs.send(Input::Message(message));
                }
                DataChannelEvent::OnClose => {
                    dc_open.store(false, Ordering::Release);
                    let _ = inputs.send(Input::Closed);
                    return;
                }
                _ => {}
            }
        }
        dc_open.store(false, Ordering::Release);
        let _ = inputs.send(Input::Closed);
    })
}

async fn run_connection(
    shared: Weak<PeerShared>,
    peer: ConnectionPeer,
    mut inputs: mpsc::UnboundedReceiver<Input>,
    active: Active,
) {
    let open_script = shared.upgrade().map(|shared| shared.open_script.clone()).unwrap_or_default();

    while let Some(input) = inputs.recv().await {
        match input {
            Input::Open => {
                peer.observed.send_modify(|o| o.channel_opened = true);
                let _ = peer.run(&open_script).await;
                peer.ready.store(true, Ordering::Release);
            }
            Input::Message(message) => {
                let text = String::from_utf8_lossy(&message.data).into_owned();
                let Ok(event) = serde_json::from_str::<ClientEvent>(&text) else {
                    peer.observed.send_modify(|o| o.unparsed.push(text));
                    continue;
                };
                let prompted = matches!(event, ClientEvent::InputTextAppend { .. });
                peer.observed.send_modify(|o| {
                    if matches!(event, ClientEvent::ComputerCommandResults { .. }) {
                        o.command_result_messages.push(message.data.freeze());
                    }
                    o.received.push(event);
                });
                let reply = match shared.upgrade() {
                    Some(shared) if prompted => lock(&shared.replies).pop_front(),
                    _ => None,
                };
                if let Some(actions) = reply {
                    let _ = peer.run(&actions).await;
                }
            }
            Input::Closed => break,
            Input::State(state) => {
                peer.observed.send_modify(|o| o.connection_state = Some(state));
                if matches!(state, RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed) {
                    break;
                }
            }
            Input::Act(actions, done) => {
                let _ = done.send(peer.run(&actions).await);
            }
            Input::Shutdown => break,
        }
    }
    peer.ready.store(false, Ordering::Release);
    inputs.close();
    let _ = peer.dc.close().await;
    let _ = peer.pc.close().await;
    let state = peer.pc.connection_state();
    peer.observed.send_modify(|o| {
        o.channel_closed = true;
        o.connection_state = Some(state);
    });
    drop(peer);
    drop(active);
}

struct OutboundAudioTrack {
    track: Arc<TrackLocalStaticSample>,
    #[allow(dead_code)]
    _sender: Arc<dyn RtpSender>,
    ssrc: u32,
    payload_type: u8,
}

fn offer_has_audio(sdp: &str) -> bool {
    let Ok(parsed) = SessionDescription::unmarshal(&mut Cursor::new(sdp.as_bytes())) else {
        return false;
    };
    parsed.media_descriptions.iter().any(|media| {
        media.media_name.media.eq_ignore_ascii_case("audio")
            && media.media_name.port.value != 0
            && !media.attributes.iter().any(|attr| attr.key.eq_ignore_ascii_case("inactive"))
    })
}

async fn attach_outbound_audio(
    pc: &Arc<dyn PeerConnection>,
    claim: u64,
) -> anyhow::Result<(Arc<TrackLocalStaticSample>, Arc<dyn RtpSender>, u32)> {
    let ssrc = 0x534B_5901u32.wrapping_add(claim as u32);
    let opus_codec = RTCRtpCodec {
        mime_type: MIME_TYPE_OPUS.to_owned(),
        clock_rate: MOCK_OPUS_SAMPLE_RATE,
        channels: MOCK_OPUS_CHANNELS as u16,
        sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
        rtcp_feedback: vec![],
    };
    let track = Arc::new(TrackLocalStaticSample::new(
        Instant::now(),
        MediaStreamTrack::new(
            "assistant".to_owned(),
            "assistant-audio".to_owned(),
            "assistant-audio".to_owned(),
            RtpCodecKind::Audio,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters { ssrc: Some(ssrc), ..Default::default() },
                codec: opus_codec,
                ..Default::default()
            }],
        ),
    )?);
    let sender = pc.add_track(Arc::clone(&track) as Arc<dyn TrackLocal>).await?;
    Ok((track, sender, ssrc))
}

async fn negotiated_opus_payload_type(sender: &Arc<dyn RtpSender>) -> Option<u8> {
    let params = sender.get_parameters().await.ok()?;
    params
        .rtp_parameters
        .codecs
        .iter()
        .find(|codec| codec.rtp_codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_OPUS))
        .map(|codec| codec.payload_type)
}

struct ConnectionPeer {
    session_id: String,
    observed: watch::Sender<PeerObservation>,
    pc: Arc<MockPeerHandle>,
    dc: Arc<dyn DataChannel>,
    outbound_audio: Option<OutboundAudioTrack>,
    ready: Arc<AtomicBool>,
    #[allow(dead_code)]
    dc_task: AbortOnDrop<()>,
}

impl ConnectionPeer {
    async fn run(&self, actions: &[PeerAction]) -> Result<(), String> {
        for action in actions {
            if let Err(err) = self.step(action).await {
                self.observed.send_modify(|o| o.send_errors.push(err.clone()));
                return Err(err);
            }
        }
        Ok(())
    }

    async fn step(&self, action: &PeerAction) -> Result<(), String> {
        let text = match action {
            PeerAction::SessionCreated => {
                json!({ "type": "session.created", "session": { "id": self.session_id } }).to_string()
            }
            PeerAction::Event(event) => serde_json::to_string(event).map_err(|err| err.to_string())?,
            PeerAction::Raw(text) => text.clone(),
            PeerAction::SendAudio { opus, duration } => {
                let audio = self
                    .outbound_audio
                    .as_ref()
                    .ok_or_else(|| "mock peer connection negotiated without audio".to_string())?;
                return audio
                    .track
                    .sample_writer(audio.ssrc, audio.payload_type)
                    .write_sample(&Sample { data: opus.clone(), duration: *duration, ..Sample::new(Instant::now()) })
                    .await
                    .map_err(|err| err.to_string());
            }
            PeerAction::Disconnect => {
                let _ = self.dc.close().await;
                let res = self.pc.close().await.map_err(|err| err.to_string());
                self.observed.send_modify(|o| {
                    o.channel_closed = true;
                    o.connection_state = Some(self.pc.connection_state());
                });
                return res;
            }
        };
        self.dc.send_text(&text).await.map_err(|err| err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn closing_a_failed_connection_keeps_the_failure_observable() {
        let peer = MockPeer::new();
        let events = MockPeerEvents {
            inputs: mpsc::unbounded_channel().0,
            gathering: Arc::new(watch::Sender::new(RTCIceGatheringState::New)),
            state: Arc::new(watch::Sender::new(RTCPeerConnectionState::Connected)),
            connection: 0,
            shared: Arc::downgrade(&peer.shared),
        };
        events.on_connection_state_change(RTCPeerConnectionState::Failed).await;
        events.on_connection_state_change(RTCPeerConnectionState::Closed).await;
        assert!(peer.observation().connection_failed);
    }

    #[test]
    fn a_pending_peer_dropped_outside_its_runtime_still_closes() {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let active = Arc::new(watch::Sender::new(0));
        let (inputs, _rx) = mpsc::unbounded_channel();
        let (pending, pc) = runtime.block_on(async {
            let pc = new_peer_connection(&inputs, 0, Weak::new(), None).await.unwrap();
            let pending =
                PendingPeer { peer: Some((Arc::clone(&pc), Active::new(&active))), runtime: Handle::current() };
            (pending, pc)
        });

        drop(pending);

        runtime.block_on(async {
            let mut count = active.subscribe();
            tokio::time::timeout(Duration::from_secs(5), count.wait_for(|n| *n == 0)).await.unwrap().unwrap();
        });
        assert_eq!(pc.connection_state(), RTCPeerConnectionState::Closed);
    }
}
