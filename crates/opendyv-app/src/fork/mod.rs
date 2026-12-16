#![cfg_attr(not(test), allow(dead_code, reason = "the ghost runner and UI land separately"))]

pub(crate) mod checkpoint;
pub(crate) mod diff;
pub(crate) mod export;
pub(crate) mod ghost;
pub(crate) mod manager;
mod recovery;
pub(crate) mod state;
pub(crate) mod workspace;

use std::ffi::CString;
use std::fs::{self, File, Permissions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use tempfile::TempDir;

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn pin(parent: Option<&File>, path: &Path) -> Result<File> {
    ensure!(!path.components().any(|part| part == Component::ParentDir), "parent traversal in workspace path");
    let name = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: open_how is an integer-only ABI struct. Zero reserved fields for openat2.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_PATH | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_NO_SYMLINKS;
    if parent.is_some() {
        how.resolve |= libc::RESOLVE_BENEATH | libc::RESOLVE_NO_XDEV;
    } else {
        how.flags |= libc::O_DIRECTORY as u64;
    }
    let dir = parent.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd);
    // SAFETY: both pointers remain live through the syscall, which returns a new owned fd on success.
    let fd = unsafe { libc::syscall(libc::SYS_openat2, dir, name.as_ptr(), &how, size_of_val(&how)) };
    if fd < 0 {
        return Err(io::Error::last_os_error()).context("cannot safely open workspace path");
    }
    Ok(unsafe { File::from_raw_fd(fd as _) })
}

struct Root {
    lease: Option<recovery::Lease>,
    handle: File,
    path: PathBuf,
}

impl Root {
    fn open(path: &Path) -> Result<Self> {
        let handle = pin(None, path)?;
        let path = fs::read_link(fd_path(&handle))?;
        Ok(Self { handle, path, lease: None })
    }

    fn check_path(&self) -> Result<()> {
        ensure!(fs::read_link(fd_path(&self.handle))? == self.path, "workspace root moved");
        Ok(())
    }

    fn check_mount(&self, other: &Self) -> Result<()> {
        fn mount_id(file: &File) -> Result<String> {
            let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
            info.lines().find_map(|line| line.strip_prefix("mnt_id:")).map(str::to_owned).context("missing mount id")
        }

        if self.handle.metadata()?.dev() == other.handle.metadata()?.dev() {
            ensure!(mount_id(&self.handle)? == mount_id(&other.handle)?, "cannot exclude a bind mount alias");
        }
        Ok(())
    }

