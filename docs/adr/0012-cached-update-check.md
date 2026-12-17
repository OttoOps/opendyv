# 0012. Check for updates from a saved answer

Date: 2026-12-17

Status: Proposed

## Context

Issue #292 asks opendyv to tell users when a newer release is out, in the
CLI first and later in the overlay, the MCP tools and the GUI. Most
commands are short, such as `opendyv --version`, and many run offline or
inside scripts and agents. A command that looked up the release itself
would be slower on every run and would fail without a network. Text added
to stdout would break callers that read `--version`, `--json` output or
MCP stdio.

## Decision

Show the notice from a saved answer, and refresh that answer in a
background process.

- Save the latest stable release in `update-check.json` in the opendyv
  config directory, next to `preferences.json`, with the releases URL it
  came from and when opendyv last checked and tried. An answer from a
  different `OPENDYV_RELEASES_URL` counts as missing.
- When the answer is more than a day old and no check started in the last
  hour, start `opendyv update --refresh-cache` as a detached process with
  no standard streams. The command only reads the saved files and starts
  the process. The process keeps running after the command exits, so a
  short command can refresh the answer too. The command never writes,
  waits or queries a package manager.
- The background process takes `update-check.lock` without waiting and
  exits when another check holds it. Under the lock it reads the answer
  again, records the try and looks up the release. It also saves the path
  and installation type of its own binary. The lookup and the installation
  check share one 10-second limit. The notice names a package manager only
  when the saved path is the running binary.
- Save a dismissed release in `update-dismissed.json`, apart from the
  answer, so a refresh and a dismissal never overwrite each other. A
  dismissal hides that release and older ones.
- Print the notice on stderr, and only when stderr is a terminal. Skip it
  for `opendyv mcp`, `opendyv doctor --json`, `opendyv update` and the
  help of a subcommand.
- Turn the check and the notice off with `OPENDYV_NO_UPDATE_CHECK`, when
  `CI` is set, and in Microsoft Store packages.
- Expose the status, with the installed and latest versions, the
  installation kind and the dismissal, and a dismiss action from
  `update::check` for the overlay, MCP tools and GUI.

## Consequences

A user can see the notice a day or more after the release, because a
command starts a check only when the saved answer is more than a day old,
and only a later command prints the new answer. When the machine is
offline, the background process exits without a message and the next try
waits an hour.

The check creates the config directory the way the privacy preferences
do, readable only by its owner, so it never leaves a directory that
`preferences.json` would refuse. Where group or others can write to the
directory, the check and `--dismiss` save nothing.

Runs without a terminal, such as tests, scripts and agents, never start a
check through the CLI notice. A user who never opens a terminal gets no
checks until the overlay and the GUI start their own.
