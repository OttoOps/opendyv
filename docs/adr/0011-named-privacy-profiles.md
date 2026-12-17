# 0011. Let users name privacy profiles

Date: 2026-12-17

Status: Proposed

Supersedes only the fixed set of profiles in
[ADR-0005, Preferences, profiles and precedence](0005-privacy-firewall.md#preferences-profiles-and-precedence).

## Context

A user who shares the same editor with two teams can need different rules
for each session. With four fixed names, saving a second set of rules means
changing another built-in profile. A typo in a profile name must stop the
session because the default policy can share the whole display.

## Decision

Keep the profile name as the key in `preferences.json`. Schema 2 lets
users add keys to `profiles`. Each key holds a complete policy. The four
built-ins keep their names and supply their original templates when the
file has no entry for them. Only a built-in can omit its entry.

Use 1 to 64 ASCII letters, digits, spaces, hyphens or underscores. Start
with a letter or digit and reject trailing spaces. This keeps control
characters out of the local session log and gives the CLI and the file
one case comparison. Reject duplicate keys even when only the case
differs. Keep the spelling of each saved key for display.

Creating a profile copies a built-in template. Duplicating one copies
its saved policy, including edits. Neither operation changes the active
profile. Renaming the active profile updates `active_profile` in the same
atomic write. Deleting it selects `Default`, including any saved edits to
`Default`. The store refuses to rename or delete a built-in or the profile
that `--privacy-profile` locks for the session.

## Consequences

Read schema 1 with its original names and migrate in memory. The next save
writes schema 2, so running `opendyv doctor` or starting a session leaves
the file contents alone. An older build refuses schema 2. Keep a copy of
the schema 1 file if you need to run that build again.

An unknown selection, an unknown field or a newer schema still stops the
session. The precedence and file protections in ADR-0005 still apply.
