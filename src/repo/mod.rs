//! Thin wrapper around `git2::Repository`. Every git operation goes through one
//! mutex, so callers never race on the index. Methods are synchronous and block;
//! async callers wrap them in `spawn_blocking`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub mod auth;
mod maintenance;
mod remote;

use anyhow::{Context, Result};

use git2::{ConfigLevel, IndexAddOption, Oid, Repository, RepositoryInitOptions, Signature};
pub use maintenance::{
    MaintenanceLimits, MaintenanceReport, run_maintenance_worker, set_worker_program_for_tests,
};
pub use remote::{Divergence, PushError, PushResult, remote_has_branch};
use tracing::warn;

/// Hand memory that libgit2 has freed back to the operating system. Repacking and pushing
/// run on worker threads whose allocator arenas otherwise keep what they freed, so the
/// process grew a little with every repack and push.
pub fn release_free_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only returns unused heap pages; it is safe to call at any time.
    unsafe {
        libc::malloc_trim(0);
    }
}

use crate::config::GitConfig;

/// Make git behave only as the app config says: ignore the host's system, global,
/// XDG and program-data git config, and set network timeouts. Process-global; must run before any repo is opened.
pub fn isolate_from_user_git_config() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        for level in [
            ConfigLevel::System,
            ConfigLevel::Global,
            ConfigLevel::XDG,
            ConfigLevel::ProgramData,
        ] {
            // SAFETY: called once, before repositories are opened by this process.
            let _ = unsafe { git2::opts::set_search_path(level, "") };
        }
        // libgit2 has no network timeouts by default, so a dead remote would hang a
        // push forever. Connecting gets 30 s; a silent server gets 120 s.
        // SAFETY: as above, set once before any repository is opened.
        unsafe {
            let _ = git2::opts::set_server_connect_timeout_in_milliseconds(30_000);
            let _ = git2::opts::set_server_timeout_in_milliseconds(120_000);
            // libgit2 caches the trees and commits it reads (up to 256 MiB). Every commit
            // reads back the trees it just wrote, and those are never read again, so memory
            // grew by several KB per commit until the container ran out. Turning the cache
            // off for them keeps memory flat and costs no measurable time.
            let _ = git2::opts::set_cache_object_limit(git2::ObjectType::Tree, 0);
            let _ = git2::opts::set_cache_object_limit(git2::ObjectType::Commit, 0);
        }
    });
}

/// libgit2 refuses a repository directory owned by another user. Say how to fix it.
pub fn owner_error(path: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "{} is not owned by the user running {}. Change its owner to that user (in Docker, `chown 10001 <dir>` on the host) or run the server as the directory's owner",
        path.display(),
        crate::brand::NAME
    )
}

/// Git state that the server did not create and must not touch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignState {
    None,
    RebaseOrMerge,
    IndexLock,
    /// HEAD no longer points at the branch the server commits to: a person switched
    /// branches or checked out a commit.
    WrongBranch,
}

/// A commit was not made because a person has git state in `.git`. Nothing was changed;
/// the caller keeps its changes and tries again once the state clears.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a person has git state in .git ({0:?}); not committing")]
pub struct ForeignStateError(pub ForeignState);

/// What `commit_paths` did.
#[derive(Debug, Default)]
pub struct CommitOutcome {
    /// The new commit, or `None` when nothing changed.
    pub oid: Option<Oid>,
    /// Paths that kept changing (or vanishing) while being read: another request is
    /// writing them and records its own change when it finishes. Not committed yet.
    pub changing: Vec<String>,
    /// Paths that could not be staged although nothing was changing them (unreadable,
    /// out of space or file descriptors, an I/O error), with the reason. Not committed.
    pub failed: Vec<(String, String)>,
}

impl CommitOutcome {
    /// True when every path was staged.
    pub fn is_complete(&self) -> bool {
        self.changing.is_empty() && self.failed.is_empty()
    }
}

/// Anything a person leaves half-done: a rebase, a merge, a cherry-pick or revert (and the
/// sequencer that drives multi-commit ones). The server never creates any of these.
const IN_PROGRESS_MARKERS: [&str; 6] = [
    "rebase-merge",
    "rebase-apply",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "sequencer",
];

#[derive(Clone)]
pub struct Repo {
    inner: Arc<Inner>,
}

