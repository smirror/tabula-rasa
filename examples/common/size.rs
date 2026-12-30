use std::{fs, io, path::Path};

/// Sum logical file lengths, including RocksDB logs and metadata. Background
/// compaction may retire a file between listing and inspecting it.
pub fn size(path: &Path) -> io::Result<u64> {
    let mut bytes = 0;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        match entry.metadata() {
            Ok(m) if m.is_dir() => bytes += size(&entry.path())?,
            Ok(m) if m.is_file() => bytes += m.len(),
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    Ok(bytes)
}
