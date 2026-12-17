#![cfg(any(
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"),
    all(target_os = "macos", any(target_arch = "x86_64", target_arch = "aarch64"))
))]

use std::collections::HashMap;
use std::fs::{self, Permissions};
use std::io::{BufRead, BufReader as StdBufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout, Command};
use tokio::time::timeout;

const BIN: &str = env!("CARGO_BIN_EXE_opendyv");
const CURRENT: &str = env!("CARGO_PKG_VERSION");
const NEWER: &str = "1000.0.0";
const WAIT: Duration = Duration::from_secs(30);
const GOOD: &str = "#!/bin/sh\n[ \"$1\" = --version ] || exit 1\necho 'opendyv 1000.0.0'\n";
const GH: &str = r#"#!/bin/sh
case "$*" in
  --version) echo "gh version 2.49.0" ;;
  "auth token --hostname github.com") echo synthetic ;;
  "attestation verify "*" -R OttoOps/opendyv --hostname github.com") exit 0 ;;
  *) exit 3 ;;
esac
"#;

fn target() -> &'static str {
    if cfg!(target_os = "linux") {
        "x86_64-unknown-linux-gnu"
    } else if cfg!(target_arch = "aarch64") {
        "aarch64-apple-darwin"
    } else {
        "x86_64-apple-darwin"
    }
}

fn archive(script: &str) -> Vec<u8> {
    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let mut header = tar::Header::new_gnu();
    header.set_size(script.len() as u64);
    header.set_mode(0o755);
    header.set_cksum();
    archive.append_data(&mut header, format!("opendyv-{NEWER}-{}/opendyv", target()), script.as_bytes()).unwrap();
    archive.into_inner().unwrap().finish().unwrap()
}

/// Answers each release path with its fixed reply, as often as asked, and counts the requests.
fn releases(script: &str) -> (String, Arc<Mutex<Vec<String>>>) {
    let name = format!("opendyv-{NEWER}-{}.tar.gz", target());
    let archive = archive(script);
    let mut replies: HashMap<String, Vec<u8>> = HashMap::new();
    let found = |location: &str| {
        format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
            .into_bytes()
    };
    let ok = |body: &[u8]| {
        let mut reply =
            format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        reply.extend_from_slice(body);
        reply
    };
    replies.insert("/releases/latest".into(), found(&format!("tag/v{NEWER}")));
    let sums = format!("{:x}  {name}\n", Sha256::digest(&archive));
    replies.insert(format!("/releases/download/v{NEWER}/SHA256SUMS"), ok(sums.as_bytes()));
    replies.insert(format!("/releases/download/v{NEWER}/{name}"), ok(&archive));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/releases/", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&asked);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = StdBufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
                line.clear();
            }
            let path = request.split_whitespace().nth(1).unwrap_or_default().to_owned();
            let reply = replies.get(&path).cloned().unwrap_or_else(|| {
                b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_vec()
            });
            log.lock().unwrap().push(path);
            let _ = stream.write_all(&reply);
        }
    });
    (base, asked)
}

struct Install {
    root: tempfile::TempDir,
    exe: PathBuf,
}

impl Install {
    fn standalone() -> Self {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        fs::set_permissions(&bin, Permissions::from_mode(0o755)).unwrap();
        let exe = bin.join("opendyv");
        fs::copy(BIN, &exe).unwrap();
        fs::set_permissions(&exe, Permissions::from_mode(0o750)).unwrap();
        fs::write(root.path().join("gh"), GH).unwrap();
        fs::set_permissions(root.path().join("gh"), Permissions::from_mode(0o700)).unwrap();
        let config = root.path().join("config");
        fs::create_dir(&config).unwrap();
        fs::set_permissions(&config, Permissions::from_mode(0o700)).unwrap();
        Self { root, exe }
    }

    fn config(&self) -> PathBuf {
        self.root.path().join("config")
    }

