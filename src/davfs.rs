//! The WebDAV filesystem: a working tree on disk, with `.git` hidden, uploads written
//! atomically through temp files inside `.git`, an upload size limit, symlinks never
//! followed, and every mutation reported to a `ChangeSink`.
//!
//! Contract with `dav-server` 0.12 (verified by tests/davfs.rs): a PUT calls
//! `DavFile::flush` once after the last body chunk, and a recursive DELETE or COPY
//! calls the filesystem once per child. So `flush` is the commit point for an upload,
//! and a request can record many changes. LOCK on a missing path opens a file for
//! writing and drops it without flushing, so no empty "lock-null" file is created.

use std::fmt;
use std::io::{self, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::{Buf, Bytes};
use dav_server::davpath::DavPath;
use dav_server::fs::{
    DavDirEntry, DavFile, DavFileSystem, DavMetaData, FsError, FsFuture, FsResult, FsStream,
    OpenOptions, ReadDirMeta,
};
use futures_util::{FutureExt, future, stream};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::brand::TMP_DIR_NAME;
use crate::change::{Change, ChangeSink, Op};

#[cfg(test)]
mod tests {
    use super::{is_dotgit_alias, open_beneath};

    #[test]
    fn open_beneath_follows_no_symlink_anywhere_on_the_way() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "top secret").unwrap();
        std::fs::create_dir(root.path().join("d")).unwrap();
        std::fs::write(root.path().join("d/ok.md"), "fine").unwrap();
        // what a symlink swapped in after `resolve` looked would be
        std::os::unix::fs::symlink(outside.path(), root.path().join("dirlink")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), root.path().join("d/link"))
            .unwrap();

        let read =
            |rel: &str| open_beneath(root.path(), rel).map(|f| std::io::read_to_string(f).unwrap());
        assert_eq!(read("d/ok.md").unwrap(), "fine");
        for rel in ["dirlink/secret", "d/link", "../secret", "d/../../secret"] {
            let err = read(rel).expect_err(rel);
            assert_ne!(err.kind(), std::io::ErrorKind::Other, "{rel}: {err}");
        }
        assert_eq!(
            read("d/link").unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[test]
    fn aliases_are_recognised_and_ordinary_names_are_not() {
        for name in [
            ".git",
            ".GIT",
            ".Git",
            ".git.",
            ".git ",
            ".git. .",
            "GIT~1",
            "git~1",
            ".g\u{200c}it",
            ".git::$INDEX_ALLOCATION",
            ".GiT\u{feff}",
        ] {
            assert!(is_dotgit_alias(name), "{name:?}");
        }
        for name in [
            ".gitignore",
            ".gitattributes",
            ".github",
            ".git-notes.md",
            "gitfoo",
            "git",
            "my.git",
            ".gi",
            "git~2",
            "..git",
            "",
        ] {
            assert!(!is_dotgit_alias(name), "{name:?}");
        }
    }
}

#[derive(Clone)]
pub struct GitFs {
    root: Arc<PathBuf>,
    tmp_dir: Arc<PathBuf>,
    max_file_size: Option<u64>,
    sink: Arc<dyn ChangeSink>,
}

/// True for names that git, or the filesystem of someone who clones this repository,
/// treats as the `.git` directory: other letter cases (`.GIT`), trailing dots and
/// spaces (`.git.`), the Windows short name (`GIT~1`), NTFS stream suffixes
/// (`.git::$INDEX_ALLOCATION`) and macOS-ignored invisible characters (`.g<ZWNJ>it`).
pub fn is_dotgit_alias(name: &str) -> bool {
    let base = name.split(':').next().unwrap_or(name);
    let visible: String = base
        .chars()
        .filter(|c| {
            !matches!(
                *c,
                '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}'
            )
        })
        .collect();
    let lower = visible.to_lowercase();
    let trimmed = lower.trim_end_matches(['.', ' ']);
    trimmed == ".git" || trimmed == "git~1"
}

