use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::{Component, Path, PathBuf};

use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, ResolveFlags, fchmod, fstat, fsync, mkdirat, openat2, statat,
    unlinkat,
};
use rustix::io::Errno;

pub const MAX_PATH_BYTES: usize = 4096;
pub const MAX_DIR_ENTRIES: usize = 4096;
const DIR_MODE: u32 = 0o755;
const FILE_MODE: u32 = 0o644;

#[derive(Debug)]
pub enum JailError {
    Escape(String),
    Invalid(String),
    NotFound(String),
    TooLarge { limit: usize },
    Published(io::Error),
    Io(io::Error),
}

impl fmt::Display for JailError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Escape(p) => write!(
                f,
                "path {p:?} escapes the project root: only paths relative to the project are allowed"
            ),
            Self::Invalid(m) => write!(f, "invalid path: {m}"),
            Self::NotFound(p) => write!(f, "no such file or directory: {p}"),
            Self::TooLarge { limit } => write!(f, "file exceeds the {limit} byte limit"),
            Self::Published(e) => write!(
                f,
                "file replaced but directory sync failed: {e}. Check the file before retrying"
            ),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for JailError {}

impl From<io::Error> for JailError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

pub fn normalize(rel: &str) -> Result<String, JailError> {
    if rel.as_bytes().contains(&0) {
        return Err(JailError::Invalid("embedded NUL byte".to_owned()));
    }
    if rel.len() > MAX_PATH_BYTES {
        return Err(JailError::Invalid(format!(
            "path longer than {MAX_PATH_BYTES} bytes"
        )));
    }
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err(JailError::Escape(rel.to_owned()));
    }
    let mut parts: Vec<&str> = Vec::new();
    for c in path.components() {
        match c {
            Component::Normal(n) => parts.push(
                n.to_str()
                    .ok_or_else(|| JailError::Invalid("path is not valid UTF-8".to_owned()))?,
            ),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(JailError::Escape(rel.to_owned()));
            }
        }
    }
    Ok(if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    Other,
}

impl EntryKind {
    fn of(t: FileType) -> Self {
        if t.is_file() {
            Self::File
        } else if t.is_dir() {
            Self::Dir
        } else if t.is_symlink() {
            Self::Symlink
        } else {
            Self::Other
        }
    }
}

#[derive(Debug, Clone)]
pub struct EntryInfo {
    pub name: String,
    pub kind: EntryKind,
}

pub(super) enum ReadEntry {
    File(Vec<u8>),
    Directory(OwnedFd),
}

pub struct Jail {
    root: OwnedFd,
    path: PathBuf,
}

