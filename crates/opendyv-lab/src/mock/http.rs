use std::convert::Infallible;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderValue, LOCATION, USER_AGENT};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::json;
use serde_json::value::RawValue;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinSet;

use opendyv_protocol::{
    AnswerResponse, AnswerSession, AnswerTransport, MAX_BOOTSTRAP_BYTES, MAX_OFFER_BYTES, OfferRequest,
};

use super::{
    Endpoint, Fault, OVERSIZED_ERROR_BODY_BYTES, REDIRECT_TRAP_PATH, RecordedRequest, RequestOutcome, SIGNALING_PATH,
    Shared, TBO_PRIMARY_PATH, USAGE_PATH,
};

pub const CACHE_EXPIRES_AT: &str = "2099-01-01T00:00:00Z";

type Reply = Response<Full<Bytes>>;

const DRAIN_CEILING_BYTES: usize = 4 * MAX_OFFER_BYTES;

pub(super) async fn serve(listener: TcpListener, shared: Arc<Shared>, mut stopped: oneshot::Receiver<()>) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut stopped => break,
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { continue };
                let shared = Arc::clone(&shared);
                connections.spawn(async move {
                    let service = service_fn(move |req| handle(Arc::clone(&shared), req));
                    let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
                });
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    drop(listener);
    connections.shutdown().await;
}

async fn handle(shared: Arc<Shared>, req: Request<Incoming>) -> Result<Reply, Infallible> {
    let method = req.method().to_string();
    let path = req.uri().path().to_string();
    let headers = req
        .headers()
        .iter()
        .map(|(name, value)| (name.as_str().to_string(), String::from_utf8_lossy(value.as_bytes()).into_owned()))
        .collect();
    let mut pending =
        shared.record(RecordedRequest { method, path, headers, body_len: None, outcome: RequestOutcome::Pending });
    let reply = route(&shared, req, &mut pending.body_len).await;
    pending.outcome = RequestOutcome::Responded(reply.status().as_u16());
    Ok(reply)
}

async fn route(shared: &Shared, req: Request<Incoming>, body_len: &mut Option<usize>) -> Reply {
    let endpoint = match (req.method(), req.uri().path()) {
        (&Method::GET, TBO_PRIMARY_PATH) => Endpoint::TboPrimary,
        (&Method::GET, USAGE_PATH) => Endpoint::Usage,
        (&Method::POST, SIGNALING_PATH) => Endpoint::Signaling,
        (_, TBO_PRIMARY_PATH | USAGE_PATH | SIGNALING_PATH) => {
            return error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
        }
        _ => return error(StatusCode::NOT_FOUND, "not found"),
    };

    let fault = shared.take_fault(endpoint);
    match fault {
        Some(Fault::Status(code)) => {
            let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            return error(status, "synthetic fault");
        }
        Some(Fault::Redirect) => return redirect(shared),
        Some(Fault::OversizedErrorBody) => return oversized_error(),
        _ => {}
    }

    if let Err(reply) = check_headers(shared, endpoint, req.headers()) {
        return reply;
    }

    match endpoint {
        Endpoint::TboPrimary => json_reply(StatusCode::OK, &shared.tbo_primary),
        Endpoint::Usage => json_reply(StatusCode::OK, &shared.usage),
        Endpoint::Signaling => signaling(shared, req, fault, body_len).await,
    }
}

fn check_headers(shared: &Shared, endpoint: Endpoint, headers: &HeaderMap) -> Result<(), Reply> {
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());

    let token = header(AUTHORIZATION.as_str())
        .and_then(|value| value.strip_prefix("Bearer "))
        .filter(|token| !token.trim().is_empty())
        .ok_or_else(|| error(StatusCode::UNAUTHORIZED, "missing bearer token"))?;
    if shared.expected_token.as_deref().is_some_and(|expected| expected != token) {
        return Err(error(StatusCode::UNAUTHORIZED, "invalid bearer token"));
    }

    if !header(USER_AGENT.as_str()).is_some_and(|agent| agent.starts_with("Skydive/")) {
        return Err(error(StatusCode::BAD_REQUEST, "missing Skydive user agent"));
    }

    if endpoint == Endpoint::Signaling {
        let media_type = header(CONTENT_TYPE.as_str()).and_then(|value| value.split(';').next()).map(str::trim);
        if !media_type.is_some_and(|media_type| media_type.eq_ignore_ascii_case("application/json")) {
            return Err(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "content type must be application/json"));
        }
    }

    if let Some(expected) = &shared.expected_account_id
        && header("chatgpt-account-id") != Some(expected.as_str())
    {
        return Err(error(StatusCode::FORBIDDEN, "account mismatch"));
    }
    Ok(())
}

#[derive(Deserialize)]
struct RawOffer<'a> {
    #[serde(borrow)]
    session: &'a RawValue,
    #[serde(borrow)]
    transport: &'a RawValue,
}