/// True if the folder `dir` holds, at any depth, an entry that WebDAV never shows: a
/// symlink or a `.git` lookalike. Neither can be made over WebDAV, but a person can put one
/// there. Symlinks are not followed.
pub fn holds_hidden_entries(dir: &Path) -> bool {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if is_dotgit_alias(&entry.file_name().to_string_lossy()) {
                return true;
            }
            match entry.file_type() {
                Ok(t) if t.is_symlink() => return true,
                Ok(t) if t.is_dir() => stack.push(entry.path()),
                _ => {}
            }
        }
    }
    false
}

impl GitFs {
    /// `root` must be a git working tree (its `.git` directory holds upload temp files).
    /// Leftover temp files from a crash are removed.
    pub fn new(root: PathBuf, max_file_size: Option<u64>, sink: Arc<dyn ChangeSink>) -> GitFs {
        let tmp_dir = root.join(".git").join(TMP_DIR_NAME);
        if let Ok(entries) = std::fs::read_dir(&tmp_dir) {
            for entry in entries.flatten() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        GitFs {
            root: Arc::new(root),
            tmp_dir: Arc::new(tmp_dir),
            max_file_size,
            sink,
        }
    }

    /// The same file system reporting its changes to `sink`.
    pub fn with_sink(&self, sink: Arc<dyn ChangeSink>) -> GitFs {
        GitFs {
            sink,
            ..self.clone()
        }
    }

    /// Repo-relative path with `/` separators ("" for the root). Rejects `.git` components.
    fn rel(&self, path: &DavPath, write: bool) -> FsResult<String> {
        let Ok(text) = std::str::from_utf8(path.as_bytes()) else {
            return Err(denied(write));
        };
        let mut parts = Vec::new();
        for component in text.split('/') {
            match component {
                "" | "." => {}
                ".." => return Err(FsError::Forbidden),
                c if is_dotgit_alias(c) => return Err(denied(write)),
                c => parts.push(c),
            }
        }
        Ok(parts.join("/"))
    }

    /// Filesystem path for `rel`, refusing to pass through any symlink.
    async fn resolve(&self, rel: &str, write: bool) -> FsResult<PathBuf> {
        let mut current = self.root.as_ref().clone();
        for component in rel.split('/').filter(|c| !c.is_empty()) {
            current.push(component);
            match tokio::fs::symlink_metadata(&current).await {
                Ok(md) if md.file_type().is_symlink() => return Err(denied(write)),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_err(&e)),
            }
        }
        Ok(current)
    }

    /// Open an existing file for reading.
    async fn open_read(&self, rel: String) -> FsResult<Box<dyn DavFile>> {
        let root = self.root.clone();
        let file = blocking(move || open_beneath(&root, &rel))
            .await
            .map_err(|e| io_err(&e))?;
        let file = tokio::fs::File::from_std(file);
        let md = file.metadata().await.map_err(|e| io_err(&e))?;
        if md.is_dir() {
            return Err(FsError::Forbidden);
        }
        Ok(Box::new(ReadFile { file }) as Box<dyn DavFile>)
    }

    /// Start an upload to `target`: a temp file that `flush` renames into place, holding a
    /// copy of the current content unless the upload truncates.
    async fn open_write(
        &self,
        rel: String,
        target: PathBuf,
        options: OpenOptions,
    ) -> FsResult<Box<dyn DavFile>> {
        if rel.is_empty() {
            return Err(FsError::Forbidden);
        }
        check_new_name(&rel)?;
        if let (Some(max), Some(size)) = (self.max_file_size, options.size)
            && size > max
        {
            return Err(FsError::TooLarge);
        }
        let exists = match tokio::fs::symlink_metadata(&target).await {
            Ok(md) if md.is_dir() => return Err(FsError::Forbidden),
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(io_err(&e)),
        };
        if exists && options.create_new {
            return Err(FsError::Exists);
        }
        if !exists && !options.create {
            return Err(FsError::NotFound);
        }
        let parent_ok = match target.parent() {
            Some(parent) => tokio::fs::metadata(parent)
                .await
                .map(|m| m.is_dir())
                .unwrap_or(false),
            None => false,
        };
        if !parent_ok {
            return Err(FsError::NotFound);
        }

        let temp = self.new_temp_path().await?;
        let mut copied = 0;
        if exists && !options.truncate {
            let (root, from, to) = (self.root.clone(), rel.clone(), temp.clone());
            copied = match blocking(move || copy_beneath(&root, &from, &to, false)).await {
                Ok(n) => n,
                Err(e) => {
                    let _ = tokio::fs::remove_file(&temp).await;
                    return Err(io_err(&e));
                }
            };
        }
        let file = match tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .append(options.append)
            .open(&temp)
            .await
        {
            Ok(f) => f,
            Err(e) => {
                let _ = tokio::fs::remove_file(&temp).await;
                return Err(io_err(&e));
            }
        };
        Ok(Box::new(WriteFile {
            file: Some(file),
            temp,
            target,
            rel,
            sink: self.sink.clone(),
            max: self.max_file_size,
            expected: options.size,
            written: 0,
            // An append (a SabreDAV PATCH with `X-Update-Range: append`) starts at the end
            // of the copied content and stays there, like `O_APPEND`.
            pos: if options.append { copied } else { 0 },
            append: options.append,
            create_only: options.create_new,
            committed: false,
        }) as Box<dyn DavFile>)
    }

