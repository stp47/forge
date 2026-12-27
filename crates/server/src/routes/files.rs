use std::cell::Cell;
use std::collections::BinaryHeap;
use std::fs::{File, Metadata};
use std::io::{self, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use forge_protocol::{ProjectEntry, ProjectFiles};
use rustix::fs::{FileType, Mode, OFlags, RawDir, ResolveFlags, openat2};
use serde::Deserialize;
use tokio::sync::{Semaphore, SemaphorePermit, mpsc};
use tokio_util::sync::CancellationToken;

use super::{blocking_response, json_error, not_found};
use crate::store::App;

mod archive;

const PAGE: usize = 256;
const CHUNK: usize = 128 * 1024;
static LISTS: Semaphore = Semaphore::const_new(4);
static DOWNLOADS: Semaphore = Semaphore::const_new(8);
static ARCHIVES: Semaphore = Semaphore::const_new(2);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Listing {
    #[serde(default)]
    path: String,
    #[serde(default)]
    hidden: bool,
    after: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum ZipMode {
    Source,
    Full,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Download {
    path: String,
    zip: Option<ZipMode>,
}

fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.contains(['/', '\\'])
        && !name.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

fn valid_path(path: &str) -> bool {
    path.is_empty() || (path.len() < 4096 && path.split('/').all(valid_name))
}

fn child(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.to_owned()
    } else {
        format!("{path}/{name}")
    }
}

fn root(app: &App, project: &str) -> io::Result<File> {
    let dir = app.project_dir(project).ok_or(io::ErrorKind::NotFound)?;
    Ok(openat2(
        rustix::fs::CWD,
        dir,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW,
        Mode::empty(),
        ResolveFlags::NO_MAGICLINKS,
    )?
    .into())
}

fn resolve(dir: &File, path: &str, flags: OFlags) -> io::Result<File> {
    Ok(openat2(
        dir,
        if path.is_empty() { "." } else { path },
        flags | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?
    .into())
}

fn directory(dir: &File, path: &str) -> io::Result<File> {
    resolve(dir, path, OFlags::RDONLY | OFlags::DIRECTORY)
}

fn regular(dir: &File, path: &str) -> io::Result<(File, Metadata)> {
    let fd = resolve(dir, path, OFlags::PATH)?;
    let meta = fd.metadata()?;
    if !meta.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let file = File::open(fd_path(&fd))?;
    Ok((file, meta))
}

fn fd_path(file: &File) -> String {
    format!("/proc/self/fd/{}", file.as_raw_fd())
}

fn unchanged(file: &File, before: &Metadata) -> io::Result<()> {
    let after = file.metadata()?;
    if after.len() != before.len()
        || after.mtime() != before.mtime()
        || after.mtime_nsec() != before.mtime_nsec()
        || after.ctime() != before.ctime()
        || after.ctime_nsec() != before.ctime_nsec()
    {
        return Err(io::Error::other("file changed during download"));
    }
    Ok(())
}

fn cursor(after: &str) -> Option<(bool, &str)> {
    let (kind, name) = after.split_at_checked(1)?;
    if name.len() > 255 || !valid_name(name) {
        return None;
    }
    Some((
        match kind {
            "0" => false,
            "1" => true,
            _ => return None,
        },
        name,
    ))
}

fn page(
    dir: &File,
    query: &Listing,
    source_available: bool,
    cancel: &CancellationToken,
) -> io::Result<ProjectFiles> {
    let after = query.after.as_deref().and_then(cursor);
    let mut names: BinaryHeap<(bool, String)> = BinaryHeap::with_capacity(PAGE);
    let mut more = false;
    let mut partial = false;
    let mut buf = [MaybeUninit::uninit(); 32768];
    let mut entries = RawDir::new(dir, &mut buf);
    while let Some(entry) = entries.next() {
        if cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let entry = entry?;
        let bytes = entry.file_name().to_bytes();
        if bytes == b"." || bytes == b".." || (!query.hidden && bytes.starts_with(b".")) {
            continue;
        }
        let Ok(name) = std::str::from_utf8(bytes) else {
            partial = true;
            continue;
        };
        let file = match entry.file_type() {
            FileType::Directory => false,
            FileType::RegularFile => true,
            FileType::Unknown => {
                match resolve(dir, name, OFlags::PATH).and_then(|fd| fd.metadata()) {
                    Ok(m) if m.is_dir() => false,
                    Ok(m) if m.is_file() => true,
                    _ => {
                        partial = true;
                        continue;
                    }
                }
            }
            _ => {
                partial = true;
                continue;
            }
        };
        if !valid_name(name) {
            partial = true;
            continue;
        }
        if after.is_some_and(|key| (file, name) <= key) {
            continue;
        }
        if names.len() < PAGE {
            names.push((file, name.to_owned()));
        } else {
            more = true;
            if let Some((kind, last)) = names.peek()
                && (file, name) < (*kind, last.as_str())
                && let Some(mut item) = names.peek_mut()
            {
                item.0 = file;
                item.1.clear();
                item.1.push_str(name);
            }
        }
    }
    let sorted = names.into_sorted_vec();
    let next = sorted
        .last()
        .filter(|_| more)
        .map(|(file, name)| format!("{}{name}", u8::from(*file)));
    let mut entries = Vec::with_capacity(sorted.len());
    for (file, name) in sorted {
        let size = match resolve(dir, &name, OFlags::PATH).and_then(|fd| fd.metadata()) {
            Ok(m) if file && m.is_file() => Some(m.len()),
            Ok(m) if !file && m.is_dir() => None,
            _ => {
                partial = true;
                continue;
            }
        };
        entries.push(ProjectEntry { name, size });
    }
    Ok(ProjectFiles {
        entries,
        next,
        partial,
        source_available,
    })
}

fn busy() -> Response {
    json_error(
        StatusCode::TOO_MANY_REQUESTS,
        "too many active file requests",
    )
}

pub(super) async fn list(
    State(app): State<Arc<App>>,
    Path(project): Path<String>,
    Query(query): Query<Listing>,
) -> Response {
    if !valid_path(&query.path)
        || query
            .after
            .as_deref()
            .is_some_and(|key| cursor(key).is_none())
    {
        return super::bad_request("invalid directory path");
    }
    let Ok(slot) = LISTS.try_acquire() else {
        return busy();
    };
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    blocking_response(move || {
        let _slot = slot;
        match root(&app, &project).and_then(|root| {
            let (dir, rules) = archive::source(root, &query.path)?;
            let available = rules.is_some();
            drop(rules);
            page(&dir, &query, available, &cancel)
        }) {
            Ok(page) => Json(page).into_response(),
            Err(_) => not_found("directory unavailable"),
        }
    })
    .await
}

fn disposition(name: &str) -> String {
    use std::fmt::Write;
    let mut plain = String::new();
    let mut encoded = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_') {
            plain.push(char::from(b));
            encoded.push(char::from(b));
        } else {
            plain.push('_');
            let _ = write!(encoded, "%{b:02X}");
        }
    }
    format!("attachment; filename=\"{plain}\"; filename*=UTF-8''{encoded}")
}

pub(super) async fn download(
    State(app): State<Arc<App>>,
    Path(project): Path<String>,
    Query(query): Query<Download>,
    method: Method,
) -> Response {
    if !valid_path(&query.path) || (query.path.is_empty() && query.zip.is_none()) {
        return super::bad_request("invalid download path");
    }
    let limit = if query.zip.is_some() {
        &ARCHIVES
    } else {
        &DOWNLOADS
    };
    let Ok(slot) = limit.try_acquire() else {
        return busy();
    };
    blocking_response(move || {
        let Ok(root) = root(&app, &project) else {
            return not_found("project unavailable");
        };
        let path = query.path;
        let name = path
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(&project);
        let mut response = Response::builder();
        let body = if let Some(mode) = query.zip {
            let (dir, rules) = match mode {
                ZipMode::Full => match directory(&root, &path) {
                    Ok(dir) => (dir, None),
                    Err(_) => return not_found("directory unavailable"),
                },
                ZipMode::Source => match archive::source(root, &path) {
                    Ok((dir, Some(rules))) => (dir, Some(rules)),
                    Ok((_, None)) => {
                        return json_error(StatusCode::CONFLICT, "source archive unavailable");
                    }
                    Err(_) => return not_found("directory unavailable"),
                },
            };
            response = response
                .header(header::CONTENT_TYPE, "application/zip")
                .header(
                    header::CONTENT_DISPOSITION,
                    disposition(&format!("{name}.zip")),
                );
            if method == Method::HEAD {
                Body::empty()
            } else {
                stream(slot, move |sink| archive::write(&dir, &path, rules, sink))
            }
        } else {
            let Ok((file, meta)) = regular(&root, &path) else {
                return not_found("file unavailable");
            };
            response = response
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::CONTENT_LENGTH, meta.len())
                .header(header::CONTENT_DISPOSITION, disposition(name));
            if method == Method::HEAD || meta.len() == 0 {
                Body::empty()
            } else {
                stream(slot, move |sink| send_file(file, &meta, sink))
            }
        };
        response.body(body).unwrap()
    })
    .await
}

