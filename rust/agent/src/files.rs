//! Reads, writes and lists files.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::OFlags;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::protocol::{FileEntry, MAX_FILE_BYTES, Reply, Response};

const MAX_ENTRIES: usize = 1000;

/// Gives every temporary file its own name.
static COUNTER: AtomicU64 = AtomicU64::new(0);

pub async fn read(path: &str) -> io::Result<Reply> {
    // Without NONBLOCK, opening a pipe that nobody writes to would wait forever.
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(OFlags::NONBLOCK.bits().cast_signed())
        .open(path)
        .await?;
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

/// Creates missing folders and replaces an existing file. If something goes wrong, such as a full
/// disk, the existing file stays as it was.
pub async fn write(path: &str, body: &[u8]) -> io::Result<Reply> {
    // Follows links, so the file they point to is replaced and not the link.
    let path = match fs::canonicalize(path).await {
        Ok(path) => path,
        Err(_) if fs::symlink_metadata(path).await.is_ok() => {
            return Err(invalid("the path is a broken link"));
        }
        Err(_) => PathBuf::from(path),
    };
    let existing = fs::metadata(&path).await.ok();
    if existing.as_ref().is_some_and(|found| !found.is_file()) {
        return Err(invalid("not a regular file"));
    }
    let (Some(folder), Some(_)) = (path.parent(), path.file_name()) else {
        return Err(invalid("not a file name"));
    };
    fs::create_dir_all(folder).await?;

    let (temporary, mut file) = create_temporary(folder).await?;
    let replace = async {
        file.write_all(body).await?;
        file.flush().await?;
        if let Some(existing) = existing {
            fs::set_permissions(&temporary, existing.permissions()).await?;
        }
        fs::rename(&temporary, &path).await
    };
    if let Err(error) = replace.await {
        // It may not exist, so failing is fine.
        let _ = fs::remove_file(&temporary).await;
        return Err(error);
    }
    Ok(Reply {
        response: Response::Written,
        body: Vec::new(),
    })
}

/// Never opens a file that already exists.
async fn create_temporary(folder: &Path) -> io::Result<(PathBuf, fs::File)> {
    loop {
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = folder.join(format!(".bloodbox-{}-{count}", std::process::id()));
        let mut options = fs::OpenOptions::new();
        match options.write(true).create_new(true).open(&path).await {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            opened => return Ok((path, opened?)),
        }
    }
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