impl Jail {
    pub fn open(root: &Path) -> Result<Self, JailError> {
        let fd = openat2(
            rustix::fs::CWD,
            root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
            ResolveFlags::NO_MAGICLINKS,
        )
        .map_err(|e| match e {
            Errno::NOENT | Errno::NOTDIR => JailError::NotFound(root.display().to_string()),
            other => JailError::Io(other.into()),
        })?;
        let path = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        Ok(Self { root: fd, path })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn check_root(&self) -> Result<(), JailError> {
        let open = fstat(&self.root).map_err(|e| JailError::Io(e.into()))?;
        let current = statat(rustix::fs::CWD, &self.path, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| JailError::Io(e.into()))?;
        if (open.st_dev, open.st_ino) != (current.st_dev, current.st_ino) {
            return Err(JailError::Invalid(
                "project root changed since the session was opened".into(),
            ));
        }
        Ok(())
    }

    fn err(rel: &str, e: Errno) -> JailError {
        match e {
            Errno::NOENT => JailError::NotFound(rel.to_owned()),
            Errno::NOTDIR => JailError::Invalid(format!("not a directory: {rel}")),
            Errno::LOOP | Errno::XDEV | Errno::ACCESS => JailError::Escape(rel.to_owned()),
            other => JailError::Io(other.into()),
        }
    }

    fn open_at(&self, rel: &str, flags: OFlags, mode: Mode) -> Result<OwnedFd, JailError> {
        openat2(
            self.root.as_fd(),
            rel,
            flags | OFlags::CLOEXEC,
            mode,
            ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS,
        )
        .map_err(|e| Self::err(rel, e))
    }

    fn walk_dirs(&self, rel: &str, create: bool) -> Result<OwnedFd, JailError> {
        let mut cur = self.root.try_clone().map_err(JailError::Io)?;
        if rel == "." {
            return Ok(cur);
        }
        for comp in rel.split('/') {
            if comp.is_empty() || comp == "." {
                continue;
            }
            let next = match openat2(
                cur.as_fd(),
                comp,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS,
            ) {
                Ok(fd) => fd,
                Err(Errno::NOENT) if create => {
                    match mkdirat(cur.as_fd(), comp, Mode::from_bits_truncate(DIR_MODE)) {
                        Ok(()) | Err(Errno::EXIST) => {
                            fsync(&cur).map_err(|e| JailError::Io(e.into()))?
                        }
                        Err(e) => return Err(Self::err(comp, e)),
                    }
                    openat2(
                        cur.as_fd(),
                        comp,
                        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                        Mode::empty(),
                        ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS,
                    )
                    .map_err(|e| Self::err(comp, e))?
                }
                Err(Errno::NOENT) => return Err(JailError::NotFound(rel.to_owned())),
                Err(e) => return Err(Self::err(rel, e)),
            };
            cur = next;
        }
        Ok(cur)
    }

    fn parent_of(&self, rel: &str, create: bool) -> Result<(OwnedFd, String), JailError> {
        if rel == "." {
            return Err(JailError::Invalid(
                "the project root is not a file".to_owned(),
            ));
        }
        match rel.rsplit_once('/') {
            None => Ok((
                self.root.try_clone().map_err(JailError::Io)?,
                rel.to_owned(),
            )),
            Some((dir, name)) => {
                if name.is_empty() | name.contains('/') {
                    return Err(JailError::Invalid(rel.to_owned()));
                }
                Ok((self.walk_dirs(dir, create)?, name.to_owned()))
            }
        }
    }

    pub(super) fn search_file(&self, path: &Path, limit: u64) -> Result<impl Read, JailError> {
        let rel = path
            .strip_prefix(&self.path)
            .ok()
            .and_then(Path::to_str)
            .ok_or_else(|| JailError::Invalid("expected a UTF-8 project path".into()))?;
        let fd = self.open_at(
            rel,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW,
            Mode::empty(),
        )?;
        let file = std::fs::File::from(fd);
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(JailError::Invalid(format!("{rel} is not a regular file")));
        }
        if meta.len() > limit {
            return Err(JailError::TooLarge {
                limit: limit as usize,
            });
        }
        Ok(Read::take(file, limit))
    }

    pub fn read_bytes(&self, rel: &str, limit: usize) -> Result<Vec<u8>, JailError> {
        match self.read_entry(rel, limit)? {
            ReadEntry::File(bytes) => Ok(bytes),
            ReadEntry::Directory(_) => {
                Err(JailError::Invalid(format!("{rel} is not a regular file")))
            }
        }
    }

    pub(super) fn read_entry(&self, rel: &str, limit: usize) -> Result<ReadEntry, JailError> {
        let rel = normalize(rel)?;
        let fd = self.open_at(&rel, OFlags::RDONLY | OFlags::NONBLOCK, Mode::empty())?;
        let st = fstat(&fd).map_err(|e| JailError::Io(e.into()))?;
        let kind = FileType::from_raw_mode(st.st_mode);
        if kind.is_dir() {
            return Ok(ReadEntry::Directory(fd));
        }
        if !kind.is_file() {
            return Err(JailError::Invalid(format!("{rel} is not a regular file")));
        }
        if st.st_size > limit as i64 {
            return Err(JailError::TooLarge { limit });
        }
        let mut buf = Vec::with_capacity((st.st_size.max(0) as usize).min(limit) + 1);
        let mut file = std::fs::File::from(fd);
        let read = (&mut file)
            .take(limit as u64 + 1)
            .read_to_end(&mut buf)
            .map_err(JailError::Io)?;
        if read > limit {
            return Err(JailError::TooLarge { limit });
        }
        Ok(ReadEntry::File(buf))
    }

