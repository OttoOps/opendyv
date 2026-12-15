#![cfg(any(
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "windows", target_arch = "x86_64", target_env = "msvc"),
    all(target_os = "macos", any(target_arch = "x86_64", target_arch = "aarch64"))
))]

use std::process::Output;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_opendyv");
const CURRENT: &str = env!("CARGO_PKG_VERSION");
const NEWER: &str = "1000.0.0";
const OLDER: &str = "0.0.1";

fn cli(args: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.args(args).env("RUST_LOG", "trace").kill_on_drop(true);
    cmd
}

fn check(output: Output, expected: i32) -> String {
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(expected), "{stdout}\n{stderr}");
    assert!(!stdout.contains("private") && !stderr.contains("private"), "{stdout}\n{stderr}");
    if expected == 0 || expected == 10 {
        assert!(stderr.is_empty(), "{stderr}");
        stdout
    } else {
        stderr
    }
}

type Reply = (String, String);

fn redirect(path: &str, location: &str) -> Reply {
    (path.into(), format!("302 Found\r\nLocation: {location}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"))
}

fn ok(path: &str, body: &str) -> Reply {
    (path.into(), format!("200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()))
}

fn sums(version: &str) -> Reply {
    let mut body = String::new();
    for asset in [
        "x86_64-unknown-linux-gnu.tar.gz",
        "x86_64-pc-windows-msvc.zip",
        "aarch64-apple-darwin.tar.gz",
        "x86_64-apple-darwin.tar.gz",
    ] {
        body.push_str(&format!("{}  opendyv-{version}-{asset}\n", "ab".repeat(32)));
    }
    ok(&format!("/releases/download/v{version}/SHA256SUMS"), &body)
}

fn latest(version: &str) -> Vec<Reply> {
    vec![redirect("/releases/latest", &format!("tag/v{version}")), sums(version)]
}

async fn mock(mut cmd: Command, replies: Vec<Reply>, code: i32) -> String {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    cmd.env("OPENDYV_RELEASES_URL", format!("http://{}/releases/", server.local_addr().unwrap()));
    let serve = async move {
        for (path, response) in replies {
            let (stream, _) = server.accept().await.unwrap();
            let mut client = BufReader::new(stream);
            let mut line = String::new();
            client.read_line(&mut line).await.unwrap();
            assert_eq!(line.trim_end(), format!("GET {path} HTTP/1.1"));
            loop {
                line.clear();
                client.read_line(&mut line).await.unwrap();
                if line.trim().is_empty() {
                    break;
                }
            }
            client.write_all(format!("HTTP/1.1 {response}").as_bytes()).await.unwrap();
        }
    };
    let (_, result) = tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(serve, cmd.output()) })
        .await
        .expect("update or mock server did not finish");
    check(result.unwrap(), code)
}

#[tokio::test]
async fn checks_current_newer_and_ahead_without_downgrading() {
    for (version, code, message) in [(CURRENT, 0, "up to date"), (NEWER, 10, "Update available"), (OLDER, 0, "ahead")] {
        let out = mock(cli(&["update", "--check"]), latest(version), code).await;
        assert!(out.contains(&format!("installed: {CURRENT}, latest stable: {version}")), "{out}");
        assert!(out.contains(message), "{out}");
    }
    let mut cmd = cli(&["update"]);
    cmd.env("FLATPAK_ID", "example.test");
    let out = mock(cmd, vec![redirect("/releases/latest", &format!("tag/v{CURRENT}"))], 0).await;
    assert!(out.contains("up to date"));
}

#[tokio::test]
async fn explicit_version_skips_latest_and_permits_an_older_target() {
    let out = mock(cli(&["upgrade", "--check", "--version", OLDER]), vec![sums(OLDER)], 10).await;
    assert!(out.contains(&format!("requested: {OLDER}")) && out.contains("downgrade"));
    mock(cli(&["update", "--version", &format!("v{CURRENT}"), "--check"]), vec![sums(CURRENT)], 0).await;
    for bad in ["1.2.3-beta", "v00.1.0", "1.2"] {
        check(cli(&["update", "--version", bad]).output().await.unwrap(), 2);
    }
    let help = check(cli(&["--help"]).output().await.unwrap(), 0);
    assert!(help.contains("upgrade"));
    assert_eq!(check(cli(&["--version"]).output().await.unwrap(), 0).trim(), format!("opendyv {CURRENT}"));
}

#[tokio::test]
async fn managed_update_directs_user_to_package_manager() {
    let mut cmd = cli(&["update"]);
    cmd.env("FLATPAK_ID", "example.test").env_remove("SNAP");
    let tag = redirect("/releases/latest", &format!("tag/v{NEWER}"));
    assert!(mock(cmd, vec![tag.clone()], 0).await.contains("flatpak"));

    let mut check = cli(&["update", "--check"]);
    check.env("FLATPAK_ID", "example.test");
    let err = mock(check, vec![tag, ok(&sums(NEWER).0, "")], 1).await;
    assert!(err.contains("missing from SHA256SUMS"));
}

#[tokio::test]
async fn lookup_errors_are_distinct_from_usage_errors() {
    let mut replies = latest(NEWER);
    replies[1] = ok(&sums(NEWER).0, &format!("{}  different.tar.gz\n", "ff".repeat(32)));
    let err = mock(cli(&["update", "--check"]), replies, 1).await;
    assert!(err.contains("missing from SHA256SUMS"), "{err}");

    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/private", server.local_addr().unwrap());
    drop(server);
    for bad in [&base, "http://mirror.test/private", "https://private@mirror.test", "https://mirror.test/?private"] {
        let out = cli(&["update", "--check"]).env("OPENDYV_RELEASES_URL", bad).output().await.unwrap();
        check(out, 1);
    }
}

#[tokio::test]
async fn rejects_malformed_tags_and_limits_redirects_without_printing_locations() {
    for target in ["/tag/v1.2.3-private", "http://other.test/private", "/tag/v01.2.3?private"] {
        mock(cli(&["update", "--check"]), vec![redirect("/releases/latest", target)], 1).await;
    }
    let hops = vec![redirect("/releases/latest", "/releases/latest"); 5];
    let err = mock(cli(&["update", "--check"]), hops, 1).await;
    assert!(err.contains("too many"));
    let path = sums(NEWER).0;
    let mut replies = vec![redirect(&path, &path); 5];
    replies.push(sums(NEWER));
    mock(cli(&["update", "--check", "--version", NEWER]), replies, 10).await;
    let replies = vec![
        redirect(&path, "/private?signature=private"),
        ("/private?signature=private".into(), "403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".into()),
    ];
    let err = mock(cli(&["update", "--check", "--version", NEWER]), replies, 1).await;
    assert!(err.contains("403"));
}

#[tokio::test]
async fn checksum_lookup_rejects_a_sixth_redirect_and_oversized_body() {
    let path = sums(NEWER).0;
    let args = ["update", "--check", "--version", NEWER];
    let err = mock(cli(&args), vec![redirect(&path, &path); 6], 1).await;
    assert!(err.contains("too many"));
    let err = mock(cli(&args), vec![ok(&path, &"a".repeat(1024 * 1024 + 1))], 1).await;
    assert!(err.contains("exceeds"));
}