    fn version(&self) -> String {
        let output = std::process::Command::new(&self.exe).arg("--version").output().unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn entries(&self) -> usize {
        fs::read_dir(self.exe.parent().unwrap()).unwrap().count()
    }
}

struct Client {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
}

impl Client {
    async fn start(exe: &Path, install: &Install, releases: &str, env: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new(exe);
        cmd.args(["mcp", "--dry-run", "--no-video"])
            .env("OPENDYV_CONFIG_DIR", install.config())
            .env("OPENDYV_RELEASES_URL", releases)
            .env("OPENDYV_GH", install.root.path().join("gh"))
            .env("RUST_LOG", "warn")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        for key in ["CI", "OPENDYV_NO_UPDATE_CHECK", "GH_TOKEN", "GITHUB_TOKEN", "SNAP", "FLATPAK_ID", "MARKER"] {
            cmd.env_remove(key);
        }
        cmd.envs(env.iter().copied());
        let mut child = loop {
            match cmd.spawn() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                result => break result.unwrap(),
            }
        };
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut client = Self { child, lines };
        client
            .send(json!({"id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{}}}))
            .await;
        assert_eq!(client.read().await["id"], 0);
        client.send(json!({"method":"notifications/initialized"})).await;
        client
    }

    async fn send(&mut self, mut message: Value) {
        message["jsonrpc"] = json!("2.0");
        self.child.stdin.as_mut().unwrap().write_all(format!("{message}\n").as_bytes()).await.unwrap();
    }

    async fn read(&mut self) -> Value {
        let line = timeout(WAIT, self.lines.next_line()).await.unwrap().unwrap().expect("unexpected MCP EOF");
        let message: Value = serde_json::from_str(&line).unwrap_or_else(|_| panic!("stdout carried {line:?}"));
        assert_eq!(message["jsonrpc"], "2.0", "{line}");
        message
    }

    async fn call(&mut self, id: u32, name: &str) -> (Value, bool) {
        self.send(json!({"id":id,"method":"tools/call","params":{"name":name,"arguments":{}}})).await;
        self.result(id).await
    }

    async fn result(&mut self, id: u32) -> (Value, bool) {
        let message = self.read().await;
        assert_eq!(message["id"], id, "{message}");
        let result = &message["result"];
        let data = result["structuredContent"].clone();
        assert_eq!(serde_json::from_str::<Value>(result["content"][0]["text"].as_str().unwrap()).unwrap(), data);
        (data, result["isError"] == true)
    }

    async fn finish(mut self) {
        drop(self.child.stdin.take());
        assert!(timeout(WAIT, self.child.wait()).await.unwrap().unwrap().success());
        assert_eq!(self.lines.next_line().await.unwrap(), None);
    }
}

async fn saved(path: &Path) -> String {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Ok(text) = fs::read_to_string(path)
            && text.contains(&format!(r#""latest":"{NEWER}""#))
        {
            return text;
        }
        assert!(Instant::now() < deadline, "{} never named {NEWER}", path.display());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn an_agent_checks_dismisses_and_installs_a_standalone_update() {
    let install = Install::standalone();
    let (base, asked) = releases(GOOD);
    let mut client = Client::start(&install.exe, &install, &base, &[]).await;
    let checked = install.config().join("update-check.json");
    saved(&checked).await;
    fs::remove_file(&checked).unwrap();

    let (none, error) = client.call(1, "opendyv_update_dismiss").await;
    assert!(!error);
    assert_eq!(none["dismissed"], Value::Null, "{none}");

    let lock = install.config().join("update-check.lock");
    let held = fs::OpenOptions::new().write(true).create(true).truncate(false).open(lock).unwrap();
    held.lock().unwrap();
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        drop(held);
    });
    let (status, error) = client.call(2, "opendyv_update_check").await;
    release.await.unwrap();
    assert!(!error, "{status}");
    assert_eq!(status["installed"], CURRENT);
    assert_eq!(status["latest"], NEWER);
    assert_eq!(status["update_available"], true);
    assert_eq!(status["notice_dismissed"], false);
    assert_eq!(status["install"], "standalone");
    assert_eq!(status["restart_required"], false);
    assert_eq!(status["next_step"], "Call opendyv_update to install it.");
    assert_eq!(status["save_error"], Value::Null, "{status}");
    assert!(fs::read_to_string(&checked).unwrap().contains(NEWER), "the check did not save its answer");

    let (dismissed, error) = client.call(3, "opendyv_update_dismiss").await;
    assert!(!error);
    assert_eq!(dismissed["dismissed"], NEWER, "{dismissed}");
    let (status, _) = client.call(4, "opendyv_update_check").await;
    assert_eq!(status["notice_dismissed"], true, "{status}");

    let (updated, error) = client.call(5, "opendyv_update").await;
    assert!(!error, "{updated}");
    assert_eq!(updated["outcome"], "updated");
    assert_eq!(updated["installed"], CURRENT);
    assert_eq!(updated["latest"], NEWER);
    assert_eq!(updated["restart_required"], true);
    assert_eq!(updated["provenance"], json!(["Verified build provenance for OttoOps/opendyv."]));
    assert!(updated["message"].as_str().unwrap().contains("Restart the opendyv MCP server"), "{updated}");
    assert_eq!(install.version(), format!("opendyv {NEWER}"));
    assert_eq!(install.entries(), 1, "the update left files beside the binary");

    let lookups = asked.lock().unwrap().len();
    let (again, error) = client.call(6, "opendyv_update").await;
    assert!(!error, "{again}");
    assert_eq!(again["outcome"], "restart_required", "{again}");
    assert_eq!(asked.lock().unwrap().len(), lookups, "a second install needs no lookup");

    let (status, error) = client.call(7, "opendyv_update_check").await;
    assert!(!error, "{status}");
    assert_eq!(status["update_available"], false, "{status}");
    assert_eq!(status["restart_required"], true);
    assert_eq!(status["next_step"], format!("opendyv {NEWER} is installed. Restart the opendyv MCP server to run it."));

    let (repeat, error) = client.call(8, "opendyv_update_dismiss").await;
    assert!(!error, "{repeat}");
    assert_eq!(repeat["dismissed"], Value::Null, "{repeat}");

    fs::remove_file(&checked).unwrap();
    fs::create_dir(&checked).unwrap();
    let (unsaved, error) = client.call(9, "opendyv_update_check").await;
    assert!(!error, "{unsaved}");
    assert_eq!(unsaved["latest"], NEWER, "{unsaved}");
    assert!(unsaved["save_error"].as_str().is_some_and(|why| why.contains("update-check.json")), "{unsaved}");
    client.finish().await;
}

#[tokio::test]
async fn a_managed_install_gets_its_package_manager_and_keeps_its_binary() {
    let install = Install::standalone();
    let (base, asked) = releases(GOOD);
    let mut client = Client::start(&install.exe, &install, &base, &[("SNAP", "example")]).await;

    let (status, error) = client.call(1, "opendyv_update_check").await;
    assert!(!error, "{status}");
    assert_eq!(status["install"], "managed");
    assert_eq!(status["manager"], "snap");
    assert_eq!(status["next_step"], "Use snap to update this installation of opendyv.");

    let (managed, error) = client.call(2, "opendyv_update").await;
    assert!(!error, "{managed}");
    assert_eq!(managed["outcome"], "managed");
    assert_eq!(managed["restart_required"], false);
    assert_eq!(managed["message"], "Use snap to update this installation of opendyv.");
    assert_eq!(install.version(), format!("opendyv {CURRENT}"));
    assert_eq!(install.entries(), 1);
    assert!(asked.lock().unwrap().iter().all(|path| !path.ends_with(".tar.gz")), "a managed install downloaded");
    client.finish().await;
}

#[tokio::test]
async fn cancelling_or_closing_mid_update_keeps_the_old_binary_and_no_scratch() {
    let script = "#!/bin/sh\ntouch \"$MARKER\"\nexec sleep 15\n";
    for close in [false, true] {
        let install = Install::standalone();
        let (base, _) = releases(script);
        let marker = install.root.path().join("ran");
        let marker_env = marker.to_str().unwrap().to_owned();
        let mut client = Client::start(&install.exe, &install, &base, &[("MARKER", &marker_env)]).await;
        client.send(json!({"id":1,"method":"tools/call","params":{"name":"opendyv_update","arguments":{}}})).await;
        let deadline = Instant::now() + WAIT;
        while !marker.exists() {
            assert!(Instant::now() < deadline, "the candidate never ran");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if close {
            drop(client.child.stdin.take());
        } else {
            client.send(json!({"method":"notifications/cancelled","params":{"requestId":1}})).await;
        }
        let (failed, error) = client.result(1).await;
        assert!(error, "{failed}");
        assert!(failed["error"].as_str().unwrap().contains("interrupted"), "{failed}");
        assert_eq!(install.version(), format!("opendyv {CURRENT}"));
        assert_eq!(install.entries(), 1, "the interrupted update left files beside the binary");
        client.finish().await;
    }
}

#[tokio::test]
async fn cancelling_or_closing_during_the_lookup_stops_the_update_at_once() {
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/releases/", silent.local_addr().unwrap());
    for close in [false, true] {
        let install = Install::standalone();
        let mut client = Client::start(&install.exe, &install, &base, &[]).await;
        client.send(json!({"id":1,"method":"tools/call","params":{"name":"opendyv_update","arguments":{}}})).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        client
            .send(json!({"id":2,"method":"tools/call","params":{"name":"opendyv_update_dismiss","arguments":{}}}))
            .await;
        let busy = client.read().await;
        assert_eq!((busy["id"].clone(), busy["error"]["code"].clone()), (json!(2), json!(-32000)), "{busy}");
        let asked = Instant::now();
        if close {
            drop(client.child.stdin.take());
        } else {
            client.send(json!({"method":"notifications/cancelled","params":{"requestId":1}})).await;
        }
        let (failed, error) = client.result(1).await;
        assert!(error && failed["error"].as_str().unwrap().contains("interrupted"), "{failed}");
        assert!(asked.elapsed() < Duration::from_secs(5), "the lookup held the update for {:?}", asked.elapsed());
        assert_eq!(install.version(), format!("opendyv {CURRENT}"));
        client.finish().await;
    }
}