    fn private_dir(&self) -> Result<TempDir> {
        self.check_path()?;
        if let Some(lease) = &self.lease {
            return lease.workspace();
        }
        Ok(tempfile::Builder::new()
            .prefix(".opendyv-fork-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(fd_path(&self.handle))?)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};

    use sha2::{Digest, Sha256};

    use super::checkpoint::{Checkpoint, Manifest};
    use super::diff::{Entry, Kind};
    use super::workspace::{IsolationProvider, WriteIsolation};
    use super::*;

    #[derive(Default)]
    struct TestProvider {
        unavailable: bool,
    }

    impl IsolationProvider for TestProvider {
        type Guard = Mutex<()>;

        fn restrict_writes_to(&self, workspace: &Path) -> Result<Self::Guard> {
            ensure!(!self.unavailable && workspace.is_dir(), "no isolation");
            Ok(Mutex::new(()))
        }
    }

    impl WriteIsolation for Mutex<()> {
        fn pause_writers(&self) -> Result<impl Drop + '_> {
            self.try_lock().map_err(|_| anyhow::anyhow!("busy"))
        }
    }

    struct Fixture {
        base: TempDir,
        source: PathBuf,
        storage: PathBuf,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let base = tempfile::tempdir()?;
            let source = base.path().join("source");
            let storage = base.path().join("storage");
            fs::create_dir_all(source.join("docs/empty"))?;
            fs::create_dir(&storage)?;
            fs::write(source.join("docs/draft"), "title\nold\nend\n")?;
            fs::write(source.join("data"), [0, 255, 1])?;
            Ok(Self { base, source, storage })
        }

        fn capture(&self) -> Result<Arc<Checkpoint>> {
            Ok(Arc::new(Checkpoint::capture(&self.source, &self.storage)?))
        }

        fn assert_unchanged(&self, checkpoint: &Checkpoint) -> Result<()> {
            assert_eq!(&Manifest::read(&File::open(&self.source)?)?, checkpoint.manifest());
            Ok(())
        }
    }

    #[test]
    fn independent_writable_branches_start_at_one_read_only_checkpoint_and_discard_cleanly() -> Result<()> {
        let fixture = Fixture::new()?;
        fs::set_permissions(fixture.source.join("data"), Permissions::from_mode(0o500))?;
        let checkpoint = fixture.capture()?;
        let manifest = checkpoint.manifest();
        assert_eq!(manifest.files.len(), 2);
        assert_eq!(manifest.directories.len(), 2);
        assert_eq!(manifest.bytes, 17);
        assert_eq!(manifest.files[Path::new("data")].mode, 0o500);
        assert_eq!(manifest, fixture.capture()?.manifest());
        let provider = TestProvider::default();
        let a = checkpoint.branch(&provider)?;
        let b = checkpoint.branch(&provider)?;
        assert_ne!(a.path(), b.path());
        assert_eq!(a.preview()?.digest(), b.preview()?.digest());
        for branch in [&a, &b] {
            assert!(branch.preview()?.changes().is_empty());
            let tree = Manifest::read(&File::open(branch.path())?)?;
            for (path, entry) in &manifest.files {
                assert_eq!(tree.files[path].sha256, entry.sha256);
                assert_eq!(tree.files[path].mode, entry.mode | 0o600);
            }
        }
        fs::write(a.path().join("data"), "different")?;
        assert_eq!(fs::read(b.path().join("data"))?, [0, 255, 1]);
        assert_eq!(a.preview()?.changes()[0].text, None);
        drop((a, b));
        assert_eq!(fs::read_dir(&fixture.storage)?.count(), 0);
        fixture.assert_unchanged(&checkpoint)
    }

    #[test]
    fn refuses_unsafe_roots_links_special_files_and_open_documents() -> Result<()> {
        let fixture = Fixture::new()?;
        let capture = |root: &Path| Checkpoint::capture(root, &fixture.storage);
        assert!(capture(&fixture.source.join("absent")).is_err());
        assert!(capture(&fixture.source.join("data")).is_err());
        assert!(Checkpoint::capture(&fixture.source, &fixture.source.join("docs")).is_err());
        let alias = fixture.base.path().join("alias");
        symlink(&fixture.source, &alias)?;
        assert!(capture(&alias).is_err());
        let path = fixture.source.join("docs/unsafe");
        symlink(&fixture.storage, &path)?;
        assert!(fixture.capture().is_err());
        fs::remove_file(&path)?;
        fs::hard_link(fixture.source.join("data"), &path)?;
        assert!(fixture.capture().is_err());
        fs::remove_file(&path)?;
        let socket = UnixListener::bind(&path)?;
        assert!(fixture.capture().is_err());
        drop(socket);
        fs::remove_file(&path)?;
        let fifo = CString::new(path.as_os_str().as_bytes())?;
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(fixture.capture().is_err());
        fs::remove_file(&path)?;
        for name in [".~lock.draft#", "~$draft", ".draft.swp", ".#draft", "draft.lock"] {
            let lock = fixture.source.join("docs").join(name);
            fs::write(&lock, "")?;
            let error = fixture.capture().err().context("accepted a lock")?;
            assert!(error.to_string().contains("save and close"));
            fs::remove_file(lock)?;
        }
        fixture.capture()?;
        Ok(())
    }

    #[test]
    fn unavailable_isolation_and_unsafe_branch_changes_fail_closed() -> Result<()> {
        let fixture = Fixture::new()?;
        let checkpoint = fixture.capture()?;
        assert!(checkpoint.branch(&TestProvider { unavailable: true }).is_err());
        assert_eq!(fs::read_dir(&fixture.storage)?.count(), 0);
        let branch = checkpoint.branch(&TestProvider::default())?;
        let preview = branch.preview()?;
        let writer = branch.guard.lock().unwrap();
        assert!(branch.preview().is_err());
        let export = fixture.base.path().join("export");
        assert!(branch.export(&preview, &export).is_err());
        drop(writer);
        symlink(&fixture.source, branch.path().join("link"))?;
        assert!(branch.preview().is_err());
        assert!(branch.export(&preview, &export).is_err());
        assert!(!export.exists());
        fixture.assert_unchanged(&checkpoint)
    }

    #[test]
    fn preview_reports_sorted_checkpoint_relative_changes_and_bounds_text() -> Result<()> {
        let fixture = Fixture::new()?;
        let checkpoint = fixture.capture()?;
        let branch = checkpoint.branch(&TestProvider::default())?;
        fs::remove_file(branch.path().join("data"))?;
        fs::write(branch.path().join("docs/draft"), "title\nnew\nend\n")?;
        fs::write(branch.path().join("added"), "hello 🌱")?;
        fs::write(branch.path().join("large"), vec![b'a'; 65537])?;
        fs::write(branch.path().join("raw"), [0xff])?;
        let preview = branch.preview()?;
        let changes = preview.changes();
        assert_eq!(changes.len(), 5);
        assert_eq!(changes[0].kind, Kind::Added);
        assert_eq!(changes[0].path, Path::new("added"));
        assert!(changes[0].text.as_ref().unwrap().contains("+hello 🌱"));
        assert_eq!(changes[1].kind, Kind::Deleted);
        assert_eq!(changes[1].before, checkpoint.manifest().files.get(Path::new("data")).cloned().map(Entry::File));
        assert_eq!(changes[1].after, None);
        assert_eq!(changes[2].kind, Kind::Modified);
        assert_eq!(changes[2].path, Path::new("docs/draft"));
        assert_eq!(changes[2].text.as_deref(), Some("@@ -2,1 +2,1 @@\n-old\n+new\n"));
        let Some(Entry::File(file)) = &changes[2].after else { panic!("expected a modified file") };
        assert_eq!(file.sha256, <[u8; 32]>::from(Sha256::digest(b"title\nnew\nend\n")));
        assert!(changes[3..].iter().all(|entry| entry.text.is_none()));
        assert_eq!(changes, branch.preview()?.changes());
        assert_eq!(preview.digest(), branch.preview()?.digest());
        fixture.assert_unchanged(&checkpoint)
    }

    #[test]
    fn empty_directory_changes_and_permissions_are_reviewed_and_verified() -> Result<()> {
        let fixture = Fixture::new()?;
        fs::set_permissions(fixture.source.join("docs"), Permissions::from_mode(0o750))?;
        let checkpoint = fixture.capture()?;
        let branch = checkpoint.branch(&TestProvider::default())?;
        let original = branch.preview()?;
        let docs = branch.path().join("docs");
        fs::set_permissions(docs.join("empty"), Permissions::from_mode(0o500))?;
        assert!(branch.preview().is_err());
        fs::set_permissions(docs.join("empty"), Permissions::from_mode(0o700))?;
        fs::rename(docs.join("empty"), docs.join("new"))?;
        let renamed = branch.preview()?;
        assert_ne!(renamed.digest(), original.digest());
        assert_eq!(renamed.changes().len(), 2);
        assert_eq!(renamed.changes()[0].path, Path::new("docs/empty"));
        assert_eq!(renamed.changes()[0].kind, Kind::Deleted);
        assert_eq!(renamed.changes()[1].path, Path::new("docs/new"));
        assert_eq!(renamed.changes()[1].kind, Kind::Added);
        fs::set_permissions(&docs, Permissions::from_mode(0o700))?;
        let destination = fixture.base.path().join("export");
        assert!(branch.export(&renamed, &destination).is_err());
        assert!(!destination.exists());
        let reviewed = branch.preview()?;
        assert_eq!(reviewed.changes().len(), 3);
        assert_eq!(reviewed.changes()[0].path, Path::new("docs"));
        assert_eq!(reviewed.changes()[0].kind, Kind::Modified);
        assert_eq!(reviewed.changes()[0].before, Some(Entry::Directory { mode: 0o750 }));
        assert_eq!(reviewed.changes()[0].after, Some(Entry::Directory { mode: 0o700 }));
        assert!(reviewed.changes().iter().all(|change| change.text.is_none()));
        branch.export(&reviewed, &destination)?;
        assert!(destination.join("docs/new").is_dir());
        assert!(!destination.join("docs/empty").exists());
        assert_eq!(fs::metadata(destination.join("docs"))?.mode() & 0o777, 0o700);
        assert_eq!(Manifest::read(&File::open(destination)?)?.digest(), reviewed.digest());
        fixture.assert_unchanged(&checkpoint)
    }

    #[test]
    fn branch_root_permission_drift_blocks_review_and_export() -> Result<()> {
        let fixture = Fixture::new()?;
        let checkpoint = fixture.capture()?;
        let branch = checkpoint.branch(&TestProvider::default())?;
        let reviewed = branch.preview()?;
        let destination = fixture.base.path().join("export");
        for mode in [0o500, 0o755] {
            fs::set_permissions(branch.path(), Permissions::from_mode(mode))?;
            let export = branch.export(&reviewed, &destination);
            let preview = branch.preview();
            fs::set_permissions(branch.path(), Permissions::from_mode(0o700))?;
            assert!(export.is_err());
            assert!(preview.is_err());
            assert!(!destination.exists());
            assert_eq!(fs::read_dir(fixture.base.path())?.count(), 2);
        }
        fixture.assert_unchanged(&checkpoint)
    }

    #[test]
    fn only_selected_reviewed_bytes_reach_a_new_destination() -> Result<()> {
        let fixture = Fixture::new()?;
        let checkpoint = fixture.capture()?;
        let branch = checkpoint.branch(&TestProvider::default())?;
        let sibling = checkpoint.branch(&TestProvider::default())?;
        let export = fixture.base.path().join("export");
        assert!(branch.export(&sibling.preview()?, &export).is_err());
        fs::write(branch.path().join("data"), [0, 12, 255])?;
        fs::remove_file(branch.path().join("docs/draft"))?;
        fs::write(branch.path().join("docs/new"), "selected")?;
        let preview = branch.preview()?;
        branch.export(&preview, &export)?;
        assert_eq!(Manifest::read(&File::open(&export)?)?.digest(), preview.digest());
        assert_eq!(fs::read(export.join("data"))?, [0, 12, 255]);
        assert_eq!(fs::read(export.join("docs/new"))?, b"selected");
        assert!(!export.join("docs/draft").exists());
        assert!(export.join("docs/empty").is_dir());
        fs::write(branch.path().join("data"), "later")?;
        assert!(branch.export(&branch.preview()?, &export).is_err());
        assert_eq!(fs::read(export.join("data"))?, [0, 12, 255]);
        fixture.assert_unchanged(&checkpoint)
    }

    #[test]
    fn incomplete_or_corrupt_copy_leaves_no_export_or_staging() -> Result<()> {
        let fixture = Fixture::new()?;
        let checkpoint = fixture.capture()?;
        let branch = checkpoint.branch(&TestProvider::default())?;
        let destination = fixture.base.path().join("export");
        for failure in ["incomplete snapshot", "copy verification failed"] {
            let mut preview = branch.preview()?;
            let last = preview.snapshot.manifest.files.last_entry().unwrap().into_mut();
            if failure == "incomplete snapshot" {
                last.size = u64::MAX;
            } else {
                last.sha256[0] ^= 1;
            }
            let error = branch.export(&preview, &destination).unwrap_err();
            assert_eq!(error.to_string(), failure);
            assert!(!destination.exists());
            assert_eq!(fs::read_dir(fixture.base.path())?.count(), 2);
            fixture.assert_unchanged(&checkpoint)?;
        }
        Ok(())
    }

    #[test]
    fn a_later_source_edit_does_not_change_the_checkpoint() -> Result<()> {
        let fixture = Fixture::new()?;
        let checkpoint = fixture.capture()?;
        fs::write(fixture.source.join("data"), "saved later")?;
        let branch = checkpoint.branch(&TestProvider::default())?;
        assert_eq!(fs::read(branch.path().join("data"))?, [0, 255, 1]);
        assert!(branch.preview()?.changes().is_empty());
        assert_eq!(fs::read(fixture.source.join("data"))?, b"saved later");
        Ok(())
    }

    #[test]
    fn refuses_overlaps_traversal_and_drift_without_leaving_staging() -> Result<()> {
        let fixture = Fixture::new()?;
        let checkpoint = fixture.capture()?;
        let branch = checkpoint.branch(&TestProvider::default())?;
        let sibling = checkpoint.branch(&TestProvider::default())?;
        let preview = branch.preview()?;
        let alias = fixture.base.path().join("alias");
        symlink(&fixture.source, &alias)?;
        for parent in
            [&fixture.source, &fixture.storage, branch.path(), sibling.path(), &alias, &fixture.storage.join("..")]
        {
            assert!(branch.export(&preview, &parent.join("output")).is_err());
        }
        let export = fixture.base.path().join("output");
        fs::write(branch.path().join("data"), [0, 255, 2])?;
        assert!(branch.export(&preview, &export).is_err());
        assert!(!export.exists());
        assert_eq!(fs::read_dir(fixture.base.path())?.count(), 3);
        let preview = branch.preview()?;
        fs::set_permissions(branch.path().join("data"), Permissions::from_mode(0o700))?;
        assert!(branch.export(&preview, &export).is_err());
        assert!(!export.exists());
        fixture.assert_unchanged(&checkpoint)
    }
}

#[cfg(test)]
mod session_tests {
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::sync::{mpsc, oneshot};
    use tokio::time::timeout;
    use uuid::Uuid;