    async fn new_temp_path(&self) -> FsResult<PathBuf> {
        match tokio::fs::create_dir(self.tmp_dir.as_ref()).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(FsError::GeneralFailure),
        }
        Ok(self.tmp_dir.join(uuid::Uuid::new_v4().simple().to_string()))
    }
}

/// Run a filesystem change and the `record` call that reports it as one task that keeps
/// going if the request is abandoned.
///
/// A request future can be dropped at any `.await`: `dav-server` drops the child deletions
/// still in flight when one of them fails, and a client can disconnect. The change itself
/// has already been handed to the blocking thread pool by then and will complete, but the
/// code after the `.await` that reports it would never run. The file would be gone from
/// disk and the change never committed, so git would keep it forever.
async fn detached<T: Send + 'static>(
    work: impl std::future::Future<Output = FsResult<T>> + Send + 'static,
) -> FsResult<T> {
    match tokio::spawn(work).await {
        Ok(result) => result,
        Err(_) => Err(FsError::GeneralFailure),
    }
}

/// The error for a path a client may not use: a write is refused, while a read finds
/// nothing there, so hidden entries (`.git`, symlinks) do not give away that they exist.
fn denied(write: bool) -> FsError {
    if write {
        FsError::Forbidden
    } else {
        FsError::NotFound
    }
}

fn io_err(e: &std::io::Error) -> FsError {
    use std::io::ErrorKind::*;
    match e.kind() {
        NotFound | NotADirectory => FsError::NotFound,
        PermissionDenied | DirectoryNotEmpty | IsADirectory => FsError::Forbidden,
        AlreadyExists => FsError::Exists,
        CrossesDevices => FsError::IsRemote,
        StorageFull => FsError::InsufficientStorage,
        InvalidFilename => FsError::PathTooLong,
        _ => FsError::GeneralFailure,
    }
}

/// Refuse to create a name that holds a control character or a backslash. CR and LF would
/// go raw into commit messages and the log, where they could forge lines that tools such as
/// fail2ban read, and a backslash makes a path that breaks clones on Windows. Only checked
/// for names being created, so a file made out of band can still be deleted or renamed.
fn check_new_name(rel: &str) -> FsResult<()> {
    if rel.chars().any(|c| c.is_ascii_control() || c == '\\') {
        return Err(FsError::Forbidden);
    }
    Ok(())
}

/// Open the file at `rel` below `root` for reading, following no symlink anywhere on the
/// way (`openat2` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`). `resolve` checks for
/// symlinks first, but by name: one planted between that check and the open would
/// otherwise be followed. A symlink reads as not found, as it does in `resolve`.
fn open_beneath(root: &Path, rel: &str) -> io::Result<std::fs::File> {
    use rustix::fs::{Mode, OFlags, ResolveFlags};
    use rustix::io::Errno;

    let dir = std::fs::File::open(root)?;
    let path = if rel.is_empty() { "." } else { rel };
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let resolve = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS;
    let mut attempts = 0;
    let opened = loop {
        match rustix::fs::openat2(&dir, path, flags, Mode::empty(), resolve) {
            // the kernel saw a rename or mount during the lookup and asks for a retry
            Err(Errno::AGAIN) if attempts < 8 => attempts += 1,
            // kernels before 5.6, or a seccomp profile that does not know the call: at least
            // the last component is not followed
            Err(Errno::NOSYS | Errno::PERM) => {
                break rustix::fs::openat(&dir, path, flags, Mode::empty());
            }
            other => break other,
        }
    };
    match opened {
        Ok(fd) => Ok(std::fs::File::from(fd)),
        Err(Errno::LOOP | Errno::XDEV) => Err(io::ErrorKind::NotFound.into()),
        Err(e) => Err(e.into()),
    }
}

