# 0004. Confine fork branch ghosts with Landlock

Date: 2026-12-16

Status: Accepted

## Context

A fork branch runs its applications in a ghost desktop (ADR-0003) and
edits a private copy of one checkpoint. The user compares the branches
and exports one. ADR-0003 leaves the user's home directory writable, so
an edit could land outside the copy and survive a discarded branch. The
confinement has to work in unprivileged containers and without new
dependencies or helper binaries.

## Decision

Start each branch ghost under one Landlock domain, applied between fork
and exec of its supervisor and inherited by sway, the private bus and
every application. The domain allows writes only below the branch
workspace and the ghost's private runtime directory, plus regular files
in `/dev/shm`, which wlroots needs for its buffers, and `/dev/null`.
`HOME` and `TMPDIR` point into the runtime directory and applications
start in the workspace.

Require Landlock ABI 9. Earlier ABIs cannot stop a branch process from
connecting to a pathname socket outside the ghost, such as the user's
session bus, and asking a service there to write on its behalf. The
domain also scopes abstract sockets and signals to the ghost. When the
kernel lacks Landlock or reports an older ABI, starting a branch fails
with an error that names the missing ABI. Nothing falls back to an
unconfined ghost. A confined ghost skips the systemd scope, because
systemd-run cannot reach the user manager from inside the domain. The
supervisor remains a child subreaper for cleanup.

Pause a branch's writers by stopping every descendant of the supervisor
with SIGSTOP until a full pass finds them all stopped, then resume them
with SIGCONT. Each process is held by a pidfd so a reused PID never
receives a signal. A completed branch stays paused until it continues,
so its review and export see the bytes the user approved.

## Consequences

Fork comparisons need a kernel with Landlock ABI 9 or newer. Hosts and
CI runners on older kernels refuse to start branches.

Applications cannot write to `/tmp`, `/dev/shm` directories or devices
other than `/dev/null`. Programs that need GPU device nodes, a system
bus or the user's audio server lose those features inside a branch.
Network access is unchanged, so a branch can still reach local TCP
services.

Files written to `/dev/shm` outside the branch are volatile but shared
with the user's other processes.