    pub fn read_text(&self, rel: &str, limit: usize) -> Result<String, JailError> {
        let bytes = self.read_bytes(rel, limit)?;
        String::from_utf8(bytes)
            .map_err(|_| JailError::Invalid(format!("{rel} is not valid UTF-8")))
    }

    #[cfg(test)]
    pub fn write_bytes(
        &self,
        rel: &str,
        data: &[u8],
        create_parents: bool,
    ) -> Result<(), JailError> {
        let before = self.read_bytes(rel, super::tools::MAX_READ_BYTES).ok();
        self.publish_bytes(
            rel,
            data,
            create_parents,
            before.as_deref(),
            &tokio_util::sync::CancellationToken::new(),
        )
    }

    pub(crate) fn publish_bytes(
        &self,
        rel: &str,
        data: &[u8],
        create_parents: bool,
        expected: Option<&[u8]>,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<(), JailError> {
        let rel = normalize(rel)?;
        self.check_root()?;
        let (parent, name) = self.parent_of(&rel, create_parents)?;
        let mode = existing_mode(parent.as_fd(), name.as_str());
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut attempt = 0;
        let (fd, tmp) = loop {
            let tmp = format!(".forge-{}-{}.tmp", std::process::id(), next_tmp());
            match openat2(
                parent.as_fd(),
                tmp.as_str(),
                flags,
                mode,
                ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS,
            ) {
                Ok(fd) => break (fd, tmp),
                Err(Errno::EXIST) if attempt < 4 => {
                    attempt += 1;
                }
                Err(e) => return Err(Self::err(&name, e)),
            }
        };
        let mut file = std::fs::File::from(fd);
        if let Err(e) = fchmod(&file, mode) {
            let _ = file.sync_all();
            drop(file);
            let _ = unlinkat(parent.as_fd(), tmp.as_str(), AtFlags::empty());
            return Err(JailError::Io(e.into()));
        }
        let write = file
            .write_all(data)
            .and_then(|()| file.sync_all())
            .map_err(JailError::Io);
        drop(file);
        if let Err(e) = write {
            let _ = unlinkat(parent.as_fd(), tmp.as_str(), AtFlags::empty());
            return Err(e);
        }
        let publish = || -> Result<(), JailError> {
            let mut flags = rustix::fs::RenameFlags::empty();
            if let Some(expected) = expected {
                if self.read_bytes(&rel, expected.len()).as_deref().ok() != Some(expected) {
                    return Err(JailError::Invalid(
                        "file changed while writing, read it again".into(),
                    ));
                }
            } else {
                flags = rustix::fs::RenameFlags::NOREPLACE;
            }
            if cancel.is_cancelled() {
                return Err(JailError::Invalid("write cancelled".into()));
            }
            self.check_root()?;
            rustix::fs::renameat_with(
                parent.as_fd(),
                tmp.as_str(),
                parent.as_fd(),
                name.as_str(),
                flags,
            )
            .map_err(|e| {
                if e == Errno::EXIST {
                    JailError::Invalid(
                        "file was created concurrently, read it before editing".into(),
                    )
                } else {
                    Self::err(&rel, e)
                }
            })
        };
        if let Err(e) = publish() {
            let _ = unlinkat(parent.as_fd(), tmp.as_str(), AtFlags::empty());
            return Err(e);
        }
        fsync(&parent).map_err(|e| JailError::Published(e.into()))
    }

    #[cfg(test)]
    fn write_text(&self, rel: &str, text: &str, create_parents: bool) -> Result<(), JailError> {
        self.write_bytes(rel, text.as_bytes(), create_parents)
    }

    pub fn stat(&self, rel: &str) -> Result<EntryInfo, JailError> {
        let rel = normalize(rel)?;
        let fd = self.open_at(&rel, OFlags::PATH | OFlags::NOFOLLOW, Mode::empty())?;
        let st = fstat(&fd).map_err(|e| JailError::Io(e.into()))?;
        let name = rel.rsplit('/').next().unwrap_or(&rel).to_owned();
        Ok(EntryInfo {
            name,
            kind: EntryKind::of(FileType::from_raw_mode(st.st_mode)),
        })
    }

    #[cfg(test)]
    fn list(&self, rel: &str) -> Result<Vec<EntryInfo>, JailError> {
        let rel = normalize(rel)?;
        let fd = self.open_at(&rel, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())?;
        Self::list_open(fd, &rel).map(|(entries, _)| entries)
    }

    pub(super) fn list_open(fd: OwnedFd, rel: &str) -> Result<(Vec<EntryInfo>, bool), JailError> {
        let proc_path = format!("/proc/self/fd/{}", fd.as_raw_fd());
        let entries = std::fs::read_dir(&proc_path).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                JailError::NotFound(rel.to_owned())
            } else {
                JailError::Io(e)
            }
        })?;
        let mut out = Vec::new();
        let mut partial = false;
        for entry in entries {
            if out.len() == MAX_DIR_ENTRIES {
                partial = true;
                break;
            }
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                partial = true;
                continue;
            };
            let kind = match entry.file_type() {
                Ok(t) => EntryKind::of(FileType::from_raw_mode(file_type_mode(&t))),
                Err(_) => EntryKind::Other,
            };
            out.push(EntryInfo { name, kind });
        }
        out.sort_by(|a, b| {
            let rank = |k: EntryKind| usize::from(k != EntryKind::Dir);
            rank(a.kind)
                .cmp(&rank(b.kind))
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok((out, partial))
    }
}

