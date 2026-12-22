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
    cmd.args(args).env("TOKIO_WORKER_THREADS", "2").env("RUST_LOG", "trace").kill_on_drop(true);
    cmd
}

fn check(output: Output, expected: i32) -> String {
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(expected), "{stdout}\n{stderr}");
    let temp = std::env::temp_dir().canonicalize().unwrap();
    let leaks = |text: &str| text.replace(temp.to_str().unwrap(), "").contains("private");
    assert!(!leaks(&stdout) && !leaks(&stderr), "{stdout}\n{stderr}");
    if expected == 0 || expected == 10 {
        assert!(stderr.is_empty(), "{stderr}");
        stdout
    } else {
        stderr
    }
}

type Reply = (String, Vec<u8>);

fn redirect(path: &str, location: &str) -> Reply {
    (
        path.into(),
        format!("302 Found\r\nLocation: {location}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").into_bytes(),
    )
}

fn ok(path: &str, body: &str) -> Reply {
    bytes(path, body.as_bytes())
}

fn bytes(path: &str, body: &[u8]) -> Reply {
    let mut response = format!("200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
    response.extend_from_slice(body);
    (path.into(), response)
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
            client.write_all(b"HTTP/1.1 ").await.unwrap();
            client.write_all(&response).await.unwrap();
        }
    };
    let mut pending = Box::pin(serve);
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        let mut output = Box::pin(async {
            loop {
                match cmd.output().await {
                    Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    result => break result.unwrap(),
                }
            }
        });
        tokio::select! {
            biased;
            () = &mut pending => output.await,
            early = &mut output => panic!("updater exited before fetching expected assets: {early:?}"),
        }
    })
    .await
    .expect("update or mock server did not finish");
    check(result, code)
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

#[cfg(unix)]
mod standalone {
    use std::fs::{self, File, Permissions};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::PathBuf;

    use flate2::{Compression, write::GzEncoder};
    use sha2::{Digest, Sha256};

    use super::*;

    const GOOD: &str = "#!/bin/sh\n[ \"$1\" = --version ] || exit 1\necho 'opendyv 1000.0.0'\n";
    const GH: &str = r#"#!/bin/sh
case "$*" in
  --version) echo "gh version ${VERSION:-2.49.0}" ;;
  "auth token --hostname github.com")
    case "$AUTH" in
      signed-in) echo private ;;
      empty) exit 0 ;;
      broken) echo private >&2; exit 1 ;;
      *) exit 1 ;;
    esac ;;
  "config get -h github.com user")
    case "$AUTH" in
      configured) echo private ;;
      ambiguous) echo private >&2; exit 1 ;;
      *) echo 'could not find key "user"' >&2; exit 1 ;;
    esac ;;
  "attestation verify "*" -R OttoOps/opendyv --hostname github.com")
    [ "$GH_HOST" = github.com ] && [ -s "$3" ] || exit 2
    echo private >&2
    exit "${VERIFY:-0}" ;;
  *) exit 3 ;;