    use super::checkpoint::{Checkpoint, Manifest};
    use super::manager::{BranchRunner, Manager};
    use super::state::{Branch, Completed, Status};
    use super::workspace::{IsolationProvider, Workspace};
    use super::*;

    struct Edit {
        branch: Branch,
        path: PathBuf,
        before: String,
        live: bool,
        finish: oneshot::Sender<Result<()>>,
    }

    impl Edit {
        fn finish(self) {
            self.finish.send(Ok(())).unwrap();
        }
    }

    #[derive(Default)]
    struct Inputs {
        opened: AtomicUsize,
        released: AtomicUsize,
    }

    struct Held(Arc<Inputs>);

    impl Drop for Held {
        fn drop(&mut self) {
            self.0.released.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct Runner {
        inputs: Arc<Inputs>,
        started: mpsc::UnboundedSender<Edit>,
    }

    impl IsolationProvider for Runner {
        type Guard = Mutex<()>;

        fn restrict_writes_to(&self, _: &Path) -> Result<Self::Guard> {
            Ok(Mutex::new(()))
        }
    }

    impl BranchRunner for Runner {
        type Input = Held;

        fn open_input(&self, _: &Branch, _: &Workspace<Self::Guard>) -> Result<Held> {
            self.inputs.opened.fetch_add(1, Ordering::SeqCst);
            Ok(Held(self.inputs.clone()))
        }

        async fn run(
            &self,
            branch: &Branch,
            workspace: &Workspace<Self::Guard>,
            input: Option<Held>,
        ) -> Result<Vec<u8>> {
            let path = workspace.path().to_path_buf();
            let before = fs::read_to_string(path.join("draft"))?;
            fs::write(path.join("draft"), &branch.instruction)?;
            let (finish, wait) = oneshot::channel();
            self.started.send(Edit { branch: branch.clone(), path, before, live: input.is_some(), finish }).unwrap();
            wait.await??;
            Ok(branch.name.as_bytes().to_vec())
        }
    }

    struct Fixture {
        base: TempDir,
        inputs: Arc<Inputs>,
        edits: mpsc::UnboundedReceiver<Edit>,
        runner: Runner,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let base = tempfile::tempdir()?;
            fs::create_dir(base.path().join("source"))?;
            fs::write(base.path().join("source/draft"), "original")?;
            let storage = base.path().join("storage");
            fs::create_dir(&storage)?;
            fs::set_permissions(storage, Permissions::from_mode(0o700))?;
            let (started, edits) = mpsc::unbounded_channel();
            let inputs = Arc::new(Inputs::default());
            Ok(Self { base, inputs: inputs.clone(), edits, runner: Runner { inputs, started } })
        }

        fn storage(&self) -> PathBuf {
            self.base.path().join("storage")
        }

        fn session(&self, limit: usize, dry_run: bool) -> Result<Manager<Runner>> {
            let checkpoint = Checkpoint::capture(&self.base.path().join("source"), &self.storage())?;
            let runner = Runner { inputs: self.inputs.clone(), started: self.runner.started.clone() };
            Manager::new(checkpoint, runner, limit, dry_run)
        }

        async fn edit(&mut self) -> Edit {
            timeout(Duration::from_secs(5), self.edits.recv()).await.unwrap().unwrap()
        }

        fn clean(&self, opened: usize) -> Result<()> {
            assert_eq!(self.inputs.opened.load(Ordering::SeqCst), opened);
            assert_eq!(self.inputs.released.load(Ordering::SeqCst), opened);
            assert_eq!(fs::read_dir(self.storage())?.count(), 0);
            assert_eq!(fs::read_to_string(self.base.path().join("source/draft"))?, "original");
            Ok(())
        }
    }

