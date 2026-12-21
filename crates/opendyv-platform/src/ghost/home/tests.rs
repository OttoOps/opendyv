use super::*;
use crate::{GhostDesktop, GhostHomeChangeKind::*, probe_ghost_readiness};
use anyhow::bail;
use rustix::fs::{XattrFlags, setxattr};
use std::os::unix::fs::symlink;
use std::time::{Duration, Instant};

fn fixture(root: &Path) -> Result<Overlay> {
    prepare(root)?;
    let path = seed_home(root)?;
    Ok(Overlay { bwrap: "bwrap".into(), home: File::open(&path)?, path, started: SystemTime::now() })
}

fn seed_home(root: &Path) -> Result<PathBuf> {
    let path = root.join("home");
    fs::create_dir_all(path.join("tree/nested"))?;
    fs::write(path.join("tree/nested/old"), "gone")?;
    fs::write(path.join("deleted"), "remove")?;
    fs::write(path.join("modified"), "before")?;
    fs::write(path.join("untouched"), "unchanged")?;
    Ok(path)
}

#[test]
fn whiteouts_and_opaque_directories_only_remove_reviewed_entries() -> Result<()> {
    let root = tempfile::tempdir()?;
    let dir = root.path();
    let overlay = fixture(dir)?;
    let upper = dir.join("cow/upper");
    File::create(upper.join("deleted"))?;
    setxattr(upper.join("deleted"), "user.overlay.whiteout", b"y", XattrFlags::empty())?;
    fs::create_dir_all(upper.join("tree/nested"))?;
    setxattr(upper.join("tree"), "user.overlay.opaque", b"y", XattrFlags::empty())?;
    setxattr(&upper, "user.overlay.opaque", b"x", XattrFlags::empty())?;
    fs::write(upper.join("modified"), "after")?;
    fs::write(upper.join("tree/new"), "added")?;
    fs::write(upper.join(".wh.literal"), "real file")?;
    let review = overlay.review(dir)?;
    let changes = review.changes();
    let summary: Vec<_> = changes.iter().map(|c| (c.path.to_str().unwrap(), c.kind)).collect();
    assert_eq!(
        summary,
        [
            (".wh.literal", Added),
            ("deleted", Deleted),
            ("modified", Modified),
            ("tree/nested/old", Deleted),
            ("tree/new", Added)
        ]
    );
    let home = overlay.path;
    assert_eq!(fs::read_to_string(home.join("modified"))?, "before");
    review.apply()?;
    assert_eq!(fs::read_to_string(home.join("modified"))?, "after");
    assert_eq!(fs::read_to_string(home.join("tree/new"))?, "added");
    assert_eq!(fs::read_to_string(home.join("untouched"))?, "unchanged");
    assert!(home.join(".wh.literal").exists());
    assert!(!home.join("deleted").exists() && !home.join("tree/nested/old").exists());
    Ok(())
}

#[test]
fn refuses_links_and_changes_on_either_side_of_review() -> Result<()> {
    for change in ["host", "upper", "ancestor", "link", "during"] {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let mut overlay = fixture(dir)?;
        let home = &overlay.path;
        let upper = dir.join("cow/upper");
        fs::create_dir(upper.join("tree"))?;
        fs::write(upper.join("tree/add"), "approved")?;
        fs::write(upper.join("modified"), "approved")?;
        if change == "during" {
            overlay.started = SystemTime::UNIX_EPOCH;
        }
        let plan = overlay.review(dir)?;
        match change {
            "host" => fs::write(home.join("modified"), "host update")?,
            "upper" => fs::write(upper.join("modified"), "unreviewed")?,
            "ancestor" => {
                fs::rename(home.join("tree"), dir.join("outside"))?;
                symlink(dir.join("outside"), home.join("tree"))?;
            }
            "link" => symlink(home.join("untouched"), upper.join("link"))?,
            _ => (),
        }
        assert!(plan.apply().is_err(), "{change}");
        assert!(!home.join("tree/add").exists());
        let expected = if change == "host" { "host update" } else { "before" };
        assert_eq!(fs::read_to_string(home.join("modified"))?, expected);
        assert_eq!(fs::read_to_string(home.join("untouched"))?, "unchanged");
    }
    Ok(())
}