/// Copy the file at `rel` below `root` into the new file `dest`, opening the source the
/// way `open_beneath` does. With `durable`, `dest` also gets the source's permissions and
/// is flushed to disk, ready to be renamed into place.
fn copy_beneath(root: &Path, rel: &str, dest: &Path, durable: bool) -> io::Result<u64> {
    let mut source = open_beneath(root, rel)?;
    let meta = source.metadata()?;
    if !meta.is_file() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)?;
    let copied = io::copy(&mut source, &mut out)?;
    if durable {
        out.set_permissions(meta.permissions())?;
        out.sync_all()?;
    }
    Ok(copied)
}

/// Rename `temp` over `target`, then flush the parent folder so the rename itself survives
/// a crash. With `no_replace` (a create-only upload, `If-None-Match: *`), fail with
/// `AlreadyExists` instead of replacing a file that appeared after the upload began.
fn place(temp: &Path, target: &Path, no_replace: bool) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags};
    use rustix::io::Errno;

    if no_replace {
        match rustix::fs::renameat_with(CWD, temp, CWD, target, RenameFlags::NOREPLACE) {
            Ok(()) => {}
            // a filesystem without RENAME_NOREPLACE: a hard link refuses to replace too
            Err(Errno::INVAL | Errno::NOSYS) => {
                std::fs::hard_link(temp, target)?;
                let _ = std::fs::remove_file(temp);
            }
            Err(e) => return Err(e.into()),
        }
    } else {
        std::fs::rename(temp, target)?;
    }
    // The file is in place either way; a failed flush of the folder only weakens the
    // guarantee after a crash, so it is not reported as a failed request.
    if let Some(parent) = target.parent()
        && let Err(e) = std::fs::File::open(parent).and_then(|d| d.sync_all())
    {
        tracing::debug!(error = %e, "could not flush the folder after a rename");
    }
    Ok(())
}

/// Run blocking filesystem work on the blocking pool.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|_| Err(io::Error::other("a filesystem task panicked")))
}

#[derive(Debug, Clone)]
struct Meta {
    len: u64,
    modified: SystemTime,
    dir: bool,
    inode: u64,
}

impl From<&std::fs::Metadata> for Meta {
    fn from(md: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Meta {
            len: md.len(),
            modified: md.modified().unwrap_or(UNIX_EPOCH),
            dir: md.is_dir(),
            inode: md.ino(),
        }
    }
}

impl DavMetaData for Meta {
    fn len(&self) -> u64 {
        self.len
    }

    fn modified(&self) -> FsResult<SystemTime> {
        Ok(self.modified)
    }

    fn is_dir(&self) -> bool {
        self.dir
    }

    /// Symlinks are never listed or opened, so no entry is one.
    fn is_symlink(&self) -> bool {
        false
    }

    /// Size, modification time in nanoseconds and, for files, the inode. Stable until the
    /// file changes. Every upload and copy renames a new inode into place, so two
    /// same-size writes within one tick of a coarse clock still get different tags.
    fn etag(&self) -> Option<String> {
        let nanos = self.modified.duration_since(UNIX_EPOCH).ok()?.as_nanos();
        Some(if self.dir {
            format!("{nanos:x}")
        } else {
            format!("{:x}-{nanos:x}-{:x}", self.len, self.inode)
        })
    }
}

struct Entry {
    name: Vec<u8>,
    meta: Meta,
}

impl DavDirEntry for Entry {
    fn name(&self) -> Vec<u8> {
        self.name.clone()
    }

    fn metadata(&'_ self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        future::ready(Ok(Box::new(self.meta.clone()) as Box<dyn DavMetaData>)).boxed()
    }
}