struct Inner {
    repo: Mutex<Repository>,
    workdir: PathBuf,
    gitdir: PathBuf,
    /// Only one maintenance run at a time.
    maintenance: Mutex<()>,
    /// Counts the server's own index writes, seqlock style: odd while one is in progress.
    /// libgit2 holds `.git/index.lock` for the moment it writes the index, and
    /// `foreign_state` must not take that lock for a person's.
    own_index_writes: AtomicU64,
    /// File in `.git` that exists while the server writes the index (see `write_index`).
    own_index_write_marker: PathBuf,
    /// `refs/heads/<branch>`, once `require_head_on` has been called.
    expected_head: OnceLock<String>,
}

/// The line davlog keeps in `.git/info/attributes`. libgit2 applies the built-in `text`,
/// `eol`, `crlf` and `ident` filters when it stages a file, so a `.gitattributes` uploaded
/// by a client would otherwise change what gets committed (CRLF to LF, `$Id: ...$` to
/// `$Id$`) and the history would no longer hold the bytes that were written. The
/// repository's own `info/attributes` has the highest precedence, so this line wins over
/// any `.gitattributes` in the tree.
///
/// `!` makes each attribute unspecified rather than unset, so what the operator chose in
/// `[git.config]` (`core.autocrlf`, `core.eol`) still applies, as if the tree had no
/// `.gitattributes`. External filter drivers are not run by libgit2 at all; clearing
/// `filter` keeps it that way should that ever change.
const KEEP_BYTES_ATTRIBUTES: &str = "* !text !eol !crlf !ident !filter !working-tree-encoding";

/// Put [`KEEP_BYTES_ATTRIBUTES`] at the top of `.git/info/attributes`, once. Later lines
/// win, so anything a person puts there still takes effect.
fn keep_bytes_as_written(gitdir: &Path) -> Result<()> {
    let info = gitdir.join("info");
    let path = info.join("attributes");
    let current = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    if current
        .lines()
        .any(|line| line.trim() == KEEP_BYTES_ATTRIBUTES)
    {
        return Ok(());
    }
    let text = format!(
        "# Added by {}: a .gitattributes in the tree must not change what is committed.\n{KEEP_BYTES_ATTRIBUTES}\n{current}",
        crate::brand::NAME
    );
    std::fs::create_dir_all(&info).with_context(|| format!("create {}", info.display()))?;
    std::fs::write(&path, text).with_context(|| format!("write {}", path.display()))
}

impl Repo {
    /// Open the repository at `path`, or create one whose unborn HEAD is `branch`.
    /// An existing repository keeps whatever HEAD it has.
    pub fn open_or_init(path: &Path, branch: &str) -> Result<Repo> {
        std::fs::create_dir_all(path).with_context(|| format!("create {}", path.display()))?;
        let repo = match Repository::open(path) {
            Ok(repo) => repo,
            Err(e) if e.code() == git2::ErrorCode::NotFound => {
                let mut opts = RepositoryInitOptions::new();
                opts.initial_head(branch);
                Repository::init_opts(path, &opts).context("init repository")?
            }
            Err(e) if e.code() == git2::ErrorCode::Owner => return Err(owner_error(path)),
            Err(e) => return Err(e).context("open repository"),
        };
        let workdir = repo
            .workdir()
            .context("repository has no working tree")?
            .to_path_buf();
        let gitdir = repo.path().to_path_buf();
        keep_bytes_as_written(&gitdir)?;
        let own_index_write_marker = gitdir.join(format!("{}-index-write", crate::brand::NAME));
        Ok(Repo {
            inner: Arc::new(Inner {
                repo: Mutex::new(repo),
                workdir,
                gitdir,
                maintenance: Mutex::new(()),
                own_index_writes: AtomicU64::new(0),
                own_index_write_marker,
                expected_head: OnceLock::new(),
            }),
        })
    }

    pub fn workdir(&self) -> &Path {
        &self.inner.workdir
    }

    /// From now on HEAD must point at `refs/heads/<branch>`. Anything else, another branch
    /// or a detached HEAD, counts as a person's git state: commits, pushes and writes wait
    /// until HEAD is back. Only the first call has an effect.
    pub fn require_head_on(&self, branch: &str) {
        let _ = self.inner.expected_head.set(format!("refs/heads/{branch}"));
    }