#[test]
fn keep_rolls_back_an_earlier_add_edit_and_delete_if_a_later_install_fails() -> Result<()> {
    if unsafe { libc::geteuid() } == 0 {
        return Ok(());
    }
    let root = tempfile::tempdir()?;
    let dir = root.path();
    let overlay = fixture(dir)?;
    let upper = dir.join("cow/upper");
    File::create(upper.join("deleted"))?;
    setxattr(upper.join("deleted"), "user.overlay.whiteout", b"y", XattrFlags::empty())?;
    fs::write(upper.join("modified"), "after")?;
    fs::write(upper.join("added"), "new")?;
    fs::create_dir(upper.join("tree"))?;
    fs::write(upper.join("tree/blocked"), "cannot install")?;
    let tree = overlay.path.join("tree");
    fs::set_permissions(&tree, Permissions::from_mode(0o500))?;
    let result = overlay.review(dir)?.apply();
    fs::set_permissions(&tree, Permissions::from_mode(0o700))?;
    let err = result.unwrap_err();
    assert!(err.to_string().contains("tree/blocked"), "{err:#}");
    assert_eq!(fs::read_to_string(overlay.path.join("modified"))?, "before");
    assert_eq!(fs::read_to_string(overlay.path.join("deleted"))?, "remove");
    assert_eq!(fs::read_dir(&overlay.path)?.count(), 4);
    Ok(())
}

#[test]
fn stale_cleanup_handles_restricted_overlay_work_without_following_links() -> Result<()> {
    let base = tempfile::tempdir()?;
    let dir = base.path().join("ghost-stale");
    fs::create_dir(&dir)?;
    prepare(&dir)?;
    let work = dir.join("cow/work/work");
    fs::create_dir(&work)?;
    let outside = base.path().join("outside");
    fs::create_dir(&outside)?;
    let mode = outside.metadata()?.mode();
    fs::write(outside.join("file"), "host")?;
    symlink(&outside, work.join("link"))?;
    fs::set_permissions(work, Permissions::from_mode(0o000))?;
    remove_runtime(&dir)?;
    assert!(!dir.exists());
    assert_eq!(outside.metadata()?.mode(), mode);
    assert_eq!(fs::read_to_string(outside.join("file"))?, "host");
    Ok(())
}

const CHILD: &str = "ghost::home::tests::owner";
const CASE: &str = "OPENDYV_COW_HOME_TEST";

fn offline_ghost(home: &Path) -> Result<GhostDesktop> {
    let overlay =
        Overlay { bwrap: PathBuf::new(), home: File::open(home)?, path: home.to_owned(), started: SystemTime::now() };
    let supervisor = supervisor::Supervisor::reserve(supervisor::runtime_path()?, Some(overlay))?;
    let run = supervisor.profiles();
    let upper = run.parent().unwrap().join("cow/upper");
    fs::write(upper.join("modified"), "after")?;
    File::create(upper.join("deleted"))?;
    setxattr(upper.join("deleted"), "user.overlay.whiteout", b"y", XattrFlags::empty())?;
    fs::create_dir(upper.join("tree"))?;
    setxattr(upper.join("tree"), "user.overlay.opaque", b"y", XattrFlags::empty())?;
    fs::write(upper.join("tree/new"), "new")?;
    let display = crate::DisplayInfo {
        id: 1,
        name: "HEADLESS-1".into(),
        x: 0,
        y: 0,
        width: 480,
        height: 320,
        scale_factor: 1.,
        is_primary: true,
    };
    let target = crate::GhostTarget::from_sockets_for_test(run.join("wayland-0"), run.join("eis"), display);
    Ok(GhostDesktop { target, bridge: None, supervisor })
}

