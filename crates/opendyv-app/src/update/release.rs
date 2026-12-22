use std::env;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::{Client, Response, Url, header::LOCATION, redirect::Policy};
use semver::Version;
use sha2::{Digest, Sha256};

use super::stable;

const DEFAULT_RELEASES: &str = "https://github.com/OttoOps/opendyv/releases";
const MAX_REDIRECTS: usize = 5;
const MAX_SUMS: usize = 1024 * 1024;

const MAX_ARCHIVE: usize = 256 * 1024 * 1024;

pub(super) struct Release {
    pub version: Version,
    pub asset: Option<Asset>,
}

pub(super) struct Asset {
    pub name: String,
    pub url: Url,
    pub digest: String,
}

pub(super) struct Releases {
    base: Url,
    client: Client,
}

fn clean(raw: &str) -> bool {
    !raw.contains(|c: char| c == '\\' || c.is_whitespace() || c.is_control())
}

fn base_url(raw: &str) -> Result<Url> {
    let invalid = || {
        anyhow!(
            "invalid OPENDYV_RELEASES_URL: use HTTPS or HTTP on 127.0.0.1 or localhost, without credentials, query or fragment"
        )
    };
    let (scheme, rest) = raw.split_once("://").ok_or_else(invalid)?;
    let authority = rest.split('/').next().unwrap_or_default();
    let url = Url::parse(raw).map_err(|_| invalid())?;
    let host = authority.split(':').next().unwrap_or_default();
    let loopback = host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost");
    if !clean(raw)
        || !scheme.eq_ignore_ascii_case(url.scheme())
        || authority.is_empty()
        || authority.ends_with(':')
        || authority.contains('@')
        || url.query().is_some()
        || url.fragment().is_some()
        || !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
    {
        return Err(invalid());
    }
    Ok(url)
}

fn redirect(base: &Url, current: &Url, location: &str) -> Result<Url> {
    let next = current.join(location).context("invalid release redirect")?;
    ensure!(
        clean(location)
            && !location.is_empty()
            && next.username().is_empty()
            && next.password().is_none()
            && (next.scheme() == "https" || (next.scheme() == "http" && next.origin() == base.origin())),
        "refused unsafe release redirect"
    );
    Ok(next)
}

pub(super) fn base_from_env() -> Result<Url> {
    match env::var("OPENDYV_RELEASES_URL") {
        Ok(raw) => base_url(&raw),
        Err(env::VarError::NotPresent) => base_url(DEFAULT_RELEASES),
        Err(_) => bail!("invalid OPENDYV_RELEASES_URL"),
    }
}

impl Releases {
    pub(super) fn from_env() -> Result<Self> {
        let base = base_from_env()?;
        let mut builder = Client::builder()
            .user_agent(concat!("opendyv/", env!("CARGO_PKG_VERSION")))
            .redirect(Policy::none())
            .no_gzip();
        if base.scheme() == "http" {
            builder = builder.no_proxy();
        }
        let client = builder.build().map_err(|_| anyhow!("cannot initialize release client"))?;
        Ok(Self { base, client })
    }

    async fn get(&self, url: Url) -> Result<Response> {
        self.client.get(url).send().await.map_err(|_| anyhow!("cannot reach release server"))
    }

    fn next(&self, response: &Response) -> Result<Url> {
        ensure!(
            matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308),
            "expected release redirect, got HTTP {}",
            response.status()
        );
        let location = response
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .context("missing release redirect location")?;
        redirect(&self.base, response.url(), location)
    }

    async fn latest(&self) -> Result<Version> {
        let mut url = self.endpoint("latest")?;
        for _ in 0..MAX_REDIRECTS {
            let response = self.get(url).await?;
            url = self.next(&response)?;
            let mut parts = url.path().rsplit('/');
            let tag = parts.next().unwrap_or_default();
            if parts.next() == Some("tag") {
                return stable(tag).map_err(|_| anyhow!("invalid stable release tag, expected vX.Y.Z"));
            }
        }
        bail!("too many release redirects")
    }

    fn endpoint(&self, path: &str) -> Result<Url> {
        Url::parse(&format!("{}/{path}", self.base.as_str().trim_end_matches('/'))).context("invalid release URL")
    }

    async fn asset_response(&self, url: Url, name: &str) -> Result<Response> {
        let mut response = self.get(url).await?;
        for _ in 0..MAX_REDIRECTS {
            if !response.status().is_redirection() {
                break;
            }
            response = self.get(self.next(&response)?).await?;
        }
        ensure!(!response.status().is_redirection(), "too many release redirects");
        ensure!(response.status() == 200, "{name} returned HTTP {}", response.status());
        Ok(response)
    }

    pub(super) async fn download(&self, asset: &Asset, path: &Path) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(120), async {
            let mut response = self.asset_response(asset.url.clone(), &asset.name).await?;
            let mut file = File::create_new(path)?;
            let mut hash = Sha256::new();
            let mut remaining = MAX_ARCHIVE;
            while let Some(chunk) = response.chunk().await.map_err(|_| anyhow!("cannot read release archive"))? {
                remaining = remaining.checked_sub(chunk.len()).context("release archive exceeds 256 MiB")?;
                file.write_all(&chunk)?;
                hash.update(&chunk);
            }
            file.sync_all()?;
            ensure!(
                format!("{:x}", hash.finalize()).eq_ignore_ascii_case(&asset.digest),
                "SHA-256 mismatch for {}",
                asset.name
            );
            Ok(())
        })
        .await
        .context("archive download timed out")?
    }

    async fn checksums(&self, version: &Version) -> Result<Vec<u8>> {
        let url = self.endpoint(&format!("download/v{version}/SHA256SUMS"))?;
        let mut response = self.asset_response(url, "SHA256SUMS").await?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| anyhow!("cannot read SHA256SUMS"))? {
            ensure!(chunk.len() <= MAX_SUMS - bytes.len(), "SHA256SUMS exceeds 1 MiB");
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    pub(super) async fn resolve(&self, version: Option<Version>, archive_target: Option<&str>) -> Result<Release> {
        let version = match version {
            Some(v) => v,
            None => self.latest().await.context("cannot determine latest stable release")?,
        };
        let asset = match archive_target {
            Some(target) => Some(self.asset(&version, target).await?),
            None => None,
        };
        Ok(Release { version, asset })
    }

    async fn asset(&self, version: &Version, target: &str) -> Result<Asset> {
        let ext = if target.contains("windows") { "zip" } else { "tar.gz" };
        let name = format!("opendyv-{version}-{target}.{ext}");
        let url = self.endpoint(&format!("download/v{version}/{name}"))?;
        let sums = self.checksums(version).await.with_context(|| format!("cannot fetch SHA256SUMS for v{version}"))?;
        let digest = listed_sum(std::str::from_utf8(&sums).context("invalid SHA256SUMS encoding")?, &name)?;
        Ok(Asset { name, url, digest: digest.to_owned() })
    }
}