impl DavFileSystem for GitFs {
    fn open<'a>(
        &'a self,
        path: &'a DavPath,
        options: OpenOptions,
    ) -> FsFuture<'a, Box<dyn DavFile>> {
        async move {
            let writing = options.write
                || options.append
                || options.create
                || options.create_new
                || options.truncate;
            let rel = self.rel(path, writing)?;
            let target = self.resolve(&rel, writing).await?;
            if writing {
                self.open_write(rel, target, options).await
            } else {
                self.open_read(rel).await
            }
        }
        .boxed()
    }

    fn read_dir<'a>(
        &'a self,
        path: &'a DavPath,
        _meta: ReadDirMeta,
    ) -> FsFuture<'a, FsStream<Box<dyn DavDirEntry>>> {
        async move {
            let rel = self.rel(path, false)?;
            let dir = self.resolve(&rel, false).await?;
            let mut reader = tokio::fs::read_dir(&dir).await.map_err(|e| io_err(&e))?;
            let mut entries: Vec<FsResult<Box<dyn DavDirEntry>>> = Vec::new();
            while let Some(entry) = reader.next_entry().await.map_err(|e| io_err(&e))? {
                let name = entry.file_name();
                if is_dotgit_alias(&name.to_string_lossy()) {
                    continue;
                }
                let Ok(file_type) = entry.file_type().await else {
                    continue;
                };
                if file_type.is_symlink() {
                    continue;
                }
                let Ok(md) = entry.metadata().await else {
                    continue;
                };
                use std::os::unix::ffi::OsStrExt;
                entries.push(Ok(Box::new(Entry {
                    name: name.as_bytes().to_vec(),
                    meta: Meta::from(&md),
                }) as Box<dyn DavDirEntry>));
            }
            Ok(Box::pin(stream::iter(entries)) as FsStream<Box<dyn DavDirEntry>>)
        }
        .boxed()
    }

    fn metadata<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, Box<dyn DavMetaData>> {
        async move {
            let rel = self.rel(path, false)?;
            let target = self.resolve(&rel, false).await?;
            let md = tokio::fs::symlink_metadata(&target)
                .await
                .map_err(|e| io_err(&e))?;
            if md.file_type().is_symlink() {
                return Err(FsError::NotFound);
            }
            Ok(Box::new(Meta::from(&md)) as Box<dyn DavMetaData>)
        }
        .boxed()
    }

    /// A symlink is reported as not found, so this is the same as `metadata`.
    fn symlink_metadata<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, Box<dyn DavMetaData>> {
        self.metadata(path)
    }

    fn create_dir<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, ()> {
        async move {
            let rel = self.rel(path, true)?;
            if rel.is_empty() {
                return Err(FsError::Exists);
            }
            check_new_name(&rel)?;
            let target = self.resolve(&rel, true).await?;
            let sink = self.sink.clone();
            detached(async move {
                tokio::fs::create_dir(&target)
                    .await
                    .map_err(|e| io_err(&e))?;
                sink.record(Change::new(Op::Mkcol, rel));
                Ok(())
            })
            .await
        }
        .boxed()
    }

    fn remove_dir<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, ()> {
        async move {
            let rel = self.rel(path, true)?;
            if rel.is_empty() {
                return Err(FsError::Forbidden);
            }
            let target = self.resolve(&rel, true).await?;
            let sink = self.sink.clone();
            detached(async move {
                tokio::fs::remove_dir(&target)
                    .await
                    .map_err(|e| io_err(&e))?;
                sink.record(Change::new(Op::Delete, rel));
                Ok(())
            })
            .await
        }
        .boxed()
    }

    fn remove_file<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, ()> {
        async move {
            let rel = self.rel(path, true)?;
            let target = self.resolve(&rel, true).await?;
            let sink = self.sink.clone();
            detached(async move {
                tokio::fs::remove_file(&target)
                    .await
                    .map_err(|e| io_err(&e))?;
                sink.record(Change::new(Op::Delete, rel));
                Ok(())
            })
            .await
        }
        .boxed()
    }

    fn rename<'a>(&'a self, from: &'a DavPath, to: &'a DavPath) -> FsFuture<'a, ()> {
        async move {
            let from_rel = self.rel(from, true)?;
            let to_rel = self.rel(to, true)?;
            if from_rel.is_empty() || to_rel.is_empty() {
                return Err(FsError::Forbidden);
            }
            if from_rel == to_rel {
                return Ok(());
            }
            check_new_name(&to_rel)?;
            let source = self.resolve(&from_rel, true).await?;
            let dest = self.resolve(&to_rel, true).await?;
            let sink = self.sink.clone();
            detached(async move {
                tokio::fs::rename(&source, &dest).await.map_err(|e| {
                    // EINVAL: a folder moved into its own subtree, which is the client's
                    // mistake, not a server failure
                    if e.raw_os_error() == Some(libc::EINVAL) {
                        FsError::Forbidden
                    } else {
                        io_err(&e)
                    }
                })?;
                sink.record(Change::with_target(Op::Move, from_rel, to_rel));
                Ok(())
            })
            .await
        }
        .boxed()
    }

    fn copy<'a>(&'a self, from: &'a DavPath, to: &'a DavPath) -> FsFuture<'a, ()> {
        async move {
            let from_rel = self.rel(from, false)?;
            let to_rel = self.rel(to, true)?;
            if to_rel.is_empty() {
                return Err(FsError::Forbidden);
            }
            check_new_name(&to_rel)?;
            let source = self.resolve(&from_rel, false).await?;
            let dest = self.resolve(&to_rel, true).await?;
            let md = tokio::fs::symlink_metadata(&source)
                .await
                .map_err(|e| io_err(&e))?;
            if !md.is_file() {
                return Err(FsError::Forbidden);
            }
            let temp = self.new_temp_path().await?;
            let sink = self.sink.clone();
            let root = self.root.clone();
            detached(async move {
                let (from, staged) = (from_rel.clone(), temp.clone());
                let result = blocking(move || {
                    copy_beneath(&root, &from, &staged, true)?;
                    place(&staged, &dest, false)
                })
                .await;
                if let Err(e) = result {
                    let _ = tokio::fs::remove_file(&temp).await;
                    return Err(io_err(&e));
                }
                sink.record(Change::with_target(Op::Copy, from_rel, to_rel));
                Ok(())
            })
            .await
        }
        .boxed()
    }
}

