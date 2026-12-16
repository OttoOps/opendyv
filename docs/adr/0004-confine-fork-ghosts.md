# 0004. Confine fork branch applications with Landlock, seccomp and a cgroup

Date: 2026-12-16

Status: Accepted

## Context

A fork branch runs its applications in a ghost desktop (ADR-0003) and
edits a private copy of one checkpoint. The user compares the branches
and exports one. ADR-0003 leaves the user's home directory writable, so
an edit could land outside the copy and survive a discarded branch.
Review and export also need the branch to hold still: an application
that keeps writing after the user approves a preview could change what
gets exported. The confinement has to work in unprivileged containers
and without new dependencies or helper binaries.

## Decision

Confine each application, not the whole ghost. The supervisor, sway and
the private bus run as ADR-0003 describes. opendyv starts every branch
application itself, and between fork and exec it:

1. starts a new session, so the application has no controlling
   terminal, and moves it into a cgroup that holds only that ghost's
   applications,
2. marks every inherited descriptor close-on-exec,
3. sets no-new-privileges and enters a Landlock domain, and
4. installs a seccomp filter.

The Landlock domain allows writes only below the branch workspace and
an application directory inside the ghost, which holds `HOME`, `TMPDIR`,
`XDG_RUNTIME_DIR` and the XDG data directories, plus writes to
`/dev/null`. It allows connections to only two pathname sockets: the
ghost's Wayland display and its private bus. Sway's IPC socket, the
user's session bus and every other socket stay out of reach, and so do
abstract sockets and processes outside the domain. The domain also
refuses device `ioctl` requests on every device an application opens,
so it cannot change a terminal, input device or display it can read.
Applications start in the workspace.

Landlock does not cover file metadata, so the seccomp filter refuses
the calls that change it on any file: `chmod`, `chown`, and the
timestamp and extended attribute calls. Filesystems keep adding `ioctl`
requests that change metadata through a read-only descriptor, such as
setting an fscrypt or CephFS layout policy. So the filter lets through
only the `ioctl` families that cannot reach file metadata: terminal and
`FIO*` requests, sockets, wireless, namespaces, dma-buf, sync files,
userfaultfd, seccomp notification and the generic block size query.
Every other `ioctl` reports `ENOTTY`, as if the file did not support it.

The filter also:

- refuses `io_uring`, which could reach those operations without a
  system call;
- answers `clone3` with `ENOSYS`, because `CLONE_INTO_CGROUP` could
  start a process outside the ghost's cgroup, beyond freeze and kill;
  libc then falls back to `clone`, which cannot choose a cgroup;
- answers native AIO (`io_setup`, `io_submit`) with `ENOSYS`, because a
  request submitted before a freeze could still write afterwards;
- refuses System V shared memory, message queues and semaphores, and
  POSIX message queues, which Landlock does not scope and which reach
  other processes of the same user;
- refuses `TIOCSTI` and `TIOCLINUX`, which could type commands into a
  terminal outside the ghost;
- kills the process on a system call from another architecture ABI.

The private bus of a confined ghost loads a configuration with no
service directories, so an application cannot get a service activated
outside the confinement.

Require Landlock ABI 9, x86_64 or aarch64, and a writable cgroup v2
below opendyv's own cgroup with the freezer and kill files (Linux 5.14).
Earlier Landlock ABIs cannot stop an application from connecting to a
pathname socket outside the ghost, such as the user's session bus, and
asking a service there to write on its behalf. When any requirement is
missing, starting a branch fails with an error that names it. Nothing
falls back to an unconfined application.

Pause a branch's writers by freezing its application cgroup and waiting
until the kernel reports it frozen. A frozen process cannot run, so no
signal it sent itself or arranged in advance can resume it. Sway keeps
running, so the final preview frame shows the frozen state. Launching
an application while a pause is held fails. A completed branch stays
frozen from before its final frame until it continues, so the preview,
the review and the export all see the bytes the user approved.

Stop a branch with `cgroup.kill`, which reaches every application
however it detached. The cgroup path is recorded with the ghost's owner
identity before the cgroup exists, so stale cleanup after a crash at
any point kills and removes it too.

## Consequences

Fork comparisons need Linux with Landlock ABI 9, cgroup v2 delegated to
the user, and an x86_64 or aarch64 CPU. Hosts, containers and CI
runners without them refuse to start branches. Docker containers need a
writable cgroup namespace to run the confined tests.

Applications cannot write to `/tmp`, `/dev/shm` or devices other than
`/dev/null`, and cannot connect to the user's audio server, system bus,
or other local services on pathname or abstract sockets. Programs lose
those features inside a branch. Programs that change file modes,
timestamps or extended attributes get `EPERM`, and filesystem
`ioctl` requests such as reading file flags get `ENOTTY`, also inside
the workspace. An editor that preserves a file's mode on save may report
an error. Programs that need System V or POSIX IPC lose it.

Network access is unchanged, so a branch can still reach local TCP and
UDP services, and a service listening there could write on its behalf.

Reading a file outside the workspace can still update its access time,
as any read by the user's own processes does under the mount's
`relatime` or `strictatime` option. Preventing that would need a mount
namespace with read-only, `noatime` views of everything else, and
unprivileged user namespaces are often disabled where branches must
run. Contents, modes, owners and modification times stay unchanged.