esac
"#;

    struct Sandbox {
        root: tempfile::TempDir,
        exe: PathBuf,
        inode: u64,
        gid: u32,
    }

    impl Sandbox {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let bin = root.path().join("bin");
            fs::create_dir(&bin).unwrap();
            fs::set_permissions(&bin, Permissions::from_mode(0o755)).unwrap();
            let exe = bin.join("opendyv");
            fs::copy(BIN, &exe).unwrap();
            fs::set_permissions(&exe, Permissions::from_mode(0o750)).unwrap();
            let inode = exe.metadata().unwrap().ino();
            let gh = root.path().join("gh");
            fs::write(&gh, GH).unwrap();
            fs::set_permissions(gh, Permissions::from_mode(0o700)).unwrap();
            let gid = exe.metadata().unwrap().gid();
            Self { root, exe, inode, gid }
        }

        fn update(&self) -> Command {
            let mut cmd = Command::new(&self.exe);
            cmd.arg("update")
                .kill_on_drop(true)
                .env("OPENDYV_CONFIG_DIR", self.root.path().join("config"))
                .env("OPENDYV_GH", self.root.path().join("gh"))
                .env("TOKIO_WORKER_THREADS", "2")
                .env("AUTH", "signed-in")
                .env("GH_HOST", "example.test")
                .env("RUST_LOG", "trace");
            for key in [
                "GH_TOKEN",
                "GITHUB_TOKEN",
                "SNAP",
                "FLATPAK_ID",
                "CARGO_TARGET_DIR",
                "VERSION",
                "VERIFY",
                "CI",
                "OPENDYV_NO_UPDATE_CHECK",
            ] {
                cmd.env_remove(key);
            }
            cmd
        }

        async fn installed(&self, version: &str) {
            let output = Command::new(&self.exe).arg("--version").output().await.unwrap();
            assert_eq!(check(output, 0).trim(), format!("opendyv {version}"));
            let metadata = self.exe.metadata().unwrap();
            assert_eq!(metadata.mode() & 0o777, 0o750);
            assert_eq!(metadata.gid(), self.gid);
            assert_eq!(metadata.ino() == self.inode, version == CURRENT);
            assert_eq!(fs::read_dir(self.exe.parent().unwrap()).unwrap().count(), 1);
        }
    }

    fn stem() -> String {
        #[cfg(target_os = "linux")]
        let target = "x86_64-unknown-linux-gnu";
        #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
        let target = "x86_64-apple-darwin";
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let target = "aarch64-apple-darwin";
        format!("opendyv-{NEWER}-{target}")
    }

    fn tar(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for (name, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            archive.append_data(&mut header, format!("{}/{name}", stem()), data.as_bytes()).unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap()
    }

    fn release(archive: &[u8]) -> Vec<Reply> {
        let name = format!("{}.tar.gz", stem());
        let digest = format!("{:X}", Sha256::digest(archive));
        vec![
            redirect("/releases/latest", &format!("tag/v{NEWER}")),
            ok(&sums(NEWER).0, &format!("{digest}  {name}\n")),
            redirect(&format!("/releases/download/v{NEWER}/{name}"), "/archive?private"),
            bytes("/archive?private", archive),
        ]
    }

    fn package(script: &str) -> Vec<Reply> {
        release(&tar(&[("README", "ignored"), ("opendyv", script)]))
    }

    #[tokio::test]
    async fn applies_only_after_provenance_or_a_clear_skip() {
        for (auth, message) in
            [("signed-in", "Verified build provenance"), ("signed-out", "not signed in"), ("absent", "not installed")]
        {
            let sandbox = Sandbox::new();
            let dismissal = sandbox.root.path().join("config/update-dismissed.json");
            let mut cmd = sandbox.update();
            cmd.env("AUTH", auth);
            let kept = if auth == "absent" {
                cmd.env("OPENDYV_GH", sandbox.root.path().join("absent"));
                fs::create_dir_all(dismissal.parent().unwrap()).unwrap();
                fs::set_permissions(dismissal.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
                fs::write(&dismissal, r#"{"version":"2000.0.0"}"#).unwrap();
                "2000.0.0"
            } else {
                NEWER
            };
            let out = mock(cmd, package(GOOD), 0).await;
            assert!(out.contains(message) && out.contains("Updated opendyv"), "{out}");
            sandbox.installed(NEWER).await;
            let dismissed = fs::read_to_string(&dismissal).unwrap();
            assert!(dismissed.contains(kept), "the install did not keep the newest dismissal: {dismissed}");
        }
    }

    fn other_group(primary: u32) -> Option<u32> {
        let groups = std::process::Command::new("id").arg("-G").output().unwrap();
        std::str::from_utf8(&groups.stdout)
            .unwrap()
            .split_whitespace()
            .filter_map(|group| group.parse::<u32>().ok())
            .find(|gid| *gid != primary)
    }

    #[tokio::test]
    async fn preserves_a_different_execution_group_when_available() {
        let mut sandbox = Sandbox::new();
        let Some(gid) = other_group(sandbox.gid) else { return };
        std::os::unix::fs::chown(&sandbox.exe, None, Some(gid)).unwrap();
        sandbox.gid = gid;
        mock(sandbox.update(), package(GOOD), 0).await;
        sandbox.installed(NEWER).await;
    }

    #[tokio::test]
    async fn provenance_failure_or_ambiguity_never_runs_the_candidate() {
        let sandbox = Sandbox::new();
        for (key, value, message) in [
            ("VERIFY", "1", "provenance verification failed"),
            ("AUTH", "configured", "gh authentication"),
            ("AUTH", "ambiguous", "gh authentication"),
            ("AUTH", "broken", "gh authentication"),
            ("AUTH", "empty", "no token"),
            ("GH_TOKEN", "private", "gh authentication"),
            ("GITHUB_TOKEN", "private", "gh authentication"),
            ("VERSION", "2.48.9", "2.49"),
            ("VERSION", "unknown", "2.49"),
        ] {
            let mut cmd = sandbox.update();
            let marker = sandbox.root.path().join("ran");
            cmd.env("MARKER", &marker).env(key, value);
            if key.ends_with("_TOKEN") {
                cmd.env("AUTH", "signed-out");
            }
            let err = mock(cmd, package("#!/bin/sh\ntouch \"$MARKER\"\n"), 1).await;
            assert!(err.contains(message) && !marker.exists(), "{err}");
            sandbox.installed(CURRENT).await;
        }
    }

    #[tokio::test]
    async fn installed_but_unlaunchable_gh_is_not_an_absent_gh() {
        let sandbox = Sandbox::new();
        fs::write(sandbox.root.path().join("gh"), "#!/nonexistent/interpreter\n").unwrap();
        let err = mock(sandbox.update(), package(GOOD), 1).await;
        assert!(err.contains("cannot run gh"), "{err}");
        sandbox.installed(CURRENT).await;
    }

    #[tokio::test]
    async fn rejects_bad_downloads_and_candidates_before_replacement() {
        let sandbox = Sandbox::new();
        let mut mismatch = release(b"invalid");
        mismatch[3] = bytes("/archive?private", b"tampered");
        let mut unsafe_redirect = package(GOOD);
        unsafe_redirect[3] = redirect("/archive?private", "http://example.test/private");
        let mut truncated = tar(&[("opendyv", GOOD)]);
        truncated.pop();
        for (replies, message) in [
            (release(&truncated), "cannot extract"),
            (mismatch, "SHA-256 mismatch"),
            (unsafe_redirect, "unsafe release redirect"),
            (release(b"invalid gzip"), "cannot extract"),
            (release(&tar(&[("nested/opendyv", GOOD)])), "missing"),
            (release(&tar(&[("opendyv", GOOD), ("opendyv", GOOD)])), "duplicate"),
            (package(&format!("{GOOD}rm \"$0\" && ln -s /dev/null \"$0\"")), "staged executable changed"),
            (package(&format!("{GOOD}echo changed > \"$0\"")), "staged executable changed"),
            (package("#!/nonexistent/interpreter\n"), "cannot run extracted"),
            (package("#!/bin/sh\necho opendyv 1.0.0"), "failed --version"),
            (package(&format!("{GOOD}echo private")), "failed --version"),
            (package(&format!("{GOOD}exit 1")), "failed --version"),
            (package(&format!("#!/bin/sh\nrm \"$0\"\necho opendyv {NEWER}")), "No such file"),
        ] {
            let error = mock(sandbox.update(), replies, 1).await;
            assert!(error.contains(message), "{error}");
            sandbox.installed(CURRENT).await;
        }
    }

    #[tokio::test]
    async fn a_release_without_this_platform_changes_nothing() {
        let sandbox = Sandbox::new();
        let without = || {
            let other = format!("{}  opendyv-{NEWER}-other.tar.gz\n", "ab".repeat(32));
            vec![redirect("/releases/latest", &format!("tag/v{NEWER}")), ok(&sums(NEWER).0, &other)]
        };
        for args in [&[][..], &["--check"]] {
            let mut cmd = sandbox.update();
            cmd.args(args);
            let err = mock(cmd, without(), 1).await;
            assert!(err.contains(&format!("no release asset for this platform: {}.tar.gz missing", stem())), "{err}");
            assert!(err.contains("#build-from-source"), "{err}");
            sandbox.installed(CURRENT).await;
        }
    }

    #[tokio::test]
    async fn termination_during_version_check_cleans_both_temporary_paths() {
        let sandbox = Sandbox::new();
        for signal in ["INT", "HUP", "TERM"] {
            let candidate = format!("#!/bin/sh\nkill -{signal} \"$PPID\"\nexec sleep 15");
            let err = mock(sandbox.update(), package(&candidate), 1).await;
            assert!(err.contains("interrupted"), "{err}");
            sandbox.installed(CURRENT).await;
        }
    }

    #[tokio::test]
    async fn preflight_refuses_contention_and_read_only_installs_but_check_still_works() {
        let sandbox = Sandbox::new();
        let dir = sandbox.exe.parent().unwrap();
        let lock = File::open(dir).unwrap();
        lock.try_lock().unwrap();
        let err = mock(sandbox.update(), vec![], 1).await;
        assert!(err.contains("another opendyv update"), "{err}");
        fs::set_permissions(dir, Permissions::from_mode(0o555)).unwrap();
        let mut check = sandbox.update();
        check.arg("--check");
        mock(check, latest(NEWER), 10).await;
        drop(lock);
        let err = mock(sandbox.update(), vec![], 1).await;
        fs::set_permissions(dir, Permissions::from_mode(0o755)).unwrap();
        let canonical = dir.canonicalize().unwrap();
        let named = |kind: &str, path: &std::path::Path, problem: &str| {
            format!("installation {kind} {} {problem}", path.display())
        };
        let problem = "is not writable and searchable by its owner, update manually";
        assert!(err.contains(&named("directory", &canonical, problem)), "{err}");
        let exe = canonical.join("opendyv");
        let link = sandbox.root.path().join("link");
        for (kind, path, mode, original, problem) in [
            ("directory", &canonical, 0o757, 0o755, "is world-writable"),
            ("binary", &exe, 0o752, 0o750, "is world-writable"),
            ("binary", &exe, 0o4750, 0o750, "has the setuid or setgid bit set"),
            ("binary", &exe, 0o750, 0o750, "has 2 hard links"),
            ("binary", &exe, 0o550, 0o750, "is not a writable file"),
            ("binary", &exe, 0o570, 0o750, "is not writable by its owner"),
        ] {
            fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
            if problem.contains("links") {
                fs::hard_link(path, &link).unwrap();
            }
            let err = mock(sandbox.update(), vec![], 1).await;
            fs::set_permissions(path, Permissions::from_mode(original)).unwrap();
            let _ = fs::remove_file(&link);
            assert!(err.contains(&named(kind, path, problem)), "{err}");
        }
        #[cfg(target_os = "linux")]
        if std::process::Command::new("setfacl")
            .arg("-m")
            .arg("u:0:r-x")
            .arg(&canonical)
            .status()
            .is_ok_and(|s| s.success())
        {
            let err = mock(sandbox.update(), vec![], 1).await;
            assert!(std::process::Command::new("setfacl").arg("-b").arg(&canonical).status().unwrap().success());
            assert!(err.contains(&named("directory", &canonical, "has an extended access control list")), "{err}");
        }
        if let Some(gid) = other_group(sandbox.gid) {
            let problem = format!("is writable by group {gid}, which");
            for (kind, path, mode, original) in
                [("directory", &canonical, 0o775, 0o755), ("binary", &exe, 0o770, 0o750)]
            {
                let owner = path.metadata().unwrap().gid();
                std::os::unix::fs::chown(path, None, Some(gid)).unwrap();
                fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
                let err = mock(sandbox.update(), vec![], 1).await;
                std::os::unix::fs::chown(path, None, Some(owner)).unwrap();
                fs::set_permissions(path, Permissions::from_mode(original)).unwrap();
                assert!(err.contains(&named(kind, path, &problem)), "{err}");
            }
        }
        sandbox.installed(CURRENT).await;
        mock(sandbox.update(), latest(CURRENT), 0).await;
        sandbox.installed(CURRENT).await;
    }

    #[tokio::test]
    async fn managed_install_never_stages_a_binary() {
        let sandbox = Sandbox::new();
        let tag = redirect("/releases/latest", &format!("tag/v{NEWER}"));
        let mut snap = sandbox.update();
        snap.env("SNAP", "example");
        assert!(mock(snap, vec![tag.clone()], 0).await.contains("snap"));
        sandbox.installed(CURRENT).await;
        for metadata in [r#"{"installs":{"example":{"bins":["opendyv"]}}}"#, "invalid"] {
            fs::write(sandbox.root.path().join(".crates2.json"), metadata).unwrap();
            assert!(mock(sandbox.update(), vec![tag.clone()], 0).await.contains("Cargo"));
            sandbox.installed(CURRENT).await;
        }
    }
}
