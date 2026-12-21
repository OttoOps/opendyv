use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};

use crate::supervisor::{Supervisor, pause};

const INTERVAL: Duration = Duration::from_millis(100);
const INTERVALS: u32 = 20;

pub(super) fn process_tree(root: i32) -> Result<BTreeSet<i32>> {
    let mut pids = BTreeSet::new();
    let mut pending = vec![root];
    while let Some(pid) = pending.pop() {
        if !pids.insert(pid) {
            continue;
        }
        for task in fs::read_dir(format!("/proc/{pid}/task"))? {
            let path = task?.path().join("children");
            match fs::read_to_string(&path) {
                Ok(children) => {
                    for child in children.split_whitespace() {
                        pending.push(child.parse()?);
                    }
                }
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
            }
        }
    }
    Ok(pids)
}

#[derive(Default, Debug, PartialEq)]
struct Sample {
    ticks: u64,
    pages: u64,
}

fn parse_stat(stat: &str) -> Result<Sample> {
    let (_, tail) = stat.rsplit_once(')').context("missing process name")?;
    let fields: Vec<_> = tail.split_ascii_whitespace().collect();
    let field = |number: usize| -> Result<u64> { Ok(fields.get(number - 3).context("short /proc stat")?.parse()?) };
    Ok(Sample { ticks: field(14)? + field(15)?, pages: field(24)? })
}

fn sample(pids: &BTreeSet<i32>) -> Result<Sample> {
    let mut total = Sample::default();
    for pid in pids {
        let path = format!("/proc/{pid}/stat");
        let stat = fs::read_to_string(&path).with_context(|| format!("reading {path}"))?;
        let sample = parse_stat(&stat)?;
        total.ticks += sample.ticks;
        total.pages += sample.pages;
    }
    Ok(total)
}

pub(super) fn measure(supervisor: &mut Supervisor, ghosts: &[super::Ghost], say: &dyn Fn(&str)) -> Result<()> {
    let ticks_per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let page_bytes = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    ensure!(ticks_per_second > 0 && page_bytes > 0, "missing kernel tick rate or page size");
    let start = Instant::now();
    let mut samples = Vec::new();
    for i in 0..=INTERVALS {
        pause((start + INTERVAL * i).saturating_duration_since(Instant::now()))?;
        supervisor.check_daemons()?;
        samples.push(ghosts.iter().map(|g| sample(&g.pids)).collect::<Result<Vec<_>>>()?);
    }
    say(&format!(
        "{} concurrent ghosts, {:.3} s streaming, {} samples at {INTERVAL:?}: user + system CPU time and peak summed RSS per CLI and descendants (excludes mock peers and outer desktop)",
        ghosts.len(),
        start.elapsed().as_secs_f64(),
        samples.len()
    ));
    for (index, ghost) in ghosts.iter().enumerate() {
        ensure!(process_tree(ghost.pid)? == ghost.pids, "{} process set changed during sampling", ghost.name);
        let seen = ghost.session.peer.observation();
        ensure!(
            seen.video[0].latest_frame_first_rtp_at.is_some_and(|t| t > start),
            "{} did not stream during sampling",
            ghost.name
        );
        let ticks = samples[INTERVALS as usize][index].ticks - samples[0][index].ticks;
        let peak = samples.iter().map(|row| row[index].pages).max().unwrap();
        let mut names = Vec::new();
        for pid in &ghost.pids {
            let name = fs::read_to_string(format!("/proc/{pid}/comm"))?;
            names.push(format!("{}({pid})", name.trim()));
        }
        say(&format!(
            "{}: CPU {:.3} s, peak RSS {:.2} MiB, processes {}",
            ghost.name,
            ticks as f64 / ticks_per_second as f64,
            peak as f64 * page_bytes as f64 / 1048576.0,
            names.join(", ")
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_user_and_system_ticks_once_and_read_rss_in_pages() {
        let stat = "13 (a ) process) S 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25";
        assert_eq!(parse_stat(stat).unwrap(), Sample { ticks: 29, pages: 24 });
        assert!(parse_stat("13 (short) S 1").is_err());
    }
}