#[derive(Debug)]
struct ReadFile {
    file: tokio::fs::File,
}

impl DavFile for ReadFile {
    fn metadata(&'_ mut self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        async move {
            let md = self.file.metadata().await.map_err(|e| io_err(&e))?;
            Ok(Box::new(Meta::from(&md)) as Box<dyn DavMetaData>)
        }
        .boxed()
    }

    fn write_buf(&'_ mut self, _buf: Box<dyn Buf + Send>) -> FsFuture<'_, ()> {
        future::ready(Err(FsError::Forbidden)).boxed()
    }

    fn write_bytes(&'_ mut self, _buf: Bytes) -> FsFuture<'_, ()> {
        future::ready(Err(FsError::Forbidden)).boxed()
    }

    fn read_bytes(&'_ mut self, count: usize) -> FsFuture<'_, Bytes> {
        async move {
            let mut buf = vec![0u8; count];
            let n = self.file.read(&mut buf).await.map_err(|e| io_err(&e))?;
            buf.truncate(n);
            Ok(Bytes::from(buf))
        }
        .boxed()
    }

    fn seek(&'_ mut self, pos: SeekFrom) -> FsFuture<'_, u64> {
        async move { self.file.seek(pos).await.map_err(|e| io_err(&e)) }.boxed()
    }

    fn flush(&'_ mut self) -> FsFuture<'_, ()> {
        future::ready(Ok(())).boxed()
    }
}

/// An upload in progress. Data goes to a temp file; `flush` renames it over the target.
/// Dropping it without a successful `flush` deletes the temp file.
struct WriteFile {
    file: Option<tokio::fs::File>,
    temp: PathBuf,
    target: PathBuf,
    rel: String,
    sink: Arc<dyn ChangeSink>,
    max: Option<u64>,
    /// Bytes the client announced (Content-Length or X-Expected-Entity-Length).
    expected: Option<u64>,
    written: u64,
    pos: u64,
    /// Every write goes to the end; seeks are ignored.
    append: bool,
    /// `If-None-Match: *`: never replace a file that appeared since the upload began.
    create_only: bool,
    committed: bool,
}

impl fmt::Debug for WriteFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WriteFile")
            .field("target", &self.target)
            .field("pos", &self.pos)
            .finish()
    }
}

impl WriteFile {
    async fn write_slice(&mut self, data: &[u8]) -> FsResult<()> {
        let end = self.pos + data.len() as u64;
        if self.max.is_some_and(|max| end > max) {
            self.file = None;
            let _ = tokio::fs::remove_file(&self.temp).await;
            return Err(FsError::TooLarge);
        }
        let file = self.file.as_mut().ok_or(FsError::GeneralFailure)?;
        file.write_all(data).await.map_err(|e| io_err(&e))?;
        self.pos = end;
        self.written += data.len() as u64;
        Ok(())
    }
}

impl Drop for WriteFile {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let temp = std::mem::take(&mut self.temp);
        // Removing a file can block on a slow disk: keep it off the runtime's threads.
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn_blocking(move || {
                    let _ = std::fs::remove_file(temp);
                });
            }
            Err(_) => {
                let _ = std::fs::remove_file(temp);
            }
        }
    }
}

