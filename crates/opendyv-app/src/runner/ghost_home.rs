use std::io::{self, IsTerminal, Write};

use anyhow::{Context, Result};
use opendyv_auth::Credentials;
use opendyv_platform::{GhostHomeChange, GhostHomeChangeKind};

use super::{SessionGhost, new_confirm_challenge, parse_confirm_answer, read_reply};

pub(super) async fn review(
    desktop: SessionGhost,
    creds: &Credentials,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let review = desktop.review_home().await?;
    let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
    let changes = review.changes();
    let summary = write_summary(io::stdout().lock(), changes, creds, interactive);
    let keep = if interactive && !changes.is_empty() && summary.is_ok() {
        let code = new_confirm_challenge();
        let prompt = format!("Apply all changes to your real home? Enter y {code} to keep or press Enter to discard: ");
        tokio::select! {
            biased;
            _ = shutdown => false,
            reply = read_reply(&prompt) => reply.is_ok_and(|line| parse_confirm_answer(&line, &code) == Some(true)),
        }
    } else {
        false
    };
    if keep {
        SessionGhost::run_if_active(move || review.keep()).await?.context("Failed to keep ghost home changes")?;
        writeln!(io::stdout(), "Kept ghost home changes.")?;
    } else {
        SessionGhost::run_if_active(move || review.discard()).await?.context("Failed to discard ghost home changes")?;
        summary.context("Failed to display ghost home changes")?;
        writeln!(io::stdout(), "Discarded ghost home changes.")?;
    }
    Ok(())
}

fn write_summary(
    mut out: impl Write,
    changes: &[GhostHomeChange],
    creds: &Credentials,
    show_paths: bool,
) -> io::Result<()> {
    let (mut added, mut modified, mut deleted) = (0, 0, 0);
    for change in changes {
        match change.kind {
            GhostHomeChangeKind::Added => added += 1,
            GhostHomeChangeKind::Modified => modified += 1,
            GhostHomeChangeKind::Deleted => deleted += 1,
        }
    }
    writeln!(out, "Ghost home changes relative to $HOME: {added} added, {modified} modified, {deleted} deleted")?;
    if show_paths {
        for change in changes {
            let raw = change.path.to_string_lossy();
            if [creds.access_token.as_str(), creds.account_id.as_deref().unwrap_or_default()]
                .iter()
                .any(|secret| !secret.is_empty() && raw.contains(secret))
            {
                return Err(io::Error::other("Discarded changes because a path contains session credentials"));
            }
            let suffix = if change.directory { " (directory)" } else { "" };
            writeln!(out, "  {:?} {:?}{suffix}", change.kind, change.path)?;
        }
    }
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use opendyv_auth::AuthSource;

    #[test]
    fn summary_only_shows_escaped_relative_paths_at_the_terminal() {
        let creds =
            Credentials { access_token: "synthetic-token".into(), account_id: None, source: AuthSource::EnvVar };
        let changes = [
            GhostHomeChange { path: "notes".into(), kind: GhostHomeChangeKind::Added, directory: true },
            GhostHomeChange { path: "notes/new\n\x1b[2J".into(), kind: GhostHomeChangeKind::Added, directory: false },
            GhostHomeChange { path: "file".into(), kind: GhostHomeChangeKind::Modified, directory: false },
            GhostHomeChange { path: "obsolete".into(), kind: GhostHomeChangeKind::Deleted, directory: false },
        ];
        let mut output = Vec::new();
        write_summary(&mut output, &changes, &creds, false).unwrap();
        let counts = "Ghost home changes relative to $HOME: 2 added, 1 modified, 1 deleted\n";
        assert_eq!(output, counts.as_bytes());
        output.clear();
        write_summary(&mut output, &changes, &creds, true).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert_eq!(
            text,
            format!(
                r#"{counts}  Added "notes" (directory)
  Added "notes/new\n\u{{1b}}[2J"
  Modified "file"
  Deleted "obsolete"
"#
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_credential_in_a_path_stops_review_before_terminal_escaping() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let creds = Credentials {
            access_token: r"synthetic\value".into(),
            account_id: Some("synthetic-account".into()),
            source: AuthSource::EnvVar,
        };
        for path in [OsString::from(r"notes/synthetic\value"), OsString::from_vec(b"\xffsynthetic-account".to_vec())] {
            let change = GhostHomeChange { path: path.into(), kind: GhostHomeChangeKind::Added, directory: false };
            let mut output = Vec::new();
            assert!(write_summary(&mut output, &[change], &creds, true).is_err());
            assert!(!String::from_utf8(output).unwrap().contains("synthetic"));
        }
    }
}