    fn completed(manager: &Manager<Runner>, id: Uuid) -> &Completed<Mutex<()>> {
        let row = manager.comparison().iter().find(|row| row.branch.id == id).unwrap();
        let Status::Completed(result) = &row.status else { panic!("expected a completed branch") };
        result
    }

    async fn next(manager: &mut Manager<Runner>) -> Uuid {
        timeout(Duration::from_secs(5), manager.next()).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn reverse_completion_and_mid_edit_cancel_keep_only_the_selected_review() -> Result<()> {
        let mut fixture = Fixture::new()?;
        let mut session = fixture.session(3, false)?;
        let a = session.submit("compact".into(), "short".into())?;
        let b = session.submit("columns".into(), "two".into())?;
        let c = session.submit("large".into(), "tall".into())?;
        let mut edits = std::collections::HashMap::new();
        for _ in 0..3 {
            let edit = fixture.edit().await;
            assert_eq!(edit.before, "original");
            assert!(edit.live);
            edits.insert(edit.branch.id, edit);
        }
        edits.remove(&c).unwrap().finish();
        assert_eq!(next(&mut session).await, c);
        let winner = completed(&session, c);
        assert_eq!(winner.artifact, b"large");
        assert!(winner.preview.changes()[0].text.as_ref().unwrap().contains("+tall"));
        let digest = winner.preview.digest();
        let review = winner.review;
        session.approve(c, review)?;
        session.cancel(b)?;
        assert_eq!(next(&mut session).await, b);
        assert!(!edits[&b].path.exists());
        assert!(edits[&b].finish.is_closed());
        assert!(matches!(session.comparison()[1].status, Status::Cancelled));
        edits.remove(&a).unwrap().finish();
        assert_eq!(next(&mut session).await, a);
        assert!(session.next().await.is_none());
        let other = completed(&session, a);
        assert_eq!(other.artifact, b"compact");
        assert!(!other.approved);
        assert!(other.preview.changes()[0].text.as_ref().unwrap().contains("+short"));
        let unapproved = other.review;
        let export = fixture.base.path().join("winner");
        assert!(session.approve(a, review).is_err());
        assert!(session.keep(a, unapproved, &export).await.is_err());
        assert!(session.keep(a, review, &export).await.is_err());
        assert!(!export.exists());
        session.keep(c, review, &export).await?;
        assert_eq!(Manifest::read(&File::open(export)?)?.digest(), digest);
        fixture.clean(3)
    }

    #[tokio::test]
    async fn fifo_refills_after_failure_and_cancellation_without_starting_cancelled_queue_entries() -> Result<()> {
        let mut fixture = Fixture::new()?;
        assert!(fixture.session(0, false).is_err());
        let mut session = fixture.session(2, false)?;
        let a = session.submit("a".into(), "1".into())?;
        let b = session.submit("b".into(), "2".into())?;
        let c = session.submit("c".into(), "3".into())?;
        let d = session.submit("d".into(), "4".into())?;
        let e = session.submit("e".into(), "5".into())?;
        let first = fixture.edit().await;
        let second = fixture.edit().await;
        assert!([a, b].contains(&first.branch.id) && [a, b].contains(&second.branch.id));
        assert!(matches!(session.comparison()[2].status, Status::Queued));
        session.cancel(d)?;
        first.finish.send(Err(anyhow::anyhow!("edit failed"))).unwrap();
        assert_eq!(next(&mut session).await, first.branch.id);
        let row = session.comparison().iter().find(|r| r.branch.id == first.branch.id).unwrap();
        assert!(matches!(&row.status, Status::Failed(error) if error.to_string() == "edit failed"));
        let third = fixture.edit().await;
        assert_eq!(third.branch.id, c);
        session.cancel(second.branch.id)?;
        assert_eq!(next(&mut session).await, second.branch.id);
        let last = fixture.edit().await;
        assert_eq!(last.branch.id, e);
        third.finish();
        last.finish();
        while session.next().await.is_some() {}
        assert_eq!(completed(&session, c).artifact, b"c");
        assert_eq!(completed(&session, e).artifact, b"e");
        session.discard_all().await?;
        assert_eq!(fs::read_dir(fixture.base.path())?.count(), 2);
        fixture.clean(4)
    }

    #[tokio::test]
    async fn continuation_invalidates_even_an_identical_preview_and_dry_run_never_opens_input() -> Result<()> {
        let mut fixture = Fixture::new()?;
        let mut session = fixture.session(1, true)?;
        let id = session.submit("draft".into(), "same".into())?;
        let first = fixture.edit().await;
        assert!(!first.live);
        let path = first.path.clone();
        first.finish();
        assert_eq!(next(&mut session).await, id);
        let old = completed(&session, id);
        let digest = old.preview.digest();
        let review = old.review;
        session.approve(id, review)?;
        session.continue_branch(id, "same".into())?;
        assert!(session.approve(id, review).is_err());
        let second = fixture.edit().await;
        assert_eq!(second.path, path);
        assert_eq!(second.before, "same");
        assert!(!second.live);
        second.finish();
        assert_eq!(next(&mut session).await, id);
        let fresh = completed(&session, id);
        assert_eq!(fresh.preview.digest(), digest);
        assert!(!fresh.approved);
        let current = fresh.review;
        let destination = fixture.base.path().join("kept");
        assert!(session.approve(id, review).is_err());
        assert!(session.keep(id, current, &destination).await.is_err());
        session.approve(id, current)?;
        assert!(session.keep(id, review, &destination).await.is_err());
        fs::write(path.join("draft"), "changed")?;
        assert!(session.keep(id, current, &destination).await.is_err());
        assert!(!destination.exists());
        session.discard_all().await?;
        fixture.clean(0)
    }

    #[tokio::test]
    async fn stop_all_releases_inputs_and_drops_queued_continuations_without_launching_them() -> Result<()> {
        let mut fixture = Fixture::new()?;
        let mut session = fixture.session(1, false)?;
        let id = session.submit("first".into(), "one".into())?;
        fixture.edit().await.finish();
        assert_eq!(next(&mut session).await, id);
        session.submit("running".into(), "two".into())?;
        let running = fixture.edit().await;
        session.continue_branch(id, "again".into())?;
        session.submit("queued".into(), "three".into())?;
        assert!(matches!(session.comparison()[0].status, Status::Queued));
        session.stop_all().await?;
        assert!(running.finish.is_closed());
        assert!(session.comparison().is_empty());
        assert!(session.submit("late".into(), "later".into()).is_err());
        session.stop_all().await?;
        fixture.clean(2)
    }

    #[tokio::test]
    async fn restart_reaps_only_the_dead_sessions_workspaces() -> Result<()> {
        const CHILD: &str = "OPENDYV_TEST_FORK_CRASH";
        if let Some(path) = std::env::var_os(CHILD) {
            let base = PathBuf::from(path);
            let checkpoint = Checkpoint::capture(&base.join("source"), &base.join("storage"))?;
            let (started, mut edits) = mpsc::unbounded_channel();
            let runner = Runner { started, inputs: Arc::default() };
            let mut manager = Manager::new(checkpoint, runner, 2, true)?;
            manager.submit("first".into(), "one".into())?;
            manager.submit("second".into(), "two".into())?;
            let edit = edits.recv().await.unwrap();
            let other = edits.recv().await.unwrap();
            symlink(base.join("source"), edit.path.join("link"))?;
            fs::set_permissions(other.path, Permissions::from_mode(0o000))?;
            std::process::exit(0);
        }

        let fixture = Fixture::new()?;
        let storage = fixture.storage();
        let unrelated = storage.join(".opendyv-fork-unrelated");
        fs::create_dir(&unrelated)?;
        fs::write(unrelated.join("draft"), "unrelated")?;
        let alias = storage.join(format!(".opendyv-lease-v1-{}", Uuid::new_v4()));
        symlink(fixture.base.path().join("source/draft"), &alias)?;
        let status = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "fork::session_tests::restart_reaps_only_the_dead_sessions_workspaces"])
            .env(CHILD, fixture.base.path())
            .status()?;
        assert!(status.success());
        assert_eq!(fs::read_dir(&storage)?.count(), 5);
        let session = fixture.session(1, true)?;
        assert_eq!(fs::read_dir(&storage)?.count(), 3);
        session.discard_all().await?;
        assert_eq!(fs::read_dir(&storage)?.count(), 2);
        assert_eq!(fs::read_to_string(unrelated.join("draft"))?, "unrelated");
        assert_eq!(fs::read_to_string(alias)?, "original");
        Ok(())
    }

    #[tokio::test]
    async fn active_lease_prevents_a_second_manager_from_sweeping_running_work() -> Result<()> {
        let mut fixture = Fixture::new()?;
        let mut session = fixture.session(1, false)?;
        session.submit("active".into(), "editing".into())?;
        let edit = fixture.edit().await;
        assert!(fixture.session(1, true).is_err());
        assert_eq!(fs::read_to_string(edit.path.join("draft"))?, "editing");
        session.discard_all().await?;
        fixture.session(1, true)?.discard_all().await?;
        fixture.clean(1)
    }
}
