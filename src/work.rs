//! Cooperative single-writer, local Unix directories. Never replace an existing entry.
use crate::{check_path, store::MAX_BYTES, File};
use anyhow::{ensure, Result};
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
    if file.executable {
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    tmp.persist_noclobber(path)?;
    Ok(())
}