const BUILD_FROM_SOURCE: &str = "https://ottoops.com/opendyv/getting-started.html#build-from-source";

pub(super) fn current_target() -> Result<&'static str> {
    target_triple(env::consts::OS, env::consts::ARCH, cfg!(target_env = "gnu"), cfg!(target_env = "msvc"))
}

fn target_triple(os: &str, arch: &str, gnu: bool, msvc: bool) -> Result<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") if gnu => Ok("x86_64-unknown-linux-gnu"),
        ("windows", "x86_64") if msvc => Ok("x86_64-pc-windows-msvc"),
        ("macos", "x86_64") => Ok("x86_64-apple-darwin"),
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        _ => bail!("unsupported release target for {os} on {arch}"),
    }
}

fn listed_sum<'a>(sums: &'a str, archive: &str) -> Result<&'a str> {
    let mut matches = sums.lines().filter_map(|line| {
        let (digest, name) = line.split_once(char::is_whitespace)?;
        let name = name.trim_start();
        (name.strip_prefix('*').unwrap_or(name) == archive).then_some(digest)
    });
    let digest = matches
        .next()
        .with_context(|| {
            format!(
                "no release asset for this platform: {archive} missing from SHA256SUMS. To build from source, see {BUILD_FROM_SOURCE}"
            )
        })?;
    ensure!(
        digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()) && matches.next().is_none(),
        "invalid or duplicate SHA256SUMS entry for {archive}"
    );
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_base_requires_a_clean_authority_and_literal_http_loopback() {
        for url in
            [DEFAULT_RELEASES, "http://localhost:1234/releases/", "http://127.0.0.1", "https://mirror.test/prefix"]
        {
            assert!(base_url(url).is_ok(), "{url}");
        }
        for url in [
            "",
            "https://",
            "https:///missing",
            "http:mirror.test://localhost",
            "https://mirror.test:",
            "file:///releases",
            "http://mirror.test",
            "http://localhost.example.test",
            "http://127.1",
            "http://[::1]",
            "http://2130706433",
            "https://user@mirror.test",
            "https://@mirror.test",
            "https://mirror.test/path?",
            "https://mirror.test/#",
            "https://mirror.test/back\\slash",
            "https://mirror.test/white space",
            "https://mirror.test/a\nb",
            "https://mirror.test/\u{7f}",
            "https://mirror.test:65536",
        ] {
            assert!(base_url(url).is_err(), "{url:?}");
        }
    }

    #[test]
    fn redirects_allow_same_origin_or_https_only() {
        let base = base_url("http://localhost:1234/releases").unwrap();
        assert!(redirect(&base, &base, "/tag/v1.2.3").is_ok());
        let cdn = redirect(&base, &base, "https://cdn.test/sums?signature=example").unwrap();
        assert!(redirect(&base, &cdn, "/next").is_ok());
        for bad in [
            "http://localhost:1235/",
            "http://127.0.0.1:1234",
            "http://cdn.test",
            "https://user@cdn.test",
            "//other.test",
            "/bad\\path",
            "file:///sums",
            "blob:http://localhost:1234/tag/v1.0.0",
            "",
        ] {
            assert!(redirect(&base, &base, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn target_must_match_release_matrix_and_abi() {
        assert_eq!(target_triple("linux", "x86_64", true, false).unwrap(), "x86_64-unknown-linux-gnu");
        assert_eq!(target_triple("windows", "x86_64", false, true).unwrap(), "x86_64-pc-windows-msvc");
        assert_eq!(target_triple("macos", "aarch64", false, false).unwrap(), "aarch64-apple-darwin");
        assert_eq!(target_triple("macos", "x86_64", false, false).unwrap(), "x86_64-apple-darwin");
        assert!(target_triple("linux", "x86_64", false, false).is_err());
        assert!(target_triple("windows", "x86_64", true, false).is_err());
        assert!(target_triple("linux", "aarch64", true, false).is_err());
        assert!(target_triple("freebsd", "x86_64", false, false).is_err());
    }

    #[test]
    fn exact_asset_with_a_single_valid_digest() {
        let hash = "AB".repeat(32);
        let sums = format!("{hash}  other\n{hash} *archive\r\n");
        assert_eq!(listed_sum(&sums, "archive").unwrap(), hash);
        for invalid in [
            format!("{hash}  archive.zip"),
            format!("{hash}  nested/archive"),
            format!("{sums}{sums}"),
            "abc  archive".into(),
            format!("{}  archive", "G".repeat(64)),
        ] {
            assert!(listed_sum(&invalid, "archive").is_err());
        }
    }
}
