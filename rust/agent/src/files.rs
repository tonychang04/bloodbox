//! Reads, writes and lists files.

use std::io;
use std::path::Path;

use tokio::fs;
use tokio::io::AsyncReadExt;

use crate::protocol::{FileEntry, MAX_FILE_BYTES, Reply, Response};

const MAX_ENTRIES: usize = 1000;

pub async fn read(path: &str) -> io::Result<Reply> {
    let file = fs::File::open(path).await?;
    // Reading a pipe or a device could block forever.
    if !file.metadata().await?.is_file() {
        return Err(invalid("not a regular file"));
    }
    let mut body = Vec::new();
    file.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut body)
        .await?;
    if body.len() > MAX_FILE_BYTES {
        return Err(invalid("the file is larger than 5 MB"));
    }
    Ok(Reply {
        response: Response::File,
        body,
    })
}

/// Creates missing folders and replaces an existing file.
pub async fn write(path: &str, body: &[u8]) -> io::Result<Reply> {
    if let Ok(found) = fs::metadata(path).await
        && !found.is_file()
    {
        return Err(invalid("not a regular file"));
    }
    if let Some(folder) = Path::new(path).parent() {
        fs::create_dir_all(folder).await?;
    }
    fs::write(path, body).await?;
    Ok(Reply {
        response: Response::Written,
        body: Vec::new(),
    })
}

pub async fn list(path: &str) -> io::Result<Reply> {
    let mut folder = fs::read_dir(path).await?;
    let mut entries = Vec::new();
    while let Some(entry) = folder.next_entry().await? {
        if entries.len() == MAX_ENTRIES {
            return Err(invalid("the folder has more than 1000 entries"));
        }
        // It may have been deleted since it was listed.
        let Ok(found) = entry.metadata().await else {
            continue;
        };
        entries.push(FileEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            is_dir: found.is_dir(),
            bytes: if found.is_file() { found.len() } else { 0 },
        });
    }
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
    Ok(Reply {
        response: Response::Files { entries },
        body: Vec::new(),
    })
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
