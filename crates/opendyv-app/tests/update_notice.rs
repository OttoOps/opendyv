#![cfg(unix)]

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const BIN: &str = env!("CARGO_BIN_EXE_opendyv");
const CURRENT: &str = env!("CARGO_PKG_VERSION");
const NEWER: &str = "1000.0.0";

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

fn unused_releases() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}/releases", listener.local_addr().unwrap())
}

fn seed(config: &Path, source: &str, latest: &str) {
    let checked = format!(r#"{{"source":"{source}","latest":"{latest}","checked_at":{},"tried_at":0}}"#, now());
    fs::write(config.join("update-check.json"), checked).unwrap();
}

fn config() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    dir
}

fn opendyv(config: &Path, releases: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .env("OPENDYV_CONFIG_DIR", config)
        .env("OPENDYV_RELEASES_URL", releases)
        .env_remove("CI")
        .env_remove("OPENDYV_NO_UPDATE_CHECK")
        .stdin(Stdio::null());
    cmd
}

fn cloexec(fd: &OwnedFd) {
    assert_eq!(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) }, 0);
}

fn pty() -> (File, OwnedFd) {
    let (mut master, mut slave) = (-1, -1);
    let opened = unsafe {
        libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut())
    };
    assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    cloexec(&master);
    cloexec(&slave);
    (File::from(master), slave)
}

struct Run {
    stdout: String,
    stderr: String,
    took: Duration,
}

fn on_terminal(mut cmd: Command) -> Run {
    let (mut master, slave) = pty();
    cmd.stdout(Stdio::piped()).stderr(slave);
    let started = Instant::now();
    let mut child = cmd.spawn().unwrap();
    drop(cmd);
    let terminal = thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut buf = [0; 4096];
        loop {
            match master.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => bytes.extend_from_slice(&buf[..n]),
                Err(err) if err.raw_os_error() == Some(libc::EIO) => break,
                Err(err) => panic!("{err}"),
            }
        }
        String::from_utf8(bytes).unwrap().replace("\r\n", "\n")
    });
    let mut stdout = String::new();
    child.stdout.take().unwrap().read_to_string(&mut stdout).unwrap();
    let status = child.wait().unwrap();
    let stderr = terminal.join().unwrap();
    let took = started.elapsed();
    assert!(status.success(), "{stdout}\n{stderr}");
    Run { stdout, stderr, took }
}

fn notice(latest: &str) -> String {
    format!("opendyv {latest} is available (installed: {CURRENT}).")
}

fn wait_for(path: &Path, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !fs::read_to_string(path).is_ok_and(|text| text.contains(needle)) {
        assert!(Instant::now() < deadline, "{} never contained {needle}", path.display());
        thread::sleep(Duration::from_millis(50));
    }
}

fn serve(listener: TcpListener, reply: impl Fn(&mut TcpStream) + Send + 'static) {
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut line = String::new();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            while reader.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
                line.clear();
            }
            reply(&mut stream);
        }
    });
}

#[test]
fn a_cached_newer_release_follows_the_version_on_a_terminal_only() {
    let config = config();
    let releases = unused_releases();
    seed(config.path(), &releases, NEWER);

    let run = on_terminal(opendyv(config.path(), &releases, &["--version"]));
    assert_eq!(run.stdout, format!("opendyv {CURRENT}\n"));
    assert!(run.stderr.contains(&notice(NEWER)), "{}", run.stderr);
    assert!(run.stderr.contains("opendyv update --dismiss"), "{}", run.stderr);

    let help = on_terminal(opendyv(config.path(), &releases, &["--help"]));
    assert!(help.stderr.contains(&notice(NEWER)), "{}", help.stderr);
    assert!(!help.stdout.contains("is available"), "{}", help.stdout);

    for args in [&["update", "--help"][..], &["mcp", "--help"], &["doctor", "--json", "--help"], &["help", "run"]] {
        let run = on_terminal(opendyv(config.path(), &releases, args));
        assert_eq!(run.stderr, "", "{args:?}");
    }

    let piped = opendyv(config.path(), &releases, &["--version"]).output().unwrap();
    assert_eq!(String::from_utf8(piped.stdout).unwrap(), format!("opendyv {CURRENT}\n"));
    assert!(piped.stderr.is_empty(), "{}", String::from_utf8_lossy(&piped.stderr));
}

