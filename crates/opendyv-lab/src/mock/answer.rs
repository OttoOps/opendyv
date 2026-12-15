use std::future::Future;
use std::pin::Pin;

use opendyv_protocol::OfferRequest;

pub type AnswerFuture<'a> = Pin<Box<dyn Future<Output = anyhow::Result<String>> + Send + 'a>>;

/// Turns a validated SDP offer into the SDP answer the mock returns from `POST /realtime/sd`.
pub trait SdpAnswerer: Send + Sync {
    /// `session_id` is the mock's configured session ID, which a peer announces in `session.created`.
    fn answer<'a>(&'a self, offer: &'a OfferRequest, session_id: &'a str) -> AnswerFuture<'a>;
}

/// Answers every offer with the same SDP text, whatever the offer holds.
pub struct CannedAnswerer {
    sdp: String,
}

impl CannedAnswerer {
    pub fn new(sdp: impl Into<String>) -> Self {
        Self { sdp: sdp.into() }
    }
}

impl Default for CannedAnswerer {
    fn default() -> Self {
        Self::new(CANNED_ANSWER_SDP)
    }
}

impl SdpAnswerer for CannedAnswerer {
    fn answer<'a>(&'a self, _offer: &'a OfferRequest, _session_id: &'a str) -> AnswerFuture<'a> {
        let sdp = self.sdp.clone();
        Box::pin(async move { Ok(sdp) })
    }
}

pub const CANNED_ANSWER_SDP: &str = "v=0\r\n\
o=- 0 0 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n\
c=IN IP4 127.0.0.1\r\n\
a=mid:0\r\n\
a=sctp-port:5000\r\n";