#[cfg(unix)]
fn file_type_mode(t: &std::fs::FileType) -> u32 {
    use std::os::unix::fs::FileTypeExt;
    if t.is_file() {
        0o100_000
    } else if t.is_dir() {
        0o040_000
    } else if t.is_symlink() {
        0o120_000
    } else if t.is_block_device() {
        0o060_000
    } else if t.is_char_device() {
        0o020_000
    } else if t.is_fifo() {
        0o010_000
    } else {
        0o140_000
    }
}

fn existing_mode<Fd: AsFd>(dir: Fd, name: &str) -> Mode {
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) if FileType::from_raw_mode(st.st_mode).is_file() => {
            Mode::from_bits_truncate(st.st_mode & 0o7777)
        }
        _ => Mode::from_bits_truncate(FILE_MODE),
    }
}

fn next_tmp() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_jail() -> (tempfile::TempDir, Jail) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let jail = Jail::open(dir.path()).unwrap();
        (dir, jail)
    }

    #[test]
    fn replacing_the_project_directory_invalidates_old_writers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("project");
        let retired = dir.path().join("previous");
        std::fs::create_dir(&path).unwrap();
        let jail = Jail::open(&path).unwrap();
        std::fs::rename(&path, &retired).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(jail.write_text("new/file", "test", true).is_err());
        assert!(!retired.join("new").exists());
        assert!(!path.join("new").exists());
    }

    #[test]
    fn concurrent_creators_can_share_new_parent_directories() {
        let (dir, jail) = temp_jail();
        let ready = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for n in 0..8 {
                let ready = &ready;
                let jail = &jail;
                scope.spawn(move || {
                    ready.wait();
                    jail.write_text(&format!("new/nested/{n}"), "test", true)
                        .unwrap();
                });
            }
        });
        assert_eq!(
            std::fs::read_dir(dir.path().join("new/nested"))
                .unwrap()
                .count(),
            8
        );
    }

    #[test]
    fn writing_keeps_the_executable_bit_and_the_private_mode() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, jail) = temp_jail();
        jail.write_text("run.sh", "echo one", false).unwrap();
        let path = dir.path().join("run.sh");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o750)).unwrap();
        jail.write_text("run.sh", "echo two", false).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o750);
    }

    #[test]
    fn a_long_basename_can_be_written() {
        let (_dir, jail) = temp_jail();
        let name = format!("{}.txt", "a".repeat(240));
        jail.write_text(&name, "x", false).unwrap();
        assert_eq!(jail.read_text(&name, 16).unwrap(), "x");
    }

    #[test]
    fn normalize_rejects_traversal_and_absolute_paths() {
        assert_eq!(normalize("a/b").unwrap(), "a/b");
        assert_eq!(normalize("./a/./b").unwrap(), "a/b");
        assert_eq!(normalize("").unwrap(), ".");
        assert_eq!(normalize(".").unwrap(), ".");
        assert!(matches!(
            normalize("../etc/passwd"),
            Err(JailError::Escape(_))
        ));
        assert!(matches!(normalize("a/../../b"), Err(JailError::Escape(_))));
        assert!(matches!(
            normalize("/etc/passwd"),
            Err(JailError::Escape(_))
        ));
    }

    #[test]
    fn checked_publication_preserves_a_concurrent_create_and_cleans_up_temps() {
        let (_dir, jail) = temp_jail();
        let token = tokio_util::sync::CancellationToken::new();
        jail.write_text("sub/file", "external", false).unwrap();
        for expected in [None, Some(b"previous".as_slice())] {
            assert!(
                jail.publish_bytes("sub/file", b"new", false, expected, &token)
                    .is_err()
            );
        }
        token.cancel();
        assert!(
            jail.publish_bytes("sub/file", b"new", false, Some(b"external"), &token)
                .is_err()
        );
        assert_eq!(jail.read_text("sub/file", 32).unwrap(), "external");
        assert_eq!(jail.list("sub").unwrap().len(), 1);
    }

    #[test]
    fn round_trips_text_and_creates_parents() {
        let (_dir, jail) = temp_jail();
        jail.write_text("sub/deep/file.txt", "hello", true).unwrap();
        assert_eq!(jail.read_text("sub/deep/file.txt", 1024).unwrap(), "hello");
        assert_eq!(
            jail.stat("sub/deep/file.txt").unwrap().kind,
            EntryKind::File
        );
    }

    #[test]
    fn refuses_absolute_and_traversal_writes() {
        let (_dir, jail) = temp_jail();
        assert!(jail.write_text("/tmp/escape.txt", "x", false).is_err());
        assert!(jail.write_text("../escape.txt", "x", false).is_err());
        assert!(jail.write_text("sub/../../escape.txt", "x", false).is_err());
    }

    #[test]
    fn refuses_symlink_escape() {
        let (dir, jail) = temp_jail();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        let err = jail.read_text("link/secret.txt", 1024).unwrap_err();
        assert!(matches!(err, JailError::Escape(_)), "{err}");
    }

    #[test]
    fn lists_directories_first() {
        let (_dir, jail) = temp_jail();
        jail.write_text("zeta.txt", "z", false).unwrap();
        jail.write_text("alpha.txt", "a", false).unwrap();
        let names: Vec<String> = jail
            .list(".")
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, vec!["sub", "alpha.txt", "zeta.txt"]);
    }

    #[test]
    fn rejects_oversized_reads() {
        let (_dir, jail) = temp_jail();
        jail.write_text("big.txt", &"a".repeat(2048), false)
            .unwrap();
        assert!(matches!(
            jail.read_text("big.txt", 1024),
            Err(JailError::TooLarge { .. })
        ));
    }

    #[test]
    fn rejects_non_utf8_file_names_in_paths() {
        assert!(normalize("a\0b").is_err());
    }
}