    /// The branch set with `require_head_on`.
    pub fn required_branch(&self) -> Option<&str> {
        self.inner
            .expected_head
            .get()
            .and_then(|r| r.strip_prefix("refs/heads/"))
    }

    /// True if HEAD is not the symbolic ref `require_head_on` asked for. Reads `.git/HEAD`
    /// directly (git replaces it atomically), so it needs neither the mutex nor libgit2.
    fn head_moved(&self) -> bool {
        let Some(expected) = self.inner.expected_head.get() else {
            return false;
        };
        match std::fs::read_to_string(self.inner.gitdir.join("HEAD")) {
            Ok(text) => text.trim_end().strip_prefix("ref: ") != Some(expected.as_str()),
            Err(_) => true,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Repository> {
        self.inner.repo.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Run `f` with the repository while holding the mutex.
    pub fn with_repository<T>(&self, f: impl FnOnce(&Repository) -> T) -> T {
        f(&self.lock())
    }

    /// Write the `[git.config]` entries to the repo-local config. Idempotent.
    pub fn apply_config(&self, cfg: &GitConfig) -> Result<()> {
        let repo = self.lock();
        let mut local = repo.config()?.open_level(ConfigLevel::Local)?;
        for (key, value) in &cfg.config {
            local
                .set_str(key, value)
                .with_context(|| format!("set git config {key}"))?;
        }
        Ok(())
    }

    /// Stage the named paths (files, directories, deletions) and commit what could be
    /// staged. Paths that could not be staged are not committed and are listed in the
    /// outcome, so the caller can keep them and try again; `oid` is `None` when nothing
    /// changed.
    pub fn commit_paths<S: AsRef<str>>(
        &self,
        paths: &[S],
        message: &str,
        author: &Signature<'_>,
    ) -> Result<CommitOutcome> {
        let repo = self.lock();
        self.ensure_no_foreign_state()?;
        let mut index = repo.index()?;
        // The repository caches its index. A person using git in this directory (the
        // repair flow) changes the one on disk, so reload it when it changed (a forced reload
        // costs about 40 ms in a 5,000-file repo) or this commit would build
        // on stale content and record their changes as deletions.
        index.read(false)?;
        let mut outcome = CommitOutcome::default();
        for path in paths {
            stage_entry(
                &repo,
                &mut index,
                &self.inner.workdir,
                path.as_ref(),
                Requested::ByName,
                &mut outcome,
            );
        }
        outcome.oid = self.finish_commit(&repo, &mut index, message, author)?;
        Ok(outcome)
    }

    /// Stage everything in the working tree that differs from HEAD (new, changed and
    /// deleted files; ignored files excluded) and commit what could be staged. Like
    /// `commit_paths`, a path that cannot be staged is listed in the outcome instead of
    /// failing the commit: one unreadable file must not hold up everything else.
    pub fn commit_all(&self, message: &str, author: &Signature<'_>) -> Result<CommitOutcome> {
        let repo = self.lock();
        self.ensure_no_foreign_state()?;
        let mut index = repo.index()?;
        index.read(true)?; // see commit_paths
        let workdir = &self.inner.workdir;
        // Each top-level entry on disk, and each one the index knows (for deletions), is
        // staged on its own, so a failure is narrowed down to the paths it concerns.
        let mut names = std::collections::BTreeSet::new();
        for entry in std::fs::read_dir(workdir).context("list the working tree")? {
            let name = entry.context("list the working tree")?.file_name();
            match name.into_string() {
                Ok(name) if name != ".git" => {
                    names.insert(name);
                }
                Ok(_) => {}
                Err(name) => warn!(?name, "not committing: the name is not valid UTF-8"),
            }
        }
        for entry in index.iter() {
            if let Ok(path) = String::from_utf8(entry.path)
                && let Some(top) = path.split('/').next()
            {
                names.insert(top.to_string());
            }
        }
        let mut outcome = CommitOutcome::default();
        for name in &names {
            stage_entry(
                &repo,
                &mut index,
                workdir,
                name,
                Requested::AsPartOfTree,
                &mut outcome,
            );
        }
        outcome.oid = self.finish_commit(&repo, &mut index, message, author)?;
        Ok(outcome)
    }

    /// Fail with `ForeignStateError` if a person has git state in `.git`. Call with the
    /// repo mutex held, so that the check and the commit after it are one step for every
    /// other caller in this process, and so no index write of our own is in progress: any
    /// `index.lock` seen here belongs to someone else.
    fn ensure_no_foreign_state(&self) -> Result<()> {
        let git = &self.inner.gitdir;
        let state = if markers_present(git) {
            ForeignState::RebaseOrMerge
        } else if self.head_moved() {
            ForeignState::WrongBranch
        } else if git.join("index.lock").exists() {
            ForeignState::IndexLock
        } else {
            return Ok(());
        };
        Err(ForeignStateError(state).into())
    }

    fn finish_commit(
        &self,
        repo: &Repository,
        index: &mut git2::Index,
        message: &str,
        author: &Signature<'_>,
    ) -> Result<Option<Oid>> {
        self.write_index(index)?;
        let tree_id = index.write_tree()?;
        let parent = match repo.head() {
            Ok(head) => Some(head.peel_to_commit()?),
            Err(e) if e.code() == git2::ErrorCode::UnbornBranch => None,
            Err(e) => return Err(e.into()),
        };
        match &parent {
            Some(p) if p.tree_id() == tree_id => return Ok(None),
            None if index.is_empty() => return Ok(None),
            _ => {}
        }
        let tree = repo.find_tree(tree_id)?;
        let parents: Vec<&git2::Commit> = parent.iter().collect();
        let oid = repo.commit(Some("HEAD"), author, author, message, &tree, &parents)?;
        Ok(Some(oid))
    }

    /// Write the index to disk, which is the one moment the server holds `.git/index.lock`.
    /// While it does, `foreign_state` ignores the lock, and a marker file records that the
    /// lock is ours in case the process is killed before libgit2 removes it.
    fn write_index(&self, index: &mut git2::Index) -> Result<()> {
        let marker = &self.inner.own_index_write_marker;
        // Best effort: without the marker the only loss is that a lock left by a crash
        // right now is not recognised as ours at the next start.
        let _ = std::fs::File::create(marker);
        self.inner.own_index_writes.fetch_add(1, Ordering::SeqCst);
        let written = index.write();
        self.inner.own_index_writes.fetch_add(1, Ordering::SeqCst);
        let _ = std::fs::remove_file(marker);
        match written {
            // a person's git command took the lock between our check and this write
            Err(e) if e.code() == git2::ErrorCode::Locked => {
                Err(ForeignStateError(ForeignState::IndexLock).into())
            }
            other => Ok(other?),
        }
    }

    /// True if the working tree or index differs from HEAD (ignored files excluded).
    pub fn is_dirty(&self) -> Result<bool> {
        let repo = self.lock();
        let mut opts = git2::StatusOptions::new();
        opts.include_untracked(true)
            .recurse_untracked_dirs(true)
            .include_ignored(false);
        let statuses = repo.statuses(Some(&mut opts))?;
        Ok(!statuses.is_empty())
    }

    /// Short name of the branch HEAD points at, even if unborn. `None` if detached.
    pub fn head_branch(&self) -> Result<Option<String>> {
        let repo = self.lock();
        let head = repo.find_reference("HEAD")?;
        Ok(head
            .symbolic_target()?
            .and_then(|t| t.strip_prefix("refs/heads/"))
            .map(str::to_string))
    }

    pub fn head_commit_time(&self) -> Result<Option<SystemTime>> {
        let repo = self.lock();
        let commit = match repo.head() {
            Ok(head) => head.peel_to_commit()?,
            Err(e) if e.code() == git2::ErrorCode::UnbornBranch => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let secs = commit.time().seconds().max(0) as u64;
        Ok(Some(UNIX_EPOCH + Duration::from_secs(secs)))
    }

    /// Rebase, merge or index-lock state that a person left in `.git`. Never waits for
    /// the repo mutex: the request path, `/readyz` and the monitors call it often.
    ///
    /// The rebase and merge markers are always checked, because the server never creates
    /// them. An `index.lock` is ignored only while the server is writing the index itself,
    /// which an explicit counter tracks (holding the mutex does not mean that: most of the
    /// time it is held for other work, and a person's lock can exist meanwhile).
    pub fn foreign_state(&self) -> ForeignState {
        let git = &self.inner.gitdir;
        if markers_present(git) {
            return ForeignState::RebaseOrMerge;
        }
        if self.head_moved() {
            return ForeignState::WrongBranch;
        }
        // Read the counter on both sides of the look at the lock. If an own write was in
        // progress at either moment, or one started or ended in between, the lock seen may
        // be ours; the next check, a moment later, sees a person's lock if there is one.
        let before = self.inner.own_index_writes.load(Ordering::SeqCst);
        let locked = git.join("index.lock").exists();
        let after = self.inner.own_index_writes.load(Ordering::SeqCst);
        if locked && before.is_multiple_of(2) && before == after {
            ForeignState::IndexLock
        } else {
            ForeignState::None
        }
    }

    /// Run once at startup, before anything commits. If the server was killed while it was
    /// writing the index, libgit2's `index.lock` is left behind and would block every write
    /// until removed. The marker written around each index write tells such a lock apart
    /// from a person's; a person's lock is never removed, whatever its age, because git
    /// holds it for as long as a commit message editor is open. Returns true if a lock
    /// was removed.
    pub fn remove_own_stale_index_lock(&self) -> bool {
        let git = &self.inner.gitdir;
        let marker = &self.inner.own_index_write_marker;
        let Ok(marker_md) = std::fs::metadata(marker) else {
            return false;
        };
        let lock = git.join("index.lock");
        let ours = match (
            marker_md.modified(),
            std::fs::metadata(&lock).and_then(|m| m.modified()),
        ) {
            // The lock is created just after the marker and written within moments. A
            // lock from well outside that window was made by someone else after the crash.
            (Ok(marked), Ok(locked)) => {
                locked + OWN_LOCK_SLACK >= marked && locked <= marked + OWN_LOCK_WINDOW
            }
            _ => false,
        };
        let removed = ours
            && match std::fs::remove_file(&lock) {
                Ok(()) => {
                    warn!(
                        "removed the .git/index.lock left when the server was stopped mid-commit"
                    );
                    true
                }
                Err(e) => {
                    warn!(error = %e, "could not remove the .git/index.lock left by the server");
                    false
                }
            };
        let _ = std::fs::remove_file(marker);
        removed
    }
}

/// How far before the marker's mtime an own lock's mtime may be (coarse timestamps).
const OWN_LOCK_SLACK: Duration = Duration::from_secs(2);
/// How long after the marker was created libgit2 may still have been writing the lock.
const OWN_LOCK_WINDOW: Duration = Duration::from_secs(60);

fn markers_present(git: &Path) -> bool {
    IN_PROGRESS_MARKERS
        .iter()
        .any(|name| git.join(name).exists())
}

/// Why a path was not staged.
enum Unstaged {
    /// It kept changing while being read.
    Changing(anyhow::Error),
    /// It could not be read or stored although it was not changing.
    Failed(anyhow::Error),
}

/// libgit2's OS-class messages for a file that was shorter than its size when it was
/// looked at (it reads the file to add it, or to hash it while adding a folder).
const SIZE_CHANGED_WHILE_READ: [&str; 2] = [
    "failed to read file into stream",
    "error reading file for hashing",
];

/// Errors libgit2 reports when a file is removed or replaced while it reads it: the file
/// is gone, or it has a different size than when it was looked at. They come from other
/// requests working in the same folder, which is normal under load. Out of space, out of
/// file descriptors, I/O and permission errors are not among them: they do not go away
/// when the other request finishes.
fn is_transient(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        cause.downcast_ref::<git2::Error>().is_some_and(|g| {
            let message = g.message();
            g.code() == git2::ErrorCode::NotFound
                // ENOENT or ENOTDIR deep inside a folder being added: the code is then the
                // caller's generic one, but the message is libgit2's "could not find"
                || (g.class() == git2::ErrorClass::Os
                    && (message.starts_with("could not find '")
                        || message.ends_with(": No such file or directory")
                        || message.ends_with(": Not a directory")))
                || (g.class() == git2::ErrorClass::Filesystem
                    && (message == "file changed before we could read it"
                        || message.starts_with("could not read (expected")))
                // libgit2 appends errno to these; it is stale (or ENOENT) when the size
                // differed, and the real reason when the read itself failed
                || (g.class() == git2::ErrorClass::Os
                    && SIZE_CHANGED_WHILE_READ.iter().any(|prefix| {
                        matches!(
                            message
                                .strip_prefix(prefix)
                                .and_then(|rest| rest.strip_prefix(": ")),
                            Some("" | "No such file or directory")
                        )
                    }))
        }) || cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    })
}

/// What a path looks like on disk, to tell whether it changed while it was being staged.
/// For a directory this covers entries added, removed or renamed directly in it.
#[derive(PartialEq, Eq)]
struct Fingerprint {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Fingerprint {
    /// `None` when the path does not exist.
    fn of(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let md = std::fs::symlink_metadata(path).ok()?;
        Some(Fingerprint {
            dev: md.dev(),
            ino: md.ino(),
            size: md.size(),
            mtime: (md.mtime(), md.mtime_nsec()),
            ctime: (md.ctime(), md.ctime_nsec()),
        })
    }
}

/// Whether a path was named by a request or found while staging the whole tree.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Requested {
    ByName,
    AsPartOfTree,
}

/// Stage one path into `index`, recording in `outcome` what could not be staged. A folder
/// that fails as a whole (one unreadable file in it makes libgit2 give up on all of it) is
/// staged entry by entry instead, so only the paths that really fail are left out.
fn stage_entry(
    repo: &Repository,
    index: &mut git2::Index,
    workdir: &Path,
    rel: &str,
    requested: Requested,
    outcome: &mut CommitOutcome,
) {
    let metadata = std::fs::symlink_metadata(workdir.join(rel));
    let is_dir = metadata.as_ref().is_ok_and(std::fs::Metadata::is_dir);
    if requested == Requested::AsPartOfTree
        && metadata.is_ok()
        && !is_dir
        && index.get_path(Path::new(rel), 0).is_none()
        && repo.is_path_ignored(rel).unwrap_or(false)
    {
        // ignored and not tracked: not part of the tree (and not worth a warning each time)
        return;
    }
    match stage_with_retry(repo, index, workdir, rel) {
        Ok(()) => {}
        Err(Unstaged::Changing(e)) => {
            warn!(path = rel, error = %format!("{e:#}"), "left for the next commit: it kept changing while being staged");
            outcome.changing.push(rel.to_string());
        }
        Err(Unstaged::Failed(e)) => {
            if is_dir && let Ok(entries) = std::fs::read_dir(workdir.join(rel)) {
                let children: Vec<String> = entries
                    .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                    // a nested repository is staged as a whole or not at all
                    .filter(|name| name != ".git")
                    .map(|name| format!("{}/{name}", rel.trim_end_matches('/')))
                    .collect();
                for child in children {
                    stage_entry(
                        repo,
                        index,
                        workdir,
                        &child,
                        Requested::AsPartOfTree,
                        outcome,
                    );
                }
                if let Err(e) = remove_missing_under(index, workdir, rel) {
                    outcome.failed.push((rel.to_string(), format!("{e:#}")));
                }
                return;
            }
            // One unreadable file must not block every other change from being committed,
            // but it is reported, not dropped.
            let error = format!("{e:#}");
            warn!(path = rel, %error, "a path could not be staged");
            outcome.failed.push((rel.to_string(), error));
        }
    }
}

/// Stage a path, trying again a few times if it changes underneath us. The retries do not
/// wait: this runs under the repo mutex, which every commit and request check needs. A path
/// that is still changing is left to the committer, which looks at it again shortly.
fn stage_with_retry(
    repo: &Repository,
    index: &mut git2::Index,
    workdir: &Path,
    rel: &str,
) -> std::result::Result<(), Unstaged> {
    const ATTEMPTS: u32 = 4;
    let full = workdir.join(rel);
    let mut attempt = 1;
    loop {
        let before = Fingerprint::of(&full);
        let Err(e) = stage_path(repo, index, workdir, rel) else {
            return Ok(());
        };
        if !is_transient(&e) && Fingerprint::of(&full) == before {
            return Err(Unstaged::Failed(e));
        }
        if attempt == ATTEMPTS {
            return Err(Unstaged::Changing(e));
        }
        attempt += 1;
    }
}

fn stage_path(repo: &Repository, index: &mut git2::Index, workdir: &Path, rel: &str) -> Result<()> {
    let full = workdir.join(rel);
    match std::fs::symlink_metadata(&full) {
        Ok(md) if md.is_dir() => {
            index.add_all(
                [rel],
                IndexAddOption::DEFAULT | IndexAddOption::DISABLE_PATHSPEC_MATCH,
                None,
            )?;
            remove_missing_under(index, workdir, rel)?;
        }
        Ok(_) => {
            let tracked = index.get_path(Path::new(rel), 0).is_some();
            if !tracked && repo.is_path_ignored(rel)? {
                warn!(
                    path = rel,
                    "not committing: path is ignored by gitignore rules"
                );
            } else {
                index.add_path(Path::new(rel))?;
            }
        }
        // NotADirectory: a folder on the way is now a file (DELETE /a then PUT /a), so the
        // path is gone just the same
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            let _ = index.remove_path(Path::new(rel));
            remove_missing_under(index, workdir, rel)?;
        }
        Err(e) => return Err(e).with_context(|| format!("stat {rel}")),
    }
    Ok(())
}

/// Drop index entries below `dir` whose file no longer exists.
fn remove_missing_under(index: &mut git2::Index, workdir: &Path, dir: &str) -> Result<()> {
    let prefix = format!("{}/", dir.trim_end_matches('/'));
    let gone: Vec<PathBuf> = index
        .iter()
        .filter_map(|e| String::from_utf8(e.path).ok())
        .filter(|p| p.starts_with(&prefix))
        .filter(|p| std::fs::symlink_metadata(workdir.join(p)).is_err())
        .map(PathBuf::from)
        .collect();
    for path in gone {
        index.remove_path(&path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use git2::{ErrorClass, ErrorCode};

    fn err(code: ErrorCode, class: ErrorClass, message: &str) -> anyhow::Error {
        anyhow::Error::from(git2::Error::new(code, class, message)).context("add a.md")
    }

    #[test]
    fn a_file_that_vanished_or_changed_size_while_read_is_transient() {
        for e in [
            err(
                ErrorCode::NotFound,
                ErrorClass::Os,
                "could not find 'a.md' to stat",
            ),
            // the same, reported through `add_all` on a folder
            err(
                ErrorCode::GenericError,
                ErrorClass::Os,
                "could not find '/r/d/f0.md' to open: No such file or directory",
            ),
            err(
                ErrorCode::GenericError,
                ErrorClass::Filesystem,
                "file changed before we could read it",
            ),
            err(
                ErrorCode::GenericError,
                ErrorClass::Filesystem,
                "could not read (expected 10 bytes, read 4)",
            ),
            err(
                ErrorCode::GenericError,
                ErrorClass::Os,
                "failed to read file into stream: ",
            ),
            err(
                ErrorCode::GenericError,
                ErrorClass::Os,
                "failed to read file into stream: No such file or directory",
            ),
            // hashing a file while adding a folder
            err(
                ErrorCode::GenericError,
                ErrorClass::Os,
                "error reading file for hashing: ",
            ),
            anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::NotFound)),
        ] {
            assert!(is_transient(&e), "{e:#}");
        }
    }

    /// These do not go away when another request finishes, so a path that fails with one
    /// must be reported, never quietly left for a next commit that may never come.
    #[test]
    fn resource_io_and_permission_errors_are_not_transient() {
        for e in [
            err(
                ErrorCode::GenericError,
                ErrorClass::Os,
                "could not open 'a.md': Too many open files",
            ),
            err(
                ErrorCode::GenericError,
                ErrorClass::Os,
                "failed to write object: No space left on device",
            ),
            err(
                ErrorCode::GenericError,
                ErrorClass::Os,
                "failed to read file into stream: Input/output error",
            ),
            err(
                ErrorCode::GenericError,
                ErrorClass::Os,
                "error reading file for hashing: Input/output error",
            ),
            err(
                ErrorCode::Locked,
                ErrorClass::Os,
                "failed open - 'a.md' is locked: Permission denied",
            ),
            err(
                ErrorCode::GenericError,
                ErrorClass::Filesystem,
                "could not open directory 'd'",
            ),
            err(
                ErrorCode::GenericError,
                ErrorClass::Filesystem,
                "path too long: 'd/...'",
            ),
            anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
        ] {
            assert!(!is_transient(&e), "{e:#}");
        }
    }
}
