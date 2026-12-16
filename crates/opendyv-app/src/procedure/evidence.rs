use same_file::Handle;
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Read;
use std::path::Path;

use super::{Bindings, Check, Outcome};

const MAX_FILE: u64 = 16 * 1024 * 1024;
const MAX_CELLS: usize = 1_000_000;

pub(super) struct Finding(pub Outcome, pub &'static str);

impl std::fmt::Display for Finding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let status = match self.0 {
            Outcome::Passed => "passed",
            Outcome::Failed => "failed",
            Outcome::Unverifiable => "unverifiable",
        };
        write!(f, "{status} - {}", self.1)
    }
}

fn open(path: &str) -> Option<Handle> {
    if !Path::new(path).is_file() {
        return None;
    }
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.read(true).open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_FILE {
        return None;
    }
    Handle::from_file(file).ok()
}

fn read_file(handle: Handle) -> Option<String> {
    let file = handle.as_file();
    let mut text = String::new();
    file.take(MAX_FILE + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= MAX_FILE).then_some(text)
}

type Row = Vec<String>;

fn table(text: &str) -> Option<Vec<Row>> {
    let mut chars = text.strip_prefix('\u{feff}').unwrap_or(text).chars().peekable();
    let mut rows = Vec::<Row>::new();
    let mut cells = 0;
    while chars.peek().is_some() {
        let mut row = Row::new();
        loop {
            cells += 1;
            if cells > MAX_CELLS {
                return None;
            }
            let mut cell = String::new();
            if chars.next_if_eq(&'"').is_some() {
                loop {
                    match chars.next()? {
                        '"' if chars.next_if_eq(&'"').is_none() => break,
                        c => cell.push(c),
                    }
                }
            } else {
                while let Some(c) = chars.next_if(|c| !matches!(c, ',' | '\r' | '\n' | '"')) {
                    cell.push(c);
                }
            }
            row.push(cell);
            match chars.next() {
                Some(',') => continue,
                Some('\r') => {
                    chars.next_if_eq(&'\n');
                }
                Some('\n') | None => {}
                _ => return None,
            }
            break;
        }
        if let Some(header) = rows.first() {
            if row.len() != header.len() {
                return None;
            }
        } else {
            let mut seen = HashSet::new();
            if row.iter().any(|name| name.is_empty() || !seen.insert(name)) {
                return None;
            }
        }
        rows.push(row);
    }
    (!rows.is_empty()).then_some(rows)
}

pub(super) fn inspect(check: &Check, values: &Bindings) -> Finding {
    use Outcome::*;
    let path = |key: &String| values.get(key).filter(|v| !v.trim().is_empty());
    let (source, output, filter, value, columns) = match check {
        Check::FileExists { input } => {
            return if path(input).is_some_and(|p| Path::new(p).is_file()) {
                Finding(Passed, "file exists")
            } else {
                Finding(Unverifiable, "file unavailable")
            };
        }
        Check::UiVisible { .. } => return Finding(Unverifiable, "UI evidence unavailable"),
        Check::CsvProjection { source, output, filter_column, equals_input, columns } => {
            (path(source), path(output), filter_column, path(equals_input), columns)
        }
    };
    let Some(source) = source else { return Finding(Unverifiable, "missing source binding") };
    let Some(output) = output else { return Finding(Unverifiable, "missing output binding") };
    let Some(value) = value else { return Finding(Unverifiable, "missing filter binding") };
    let Some(source) = open(source) else { return Finding(Unverifiable, "source CSV unavailable") };
    let Some(output) = open(output) else { return Finding(Unverifiable, "output CSV unavailable") };
    if source == output {
        return Finding(Unverifiable, "source and output must be independent files");
    }
    let Some(source) = read_file(source).and_then(|s| table(&s)) else {
        return Finding(Unverifiable, "source CSV unavailable or invalid");
    };
    let Some(output) = read_file(output) else { return Finding(Unverifiable, "output CSV unavailable") };
    let header: HashMap<_, _> = source[0].iter().enumerate().map(|(i, name)| (name, i)).collect();
    let index = |name: &String| header.get(name).copied();
    let (Some(filter), Some(indices)) = (index(filter), columns.iter().map(index).collect::<Option<Vec<_>>>()) else {
        return Finding(Unverifiable, "source lacks required columns");
    };
    let Some(mut actual) = table(&output) else { return Finding(Failed, "invalid output CSV") };
    if actual[0] != *columns {
        return Finding(Failed, "output columns differ from the allowed columns");
    }
    let mut expected: Vec<Vec<&String>> = source[1..]
        .iter()
        .filter(|row| row[filter] == *value)
        .map(|row| indices.iter().map(|&i| &row[i]).collect())
        .collect();
    expected.sort_unstable();
    actual[1..].sort_unstable();
    if expected.len() != actual.len() - 1 {
        Finding(Failed, "missing or extra output rows")
    } else if expected.iter().zip(&actual[1..]).any(|(a, b)| !a.iter().copied().eq(b)) {
        Finding(Failed, "output values or row multiplicities differ")
    } else {
        Finding(Passed, "columns and all filtered rows match")
    }
}