impl DavFile for WriteFile {
    fn metadata(&'_ mut self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        async move {
            let file = self.file.as_ref().ok_or(FsError::GeneralFailure)?;
            let md = file.metadata().await.map_err(|e| io_err(&e))?;
            Ok(Box::new(Meta::from(&md)) as Box<dyn DavMetaData>)
        }
        .boxed()
    }

    fn write_buf(&'_ mut self, mut buf: Box<dyn Buf + Send>) -> FsFuture<'_, ()> {
        async move {
            while buf.has_remaining() {
                let n = {
                    let chunk = buf.chunk();
                    self.write_slice(chunk).await?;
                    chunk.len()
                };
                buf.advance(n);
            }
            Ok(())
        }
        .boxed()
    }

    fn write_bytes(&'_ mut self, buf: Bytes) -> FsFuture<'_, ()> {
        async move { self.write_slice(&buf).await }.boxed()
    }

    fn read_bytes(&'_ mut self, _count: usize) -> FsFuture<'_, Bytes> {
        future::ready(Err(FsError::Forbidden)).boxed()
    }

    fn seek(&'_ mut self, pos: SeekFrom) -> FsFuture<'_, u64> {
        async move {
            if self.append {
                // dav-server seeks to offset 0 before an append; writing there would
                // overwrite the start of the file.
                return Ok(self.pos);
            }
            let file = self.file.as_mut().ok_or(FsError::GeneralFailure)?;
            let new = file.seek(pos).await.map_err(|e| io_err(&e))?;
            self.pos = new;
            Ok(new)
        }
        .boxed()
    }

    fn flush(&'_ mut self) -> FsFuture<'_, ()> {
        async move {
            if self.committed {
                return Ok(());
            }
            let mut file = self.file.take().ok_or(FsError::GeneralFailure)?;
            // dav-server checks the length only after flush, so a short upload (a chunked
            // body that ends early) would already have replaced the file. Refuse it here.
            if self.expected.is_some_and(|n| n != self.written) {
                drop(file);
                let _ = tokio::fs::remove_file(&self.temp).await;
                return Err(FsError::GeneralFailure);
            }
            file.flush().await.map_err(|e| io_err(&e))?;
            file.sync_all().await.map_err(|e| io_err(&e))?;
            drop(file);
            let (temp, target, rel) = (self.temp.clone(), self.target.clone(), self.rel.clone());
            let create_only = self.create_only;
            let sink = self.sink.clone();
            detached(async move {
                // The temp file has default permissions. Keep the replaced file's, so an
                // executable script stays executable (git records the mode).
                if let Ok(existing) = tokio::fs::metadata(&target).await
                    && existing.is_file()
                {
                    let _ = tokio::fs::set_permissions(&temp, existing.permissions()).await;
                }
                blocking(move || place(&temp, &target, create_only))
                    .await
                    .map_err(|e| io_err(&e))?;
                sink.record(Change::new(Op::Put, rel));
                Ok(())
            })
            .await?;
            self.committed = true;
            Ok(())
        }
        .boxed()
    }
}