fn send_file(mut file: File, meta: &Metadata, sink: &Sink) -> io::Result<()> {
    let mut left = meta.len();
    while left > 0 {
        sink.check()?;
        let n = left.min(CHUNK as u64) as usize;
        let mut buf = vec![0; n];
        file.read_exact(&mut buf)?;
        left -= n as u64;
        if left == 0 {
            unchanged(&file, meta)?;
        }
        sink.send(Bytes::from(buf))?;
    }
    Ok(())
}

struct Sink {
    tx: mpsc::Sender<Bytes>,
    discard: Cell<bool>,
}

impl Sink {
    fn check(&self) -> io::Result<()> {
        if self.tx.is_closed() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(())
    }

    fn send(&self, bytes: Bytes) -> io::Result<()> {
        match self.tx.try_send(bytes) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(io::ErrorKind::BrokenPipe.into()),
            Err(mpsc::error::TrySendError::Full(bytes)) => tokio::runtime::Handle::current()
                .block_on(async {
                    tokio::time::timeout(Duration::from_secs(60), self.tx.send(bytes)).await
                })
                .map_err(|_| io::ErrorKind::TimedOut)?
                .map_err(|_| io::ErrorKind::BrokenPipe.into()),
        }
    }
}

impl Write for &Sink {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.discard.get() {
            return Ok(data.len());
        }
        let n = data.len().min(CHUNK);
        if let Err(error) = self.send(Bytes::copy_from_slice(&data[..n])) {
            self.discard.set(true);
            return Err(error);
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn stream(
    slot: SemaphorePermit<'static>,
    write: impl FnOnce(&Sink) -> io::Result<()> + Send + 'static,
) -> Body {
    let (tx, rx) = mpsc::channel(4);
    let slot = Arc::new(slot);
    let worker_slot = slot.clone();
    let task = tokio::task::spawn_blocking(move || {
        let _slot = worker_slot;
        write(&Sink {
            tx,
            discard: Cell::new(false),
        })
    });
    Body::from_stream(futures_util::stream::try_unfold(
        (rx, task, slot),
        |(mut rx, task, slot)| async move {
            if let Some(chunk) = rx.recv().await {
                return Ok::<_, io::Error>(Some((chunk, (rx, task, slot))));
            }
            task.await.map_err(io::Error::other)??;
            Ok(None)
        },
    ))
}

#[cfg(test)]
mod tests;