#[test]
fn opting_out_or_dismissing_hides_the_notice_until_a_newer_release() {
    let config = config();
    let releases = unused_releases();
    seed(config.path(), &releases, NEWER);

    for (key, value) in [("OPENDYV_NO_UPDATE_CHECK", "1"), ("CI", "true")] {
        let mut cmd = opendyv(config.path(), &releases, &["--version"]);
        cmd.env(key, value);
        let run = on_terminal(cmd);
        assert_eq!(run.stderr, "", "{key}");
    }

    let dismissed = opendyv(config.path(), &releases, &["update", "--dismiss"]).output().unwrap();
    assert!(dismissed.status.success());
    assert_eq!(String::from_utf8(dismissed.stdout).unwrap(), format!("Dismissed the notice for opendyv {NEWER}.\n"));
    let again = opendyv(config.path(), &releases, &["update", "--dismiss"]).output().unwrap();
    assert_eq!(String::from_utf8(again.stdout).unwrap(), "No update notice to dismiss.\n");
    let run = on_terminal(opendyv(config.path(), &releases, &["--version"]));
    assert_eq!(run.stderr, "");
    assert_eq!(run.stdout, format!("opendyv {CURRENT}\n"));

    seed(config.path(), &releases, "1001.0.0");
    let run = on_terminal(opendyv(config.path(), &releases, &["--version"]));
    assert!(run.stderr.contains(&notice("1001.0.0")), "{}", run.stderr);

    seed(config.path(), &releases, CURRENT);
    let none = opendyv(config.path(), &releases, &["update", "--dismiss"]).output().unwrap();
    assert_eq!(String::from_utf8(none.stdout).unwrap(), "No update notice to dismiss.\n");
}

#[test]
fn a_stale_check_refreshes_in_the_background_for_the_next_run() {
    let config = config();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let releases = format!("http://{}/releases", listener.local_addr().unwrap());
    serve(listener, |stream| {
        let reply = "HTTP/1.1 302 Found\r\nLocation: tag/v1000.0.0\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
        let _ = stream.write_all(reply.as_bytes());
    });

    let first = on_terminal(opendyv(config.path(), &releases, &["--version"]));
    assert_eq!(first.stderr, "");
    wait_for(&config.path().join("update-check.json"), &format!(r#""latest":"{NEWER}""#));

    let second = on_terminal(opendyv(config.path(), &releases, &["--version"]));
    assert!(second.stderr.contains(&notice(NEWER)), "{}", second.stderr);
    assert!(second.stderr.contains("to update this installation of opendyv"), "{}", second.stderr);
}

#[test]
fn concurrent_checks_make_one_lookup() {
    let config = config();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let releases = format!("http://{}/releases", listener.local_addr().unwrap());
    let lookups = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = lookups.clone();
    serve(listener, move |stream| {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        thread::sleep(Duration::from_millis(500));
        let reply = "HTTP/1.1 302 Found\r\nLocation: tag/v1000.0.0\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
        let _ = stream.write_all(reply.as_bytes());
    });

    let checks: Vec<_> = (0..8)
        .map(|_| {
            opendyv(config.path(), &releases, &["update", "--refresh-cache"]).stdout(Stdio::null()).spawn().unwrap()
        })
        .collect();
    for mut check in checks {
        assert!(check.wait().unwrap().success());
    }
    assert_eq!(lookups.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(fs::read_to_string(config.path().join("update-check.json")).unwrap().contains(NEWER));

    let again = opendyv(config.path(), &releases, &["update", "--refresh-cache"]).status().unwrap();
    assert!(again.success());
    assert_eq!(lookups.load(std::sync::atomic::Ordering::SeqCst), 1, "a fresh answer needs no lookup");
}

#[test]
fn an_unresponsive_release_server_adds_no_wait() {
    let config = config();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let releases = format!("http://{}/releases", listener.local_addr().unwrap());
    let (held, hold) = std::sync::mpsc::channel();
    serve(listener, move |stream| {
        let _ = held.send(stream.try_clone().unwrap());
    });

    let run = on_terminal(opendyv(config.path(), &releases, &["--version"]));
    assert_eq!(run.stdout, format!("opendyv {CURRENT}\n"));
    assert_eq!(run.stderr, "");
    assert!(run.took < Duration::from_secs(5), "took {:?}", run.took);
    let _connection = hold.recv_timeout(Duration::from_secs(15)).expect("the background check never connected");
    assert!(!fs::read_to_string(config.path().join("update-check.json")).unwrap().contains(r#""tried_at":0"#));

    let again = on_terminal(opendyv(config.path(), &releases, &["--version"]));
    assert_eq!(again.stderr, "");
    assert!(again.took < Duration::from_secs(5), "took {:?}", again.took);
    assert!(hold.recv_timeout(Duration::from_secs(1)).is_err(), "a recent try must hold back another check");
}