fn is_object(raw: &RawValue) -> bool {
    raw.get().starts_with('{')
}

async fn signaling(
    shared: &Shared,
    req: Request<Incoming>,
    fault: Option<Fault>,
    body_len: &mut Option<usize>,
) -> Reply {
    let declared = req.headers().get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|len| len > DRAIN_CEILING_BYTES as u64) {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "offer too large");
    }
    let read = body_len.insert(0);
    let outcome = tokio::time::timeout(shared.body_timeout, read_capped(req.into_body(), MAX_OFFER_BYTES, read)).await;
    let body = match outcome {
        Ok(Ok(body)) => body,
        Ok(Err(BodyError::TooLarge)) => return error(StatusCode::PAYLOAD_TOO_LARGE, "offer too large"),
        Ok(Err(BodyError::Read)) => return error(StatusCode::BAD_REQUEST, "unreadable body"),
        Err(_) => return error(StatusCode::REQUEST_TIMEOUT, "offer body timed out"),
    };

    if body.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return error(StatusCode::BAD_REQUEST, "offer must be a JSON object");
    }
    let Ok(raw) = serde_json::from_slice::<RawOffer>(&body) else {
        return error(StatusCode::BAD_REQUEST, "offer needs exactly one session and one transport");
    };
    if !is_object(raw.session) || !is_object(raw.transport) {
        return error(StatusCode::BAD_REQUEST, "session and transport must be JSON objects");
    }
    if raw.session.get().len() > MAX_BOOTSTRAP_BYTES {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "bootstrap session too large");
    }
    let Ok(offer) = serde_json::from_slice::<OfferRequest>(&body) else {
        return error(StatusCode::BAD_REQUEST, "offer does not match the offer schema");
    };
    if offer.transport.kind != "webrtc" || offer.transport.sdp.trim().is_empty() {
        return error(StatusCode::BAD_REQUEST, "offer needs a webrtc transport with an SDP");
    }

    let sdp = if fault == Some(Fault::EmptySdp) {
        String::new()
    } else {
        match tokio::time::timeout(shared.answer_timeout, shared.answerer.answer(&offer, &shared.session_id)).await {
            Ok(Ok(sdp)) => sdp,
            Ok(Err(_)) => return error(StatusCode::INTERNAL_SERVER_ERROR, "answerer failed"),
            Err(_) => return error(StatusCode::GATEWAY_TIMEOUT, "answerer timed out"),
        }
    };
    let id = match fault {
        Some(Fault::SessionIdMismatch) => format!("{}-mismatch", shared.session_id),
        _ => shared.session_id.clone(),
    };
    let answer =
        AnswerResponse { session: AnswerSession { id }, transport: AnswerTransport { kind: "answer".into(), sdp } };
    let mut reply = json_reply(StatusCode::OK, &answer);
    reply.headers_mut().insert("openai-cache-expires-at", HeaderValue::from_static(CACHE_EXPIRES_AT));
    reply
}

enum BodyError {
    TooLarge,
    Read,
}

/// Keeps at most `cap` bytes but drains up to `DRAIN_CEILING_BYTES`, so an oversized client still reads
/// the `413` instead of a reset connection. A declared length past the ceiling is refused before reading.
async fn read_capped(mut body: Incoming, cap: usize, total: &mut usize) -> Result<Bytes, BodyError> {
    let mut kept = Vec::new();
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame.map_err(|_| BodyError::Read)?.into_data() else { continue };
        *total += data.len();
        if *total <= cap {
            kept.extend_from_slice(&data);
        } else if *total > DRAIN_CEILING_BYTES {
            break;
        }
    }
    if *total > cap { Err(BodyError::TooLarge) } else { Ok(kept.into()) }
}

fn json_reply(status: StatusCode, body: &impl Serialize) -> Reply {
    let bytes = serde_json::to_vec(body).unwrap_or_default();
    let mut reply = Response::new(Full::new(Bytes::from(bytes)));
    *reply.status_mut() = status;
    reply.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    reply
}

fn error(status: StatusCode, message: &str) -> Reply {
    json_reply(status, &json!({ "error": { "code": status.as_u16(), "message": message } }))
}

fn redirect(shared: &Shared) -> Reply {
    let mut reply = Response::new(Full::new(Bytes::new()));
    *reply.status_mut() = StatusCode::FOUND;
    let location = format!("http://{}{REDIRECT_TRAP_PATH}", shared.addr);
    if let Ok(location) = HeaderValue::from_str(&location) {
        reply.headers_mut().insert(LOCATION, location);
    }
    reply
}

fn oversized_error() -> Reply {
    let body = format!("[\"{}\"]", "x".repeat(OVERSIZED_ERROR_BODY_BYTES - 4));
    let mut reply = Response::new(Full::new(Bytes::from(body)));
    *reply.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    reply.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    reply
}
