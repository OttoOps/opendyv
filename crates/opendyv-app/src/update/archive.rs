use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use anyhow::{Context, Result, ensure};

const MAX_BINARY: u64 = 512 * 1024 * 1024;

fn copy(reader: impl Read, size: u64, dest: &mut impl Write) -> Result<()> {
    ensure!((1..=MAX_BINARY).contains(&size), "invalid expanded binary size");
    ensure!(io::copy(&mut reader.take(size + 1), dest)? == size, "invalid binary length");
    Ok(())
}

#[cfg(unix)]
pub(super) fn extract(path: &Path, name: &str, dest: &mut File) -> Result<()> {
    let expected = format!("{}/opendyv", name.strip_suffix(".tar.gz").context("expected tar.gz")?);
    let gzip = flate2::read::GzDecoder::new(File::open(path)?);
    let mut archive = tar::Archive::new(gzip.take(MAX_BINARY + 64 * 1024 * 1024));
    let mut found = false;
    for entry in archive.entries()? {
        let entry = entry?;
        if entry.path_bytes().as_ref() == expected.as_bytes() {
            ensure!(!found && entry.header().entry_type().is_file(), "duplicate or non-file opendyv entry");
            let size = entry.size();
            copy(entry, size, dest)?;
            found = true;
        }
    }
    let mut gzip = archive.into_inner();
    io::copy(&mut gzip, &mut io::sink())?;
    ensure!(gzip.limit() > 0, "expanded archive too large");
    ensure!(found, "archive is missing {expected}");
    Ok(())
}

#[cfg(any(windows, test))]
fn extract_zip(reader: impl Read + io::Seek, name: &str, dest: &mut impl Write) -> Result<()> {
    let expected = format!("{}/opendyv.exe", name.strip_suffix(".zip").context("expected zip")?);
    let mut archive = zip::ZipArchive::new(reader)?;
    ensure!(!archive.has_duplicate_names(), "duplicate zip entries");
    let entry = archive.by_name(&expected).context("missing opendyv.exe")?;
    ensure!(entry.name_raw() == expected.as_bytes() && entry.is_file(), "invalid opendyv.exe entry");
    let size = entry.size();
    copy(entry, size, dest)
}

#[cfg(windows)]
pub(super) fn extract(path: &Path, name: &str, dest: &mut File) -> Result<()> {
    extract_zip(File::open(path)?, name, dest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use zip::write::SimpleFileOptions;

    #[test]
    fn zip_only_reads_the_exact_regular_member() {
        for name in ["release/opendyv.exe", "../opendyv.exe", "release/sub/opendyv.exe", "link"] {
            let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
            let options = SimpleFileOptions::default();
            if name == "link" {
                writer.add_symlink("release/opendyv.exe", "../other", options).unwrap();
            } else {
                writer.start_file(name, options).unwrap();
                writer.write_all(b"expected").unwrap();
            }
            let mut out = Vec::new();
            let result = extract_zip(writer.finish().unwrap(), "release.zip", &mut out);
            if name == "release/opendyv.exe" {
                result.unwrap();
                assert_eq!(out, b"expected");
            } else {
                assert!(result.is_err() && out.is_empty());
            }
        }
    }
}