#[test]
fn owner() -> Result<()> {
    let Ok(case) = std::env::var(CASE) else { return Ok(()) };
    if case == "reap" {
        GhostDesktop::reap_stale()?;
        return Ok(());
    }
    if case == "missing" {
        let readiness = probe_ghost_readiness();
        assert_eq!(readiness.cow_home.status, ReadinessStatus::Unavailable);
        assert_eq!(readiness.check.status, ReadinessStatus::Ready);
        return Ok(());
    }
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let base = home.parent().unwrap();
    let (case, ghost) = if let Some(case) = case.strip_prefix("live-") {
        let readiness = probe_ghost_readiness();
        ensure!(readiness.check.status == ReadinessStatus::Ready, "{}", readiness.check.summary);
        ensure!(readiness.cow_home.status == ReadinessStatus::Ready, "{}", readiness.cow_home.summary);
        let mut ghost = GhostDesktop::start_cow_home(480, 320, true)?;
        for arg in ["edit", "verify"] {
            ghost.launch(&[base.join("opendyv-lab").display().to_string(), arg.into()])?;
        }
        (case, ghost)
    } else {
        (case.as_str(), offline_ghost(&home)?)
    };
    let runtime = ghost.runtime_dir().to_owned();
    let session = runtime.parent().unwrap();
    let unchanged = || -> Result<()> {
        assert_eq!(fs::read_to_string(home.join("modified"))?, "before");
        assert!(home.join("tree/nested/old").exists() && home.join("deleted").exists());
        assert!(!home.join("tree/new").exists());
        Ok(())
    };
    unchanged()?;
    assert_eq!(fs::read_to_string(session.join("cow/upper/modified"))?, "after");
    if case == "crash" {
        fs::write(base.join("session"), session.as_os_str().as_encoded_bytes())?;
        std::thread::sleep(Duration::from_secs(30));
        bail!("expected SIGKILL")
    }
    if case == "stop" {
        ghost.stop()?;
    } else {
        let review = ghost.review_home()?;
        GhostDesktop::reap_stale()?;
        assert!(session.exists());
        unchanged()?;
        for (name, kind) in
            [("modified", Modified), ("tree/nested/old", Deleted), ("deleted", Deleted), ("tree/new", Added)]
        {
            assert!(
                review.changes().iter().any(|c| c.path == Path::new(name) && c.kind == kind),
                "{:?}",
                review.changes()
            );
        }
        if case == "keep" {
            review.keep()?;
        } else {
            review.discard()?;
        }
    }
    assert!(!session.exists());
    if case == "keep" {
        assert_eq!(fs::read_to_string(home.join("modified"))?, "after");
        assert_eq!(fs::read_to_string(home.join("tree/new"))?, "new");
        assert!(!home.join("tree/nested").exists() && !home.join("deleted").exists());
    } else {
        unchanged()?;
    }
    Ok(())
}

fn child(base: &Path, case: &str) -> Result<Command> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(["--exact", CHILD, "--nocapture"])
        .env(CASE, case)
        .env("HOME", base.join("home"))
        .env("XDG_RUNTIME_DIR", base);
    Ok(cmd)
}

#[test]
fn unavailable_overlay_leaves_base_ghost_ready() -> Result<()> {
    let root = tempfile::tempdir()?;
    for name in ["sway", "dbus-daemon"] {
        symlink("/bin/true", root.path().join(name))?;
    }
    assert!(child(root.path(), "missing")?.env("PATH", root.path()).status()?.success());
    Ok(())
}

#[test]
fn on_disk_overlay_keep_discard_stop_and_sigkill_recovery() -> Result<()> {
    lifecycle(false)
}

#[test]
#[ignore = "requires Sway, dbus-daemon and bwrap with user namespaces and OverlayFS"]
fn live_ghost_shares_an_overlay_until_review_and_recovers_after_sigkill() -> Result<()> {
    lifecycle(true)
}

fn lifecycle(live: bool) -> Result<()> {
    for case in ["keep", "discard", "stop", "crash"] {
        let root = tempfile::tempdir_in("/tmp")?;
        let dir = root.path();
        let home = seed_home(dir)?;
        let mut command = child(dir, case)?;
        if live {
            command.env(CASE, format!("live-{case}"));
            let app = dir.join("opendyv-lab");
            fs::write(
                &app,
                r#"#!/bin/sh
set -eu
cd "$HOME"
if [ "$1" = edit ]; then
    printf after > modified
    rm deleted
    rm -r tree
    mkdir tree
    printf new > tree/new
else
    test "$(cat modified)" = after
    test ! -e deleted
    test ! -e tree/nested/old
    test -f tree/new
fi
"#,
            )?;
            fs::set_permissions(&app, Permissions::from_mode(0o700))?;
        }
        let mut process = command.spawn()?;
        if case == "crash" {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                if let Ok(path) = fs::read_to_string(dir.join("session"))
                    && !path.is_empty()
                {
                    process.kill()?;
                    process.wait()?;
                    assert!(Path::new(&path).exists());
                    assert!(child(dir, "reap")?.status()?.success());
                    assert!(!Path::new(&path).exists());
                    assert_eq!(fs::read_to_string(home.join("modified"))?, "before");
                    break;
                }
                ensure!(process.try_wait()?.is_none(), "owner exited before SIGKILL");
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
        } else {
            assert!(process.wait()?.success(), "{case}");
        }
    }
    Ok(())
}
