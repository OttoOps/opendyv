use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

use url::{Host, Url};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TargetError {
    #[error("unparseable URL: {0}")]
    Parse(String),
    #[error("unsupported scheme `{0}`: use https:// (or http:// for a loopback host)")]
    UnsupportedScheme(String),
    #[error("URL has no host")]
    MissingHost,
    #[error("plain http:// is allowed only for a loopback host (127.0.0.0/8, ::1, localhost), not `{0}`")]
    PlainHttpNonLoopback(String),
    #[error("URL must not embed a username or password")]
    EmbeddedCredentials,
    #[error("base URL must not carry a query or fragment")]
    QueryOrFragment,
}

pub fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

pub fn check_credential_target(url: &Url) -> Result<(), TargetError> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(TargetError::EmbeddedCredentials);
    }
    let host = url.host_str().ok_or(TargetError::MissingHost)?;
    match url.scheme() {
        "https" => Ok(()),
        "http" if is_loopback_host(url) => Ok(()),
        "http" => Err(TargetError::PlainHttpNonLoopback(host.to_string())),
        other => Err(TargetError::UnsupportedScheme(other.to_string())),
    }
}

/// Builds an HTTP client for a credential-bearing target: redirects are never followed, and a loopback
/// target bypasses any configured proxy and pins `localhost` to 127.0.0.1 and ::1, so a plain-http token
/// never leaves the machine whatever the system resolver says.
pub fn credential_http_client(target: &Url) -> Result<reqwest::Client, reqwest::Error> {
    let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    if is_loopback_host(target) {
        builder = builder.no_proxy();
    }
    if let Some(Host::Domain(domain)) = target.host()
        && domain.eq_ignore_ascii_case("localhost")
    {
        let loopback = [SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), SocketAddr::from((Ipv6Addr::LOCALHOST, 0))];
        builder = builder.resolve_to_addrs(domain, &loopback);
    }
    builder.build()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(raw: &str) -> Result<(), TargetError> {
        check_credential_target(&Url::parse(raw).unwrap())
    }

    #[test]
    fn https_is_accepted_for_any_host() {
        assert_eq!(check("https://chatgpt.com/backend-api"), Ok(()));
        assert_eq!(check("https://lab.example.test:8443/"), Ok(()));
    }

    #[test]
    fn plain_http_is_accepted_for_loopback_hosts() {
        for raw in ["http://127.0.0.1:9000/", "http://127.42.0.7/", "http://[::1]:9000/", "http://localhost:9000/"] {
            assert_eq!(check(raw), Ok(()), "{raw}");
        }
    }

    #[test]
    fn plain_http_is_refused_for_other_hosts() {
        for (raw, host) in [
            ("http://chatgpt.com/backend-api", "chatgpt.com"),
            ("http://10.0.0.5:9000/", "10.0.0.5"),
            ("http://0.0.0.0:9000/", "0.0.0.0"),
            ("http://[::ffff:127.0.0.1]/", "[::ffff:7f00:1]"),
            ("http://localhost.example.test/", "localhost.example.test"),
        ] {
            assert_eq!(check(raw), Err(TargetError::PlainHttpNonLoopback(host.to_string())), "{raw}");
        }
    }

    #[test]
    fn other_schemes_and_embedded_credentials_are_refused() {
        assert_eq!(check("ftp://127.0.0.1/"), Err(TargetError::UnsupportedScheme("ftp".into())));
        assert_eq!(check("https://user:pass@chatgpt.com/"), Err(TargetError::EmbeddedCredentials));
    }
}
