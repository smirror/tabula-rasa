//! Cooperative single-writer, local Unix directories. Never replace an existing entry.
use crate::{File, check_path, store::MAX_BYTES};
use anyhow::{Result, ensure};
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

fn local(root: &Path, p: &str, create: bool) -> Result<PathBuf> {
    check_path(p)?;
    ensure!(root.symlink_metadata()?.is_dir(), "invalid root");
    let mut path = root.to_owned();
    let mut parts = p.split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        if parts.peek().is_some() {
            if create && !path.try_exists()? {
                fs::create_dir(&path)?;
            }
            ensure!(
                path.symlink_metadata()?.is_dir(),
                "not a directory or symlink"
            );
        }
    }
    Ok(path)
}

pub(crate) fn check_absent(root: &Path, p: &str) -> Result<()> {
    check_path(p)?;
    ensure!(root.symlink_metadata()?.is_dir(), "invalid input root");
    let mut path = root.to_owned();
    for segment in p.split('/') {
        path.push(segment);
        match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
            Ok(m) => ensure!(m.is_dir(), "verification created or redirected {p}"),
        }
    }
    anyhow::bail!("verification created {p}")
}

pub fn read(root: &Path, p: &str) -> Result<File<Vec<u8>>> {
    let path = local(root, p, false)?;
    let m = path.symlink_metadata()?;
    ensure!(
        m.is_file() && m.len() <= MAX_BYTES as u64,
        "unsupported file"
    );
    let mut data = Vec::new();
    fs::File::open(path)?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut data)?;
    ensure!(data.len() <= MAX_BYTES, "oversize file");
    Ok(File {
        data,
        executable: m.permissions().mode() & 0o111 != 0,
    })
}

pub fn restore(root: &Path, p: &str, file: &File<Vec<u8>>) -> Result<()> {
    let path = local(root, p, true)?;
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    tmp.write_all(&file.data)?;
    let mode = if file.executable { 0o700 } else { 0o600 };
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    tmp.persist_noclobber(path)?;
    Ok(())
}
