# 0018. Mount one copy-on-write home per ghost

Date: 2026-12-20

Status: Accepted

## Context

An editor on the private desktop in [ADR-0003](0003-ghost-desktop.md)
can overwrite a file in the user's home as soon as it saves. For a user
who wants to review those edits first, the next application in the ghost
needs to see the saved file while the launcher still sees the original.

## Decision

Run the supervisor, private bus, Sway and applications together under
Bubblewrap when the caller requests a copy-on-write home on Linux.
Mount OverlayFS at the canonical home path inside the namespace and
give the ghost a writable runtime directory. Mount the rest of the host
filesystem read-only. Keep the upper and work directories beside the
runtime directory under the same lock and hide them inside the namespace.

Stop the process tree before reading the upper layer so the applications
cannot change the files during review. Expand whiteouts and opaque
directories into individual path changes. Hold the lock through review
so another ghost can reap abandoned sessions without deleting this one.
Stopping the desktop or dropping the review discards the edits.

On keep, stage the files in the host home and check the reviewed paths
again. Use directory descriptors to prevent following symlinks and
reversible renames so a failed install can restore earlier files.

## Consequences

The readiness check tests a temporary mount. If the actual runtime
filesystem cannot hold the upper and work directories, startup fails.
Shared-home ghosts and [confined fork branches](0004-confine-fork-ghosts.md)
keep their existing prerequisites.

Applications can still read the live home and contact services, so use
trusted applications. Review supports regular files and directories and
refuses links, special files and mount crossings. Keep copies contents
and ordinary mode bits for installed entries. It leaves existing directory
metadata alone and does not copy ACLs or extended attributes.

A crash during keep can leave some changes applied and a private backup
directory in the home. If keep needs to recover automatically across a
crash, it will need a durable record of each rename.
