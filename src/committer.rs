//! The commit scheduler: one actor that owns the pending change set and decides
//! when to commit it, according to the configured policy. Changes that arrive while
//! a commit runs queue up and go into the next one (group commit).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use git2::Signature;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tracing::{error, info, warn};

use crate::change::{Change, ChangeSink, Op};
use crate::config::{CommitConfig, CommitMode};
use crate::notify::{AlertSink, Event, EventKind, Severity};
use crate::repo::{CommitOutcome, ForeignState, ForeignStateError, Repo};
use crate::status::Status;

const BODY_LINE_LIMIT: usize = 50;
/// How long to wait before retrying paths whose commit failed.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(5);
/// How long to wait before trying the whole working tree again when some of its files could
/// not be committed. Longer than for recorded changes: it walks the whole tree under the
/// repository lock, and what it trips over is usually a file only a person can fix (its
/// owner or permissions), which retrying sooner does not help.
const RETRY_WHOLE_TREE: Duration = Duration::from_secs(60);
/// How long to wait before retrying while a person has rebase/merge state in `.git`.
const RETRY_AFTER_FOREIGN: Duration = Duration::from_secs(1);
/// How long to wait before looking again at a path that kept changing while being staged.
const RETRY_AFTER_CHANGING: Duration = Duration::from_millis(200);
/// How many failed paths an alert lists.
const ALERT_PATH_LIMIT: usize = 20;

#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct CommitError(pub String);

type Waiter = oneshot::Sender<Result<(), CommitError>>;

enum Msg {
    /// The change, its id, and when it was recorded (not when the actor got to it).
    Change(Change, u64, Instant),
    /// Wait for these changes.
    Flush(Wait, Waiter),
    /// Commit everything in the working tree, not only the recorded paths. `String` says
    /// what prompted it ("at startup", ...), for the commit message and the log.
    CommitAll(String, Option<Waiter>),
    Shutdown(Waiter),
}

/// Which changes a flush waits for.
enum Wait {
    /// The ones with these ids.
    Changes(Vec<u64>),
    /// Every change recorded so far.
    Everything,
}

/// Handle to the commit actor. Cheap to clone.
#[derive(Clone)]
pub struct Committer {
    tx: mpsc::UnboundedSender<Msg>,
    /// Ids are given out here, by whoever records, so a caller knows its changes' ids
    /// without waiting for the actor.
    next_id: Arc<AtomicU64>,
}

impl Committer {
    pub fn spawn(
        repo: Repo,
        cfg: CommitConfig,
        status: Arc<Status>,
        alerts: Arc<dyn AlertSink>,
    ) -> Committer {
        let (tx, rx) = mpsc::unbounded_channel();
        let now = Instant::now();
        let actor = Actor {
            next_tick: now + cfg.interval,
            repo,
            cfg,
            status,
            alerts,
            rx,
            pending: Vec::new(),
            failed: BTreeMap::new(),
            retry_failed_at: None,
            changing: BTreeSet::new(),
            first_at: None,
            last_at: None,
            blocked: None,
            deferred_for: None,
            failing: false,
            whole_tree: None,
            waiters: Vec::new(),
        };
        tokio::spawn(actor.run());
        Committer {
            tx,
            next_id: Arc::new(AtomicU64::new(0)),
        }
    }

    /// False once the actor has stopped, whether it was told to or died.
    pub fn is_running(&self) -> bool {
        !self.tx.is_closed()
    }

    /// Report a mutation. Never blocks and never fails the caller. Returns the change's id.
    pub fn record(&self, change: Change) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if self
            .tx
            .send(Msg::Change(change, id, Instant::now()))
            .is_err()
        {
            error!("committer has stopped; change was not recorded");
        }
        id
    }

    /// A sink for the changes of one request, which can then wait for exactly those.
    pub fn scope(&self) -> Scope {
        Scope {
            committer: self.clone(),
            ids: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Commit everything recorded so far now, and wait for the result. It is an error if
    /// any of it could not be committed. For callers that do not own particular changes,
    /// such as the pusher; a request waits for its own with `Scope::flush`.
    pub async fn flush(&self) -> Result<(), CommitError> {
        self.request(|tx| Msg::Flush(Wait::Everything, tx)).await
    }

    /// Commit everything in the working tree that differs from HEAD, for example changes
    /// left on disk by a crash, and wait for the first attempt. It goes through the same
    /// retries, status and alerts as any other commit: if some of it cannot be committed,
    /// or a person has git state in `.git`, it is tried again until it succeeds. Files it
    /// cannot commit do not hold up recorded changes.
    pub async fn commit_all(&self, when: &str) -> Result<(), CommitError> {
        let when = when.to_string();
        self.request(move |tx| Msg::CommitAll(when, Some(tx))).await
    }

    /// Like `commit_all`, without waiting.
    pub fn request_commit_all(&self, when: &str) {
        if self
            .tx
            .send(Msg::CommitAll(when.to_string(), None))
            .is_err()
        {
            error!("committer has stopped; the working tree was not committed");
        }
    }

    /// Flush, then stop the actor.
    pub async fn shutdown(&self) -> Result<(), CommitError> {
        self.request(Msg::Shutdown).await
    }

    async fn request(&self, make: impl FnOnce(Waiter) -> Msg) -> Result<(), CommitError> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(make(tx))
            .map_err(|_| CommitError("committer has stopped".into()))?;
        rx.await
            .map_err(|_| CommitError("committer has stopped".into()))?
    }
}

impl ChangeSink for Committer {
    fn record(&self, change: Change) {
        Committer::record(self, change);
    }
}

/// The changes one request made. Its `flush` waits for those changes and no others, so
/// a file that keeps failing to commit fails the requests that wrote it, not every request
/// after them.
#[derive(Clone)]
pub struct Scope {
    committer: Committer,
    ids: Arc<Mutex<Vec<u64>>>,
}

impl ChangeSink for Scope {
    fn record(&self, change: Change) {
        let id = self.committer.record(change);
        self.ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(id);
    }
}

impl Scope {
    /// Commit now and wait until every change recorded through this scope has been tried.
    /// It is an error if one of them could not be committed; the change stays on disk and
    /// is retried, and the status and alerts say so. A change another request is still
    /// writing counts as done: that request waits for its own commit.
    pub async fn flush(&self) -> Result<(), CommitError> {
        let ids = self
            .ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        self.committer
            .request(|tx| Msg::Flush(Wait::Changes(ids), tx))
            .await
    }
}

/// A recorded change not committed yet.
struct Pending {
    change: Change,
    /// The ids it was recorded under: more than one when the same change was recorded again
    /// while it was waiting, which keeps the list as long as the number of distinct changes.
    ids: Vec<u64>,
}

/// A request waiting for its changes.
struct FlushWaiter {
    tx: Waiter,
    /// A change is waited for while it is pending; once committed it is gone.
    ids: HashSet<u64>,
}

/// One commit attempt: what is due now.
struct Attempt {
    /// When the attempt was planned; retry timers count from here.
    now: Instant,
    /// The recorded paths to stage.
    paths: BTreeSet<String>,
    /// The recorded changes those paths belong to, for the message.
    changes: Vec<Change>,
    /// Set when the whole tree is committed too, with what prompted it.
    tree_when: Option<String>,
}

/// Why a commit attempt did not produce an outcome.
enum Stopped {
    /// A person's rebase, merge or the like started.
    ForeignState(ForeignState),
    /// The commit failed as a whole.
    Failed(String),
}

/// A request to commit the whole working tree.
struct WholeTree {
    /// What prompted it ("at startup", ...).
    when: String,
    /// Not before this; `None` means now.
    retry_at: Option<Instant>,
    /// What the last attempt could not commit.
    failed: Vec<(String, String)>,
    waiters: Vec<Waiter>,
}

struct Actor {
    repo: Repo,
    cfg: CommitConfig,
    status: Arc<Status>,
    alerts: Arc<dyn AlertSink>,
    rx: mpsc::UnboundedReceiver<Msg>,
    pending: Vec<Pending>,
    /// Recorded paths that failed at their last attempt, with the reason. They are tried
    /// again at `retry_failed_at`, not with every new change.
    failed: BTreeMap<String, String>,
    retry_failed_at: Option<Instant>,
    /// Recorded paths that kept changing while being staged at their last attempt: another
    /// request is writing them and records its own change when done.
    changing: BTreeSet<String>,
    first_at: Option<Instant>,
    last_at: Option<Instant>,
    /// No commit is tried before this, and why.
    blocked: Option<(Instant, Backoff)>,
    /// The person's git state that commits are waiting on, to log only when it changes.
    deferred_for: Option<ForeignState>,
    next_tick: Instant,
    failing: bool,
    whole_tree: Option<WholeTree>,
    waiters: Vec<FlushWaiter>,
}

/// Why the next commit waits.
enum Backoff {
    /// A person has git state in `.git`.
    Foreign,
    /// A path kept changing while it was staged.
    Changing,
}

enum Wake {
    Msg(Msg),
    Closed,
    Timer,
}

/// True if one path is the other or inside it.
fn related(a: &str, b: &str) -> bool {
    let inside = |inner: &str, outer: &str| {
        inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    a == b || inside(a, b) || inside(b, a)
}

impl Actor {
    async fn run(mut self) {
        let mut shutdown: Option<Waiter> = None;
        let mut closed = false;
        loop {
            let wake = match self.deadline() {
                Some(deadline) => tokio::select! {
                    m = self.rx.recv() => m.map_or(Wake::Closed, Wake::Msg),
                    _ = tokio::time::sleep_until(deadline) => Wake::Timer,
                },
                None => self.rx.recv().await.map_or(Wake::Closed, Wake::Msg),
            };
            match wake {
                Wake::Msg(m) => self.absorb(m, &mut shutdown),
                Wake::Closed => closed = true,
                Wake::Timer => {}
            }
            while let Ok(m) = self.rx.try_recv() {
                self.absorb(m, &mut shutdown);
            }
            // A waiter whose own change is known to fail, or who has nothing to wait for,
            // is answered without another attempt.
            self.answer_waiters();

            // Shutdown tries once more whatever the backoff says.
            let force = shutdown.is_some() || closed;
            let due = self.deadline().is_some_and(|d| d <= Instant::now());
            if force || due {
                self.commit_now(force).await;
            }
            if self.cfg.mode == CommitMode::Interval {
                let now = Instant::now();
                while self.next_tick <= now {
                    self.next_tick += self.cfg.interval;
                }
            }

            if let Some(tx) = shutdown.take() {
                let _ = tx.send(self.final_result());
                break;
            }
            if closed {
                break;
            }
        }
    }

    fn final_result(&self) -> Result<(), CommitError> {
        if let Some(tree) = &self.whole_tree {
            // Not recorded changes, so not a failed shutdown: the next start looks again.
            warn!(
                when = %tree.when,
                left = tree.failed.len(),
                "the working tree could not all be committed; the next start tries again"
            );
        }
        if self.pending.is_empty() {
            Ok(())
        } else {
            Err(CommitError(
                "changes could not be committed at shutdown".into(),
            ))
        }
    }

    fn absorb(&mut self, msg: Msg, shutdown: &mut Option<Waiter>) {
        match msg {
            Msg::Change(change, id, at) => {
                self.first_at.get_or_insert(at);
                self.last_at = Some(at);
                for path in change.staged_paths() {
                    // written again, so worth trying again now
                    self.failed.remove(path);
                    self.changing.remove(path);
                }
                // The same change again (a client retrying an upload while commits fail)
                // is kept once, at its latest place, so the list stays bounded by the
                // number of distinct changes and the message still reads in order.
                let mut ids = vec![id];
                if let Some(earlier) = self.pending.iter().position(|p| p.change == change) {
                    ids.extend(self.pending.remove(earlier).ids);
                }
                self.pending.push(Pending { change, ids });
            }
            Msg::Flush(wait, tx) => {
                let ids = match wait {
                    Wait::Changes(ids) => ids.into_iter().collect(),
                    Wait::Everything => self.pending.iter().flat_map(|p| p.ids.clone()).collect(),
                };
                self.waiters.push(FlushWaiter { tx, ids });
            }
            Msg::CommitAll(when, tx) => match &mut self.whole_tree {
                Some(tree) => {
                    tree.when = when;
                    tree.retry_at = None;
                    tree.waiters.extend(tx);
                }
                None => {
                    self.whole_tree = Some(WholeTree {
                        when,
                        retry_at: None,
                        failed: Vec::new(),
                        waiters: tx.into_iter().collect(),
                    });
                }
            },
            Msg::Shutdown(tx) => *shutdown = Some(tx),
        }
    }

    /// True if a recorded change has a path not known to fail.
    fn has_fresh(&self) -> bool {
        self.pending.iter().any(|p| {
            p.change
                .staged_paths()
                .iter()
                .any(|path| !self.failed.contains_key(*path))
        })
    }

    /// When the next non-forced commit is due. `None` means nothing to wait for.
    fn deadline(&self) -> Option<Instant> {
        let now = Instant::now();
        // New changes: as the policy says, or now for someone waiting.
        let policy = match self.cfg.mode {
            _ if !self.waiters.is_empty() => Some(now),
            CommitMode::Interval => Some(self.next_tick),
            _ if !self.has_fresh() => None,
            CommitMode::PerRequest => Some(now),
            CommitMode::Debounce => match (self.first_at, self.last_at) {
                (Some(first), Some(last)) => {
                    Some((last + self.cfg.debounce).min(first + self.cfg.max_wait))
                }
                _ => None,
            },
        };
        // Failed paths and the whole tree: on their own timers.
        let retry = (!self.failed.is_empty()).then(|| self.retry_failed_at.unwrap_or(now));
        let tree = self.whole_tree.as_ref().map(|t| t.retry_at.unwrap_or(now));
        let due = [policy, retry, tree].into_iter().flatten().min();
        let blocked_until = match &self.blocked {
            // Looking for a person's rebase is cheap, so a waiter is answered at once
            // rather than after the next look.
            Some((_, Backoff::Foreign)) if !self.waiters.is_empty() => None,
            Some((until, _)) => Some(*until),
            None => None,
        };
        match (due, blocked_until) {
            (Some(d), Some(b)) => Some(d.max(b)),
            (d, _) => d,
        }
    }

    /// Answer every waiter that can be answered now. A waiter gets an error when one of its
    /// changes failed; it keeps waiting while one of its changes has not been tried yet;
    /// otherwise it gets success. So it is never told success while one of its own changes
    /// is uncommitted, and a path that fails for someone else does not fail it.
    fn answer_waiters(&mut self) {
        let mut keep = Vec::new();
        for waiter in std::mem::take(&mut self.waiters) {
            let mut error = None;
            let mut waiting = false;
            let own = |p: &&Pending| p.ids.iter().any(|id| waiter.ids.contains(id));
            for pending in self.pending.iter().filter(own) {
                for path in pending.change.staged_paths() {
                    match self.failed.get(path) {
                        Some(e) => {
                            error.get_or_insert_with(|| format!("{path}: {e}"));
                        }
                        // being written by another request, which waits for its own commit
                        None if self.changing.contains(path) => {}
                        None => waiting = true,
                    }
                }
            }
            match (error, waiting) {
                (Some(e), _) => {
                    let _ = waiter
                        .tx
                        .send(Err(CommitError(format!("not committed: {e}"))));
                }
                (None, true) => keep.push(waiter),
                (None, false) => {
                    let _ = waiter.tx.send(Ok(()));
                }
            }
        }
        self.waiters = keep;
    }

    fn reply_all_waiters(&mut self, result: &Result<(), CommitError>) {
        for waiter in self.waiters.drain(..) {
            let _ = waiter.tx.send(result.clone());
        }
        if let Some(tree) = &mut self.whole_tree {
            for tx in tree.waiters.drain(..) {
                let _ = tx.send(result.clone());
            }
        }
    }

    /// Commit what is due: the recorded paths, and the whole tree if it was asked for.
    /// `force` ignores the retry timers.
    async fn commit_now(&mut self, force: bool) {
        let Some(attempt) = self.plan_attempt(force) else {
            self.answer_waiters();
            return;
        };
        if !self.clear_of_foreign_state() {
            return;
        }
        match self.run_commit(&attempt).await {
            Ok(outcome) => self.apply_outcome(&attempt, outcome),
            Err(Stopped::ForeignState(state)) => self.defer_for_foreign_state(state),
            Err(Stopped::Failed(message)) => self.attempt_failed(&attempt, message),
        }
    }

    /// What to commit now, or `None` if nothing is due. New changes go in at once; paths
    /// that failed only when their retry is due, so that one file that keeps failing is
    /// not staged again for every write. The whole tree stages every path anyway, so then
    /// all of them are accounted for.
    fn plan_attempt(&self, force: bool) -> Option<Attempt> {
        let now = Instant::now();
        let tree_when = self
            .whole_tree
            .as_ref()
            .filter(|t| force || t.retry_at.is_none_or(|at| at <= now))
            .map(|t| t.when.clone());
        let retry_failed = force || self.retry_failed_at.is_none_or(|at| at <= now);
        let paths: BTreeSet<String> = self
            .pending
            .iter()
            .flat_map(|p| p.change.staged_paths())
            .filter(|path| tree_when.is_some() || retry_failed || !self.failed.contains_key(*path))
            .map(str::to_string)
            .collect();
        if paths.is_empty() && tree_when.is_none() {
            return None;
        }
        let changes = self
            .pending
            .iter()
            .filter(|p| p.change.staged_paths().iter().any(|x| paths.contains(*x)))
            .map(|p| p.change.clone())
            .collect();
        Some(Attempt {
            now,
            paths,
            changes,
            tree_when,
        })
    }

    /// False while a person has a rebase, merge or the like in progress; the commit is
    /// then deferred.
    fn clear_of_foreign_state(&mut self) -> bool {
        let foreign = self.repo.foreign_state();
        self.status.set_foreign_state(foreign);
        if foreign != ForeignState::None {
            self.defer_for_foreign_state(foreign);
            return false;
        }
        if self.deferred_for.take().is_some() {
            info!("the person's git state has cleared; committing again");
        }
        true
    }

    /// Make the commit on a blocking thread.
    async fn run_commit(&self, attempt: &Attempt) -> Result<CommitOutcome, Stopped> {
        let repo = self.repo.clone();
        let (name, email) = (self.cfg.author_name.clone(), self.cfg.author_email.clone());
        let outcome = if let Some(when) = &attempt.tree_when {
            // The whole tree includes every recorded path, so this covers them too.
            let message = self
                .cfg
                .message_template
                .replace("{summary}", &format!("commit changes found {when}"));
            tokio::task::spawn_blocking(move || {
                let sig = Signature::now(&name, &email)?;
                repo.commit_all(&message, &sig)
            })
            .await
        } else {
            let message = render_message(&self.cfg.message_template, &attempt.changes);
            let paths: Vec<String> = attempt.paths.iter().cloned().collect();
            tokio::task::spawn_blocking(move || {
                let sig = Signature::now(&name, &email)?;
                repo.commit_paths(&paths, &message, &sig)
            })
            .await
        };
        match outcome {
            Ok(Ok(outcome)) => Ok(outcome),
            // The repository checks again under its lock, so a rebase that started after
            // the check in `clear_of_foreign_state` is caught there and is not a commit
            // failure.
            Ok(Err(e)) => match e.downcast_ref::<ForeignStateError>() {
                Some(ForeignStateError(state)) => Err(Stopped::ForeignState(*state)),
                None => Err(Stopped::Failed(format!("{e:#}"))),
            },
            Err(e) => Err(Stopped::Failed(format!("commit task failed: {e}"))),
        }
    }

    /// Record what the commit did: log it, sort the paths into committed, failed and still
    /// changing, settle the whole-tree request, and raise or clear alerts.
    fn apply_outcome(&mut self, attempt: &Attempt, outcome: CommitOutcome) {
        if let Some(oid) = outcome.oid {
            let short = &oid.to_string()[..7];
            match &attempt.tree_when {
                Some(when) => info!(oid = %short, "committed changes found {when}"),
                None => info!(oid = %short, "committed {}", log_summary(&attempt.changes)),
            }
            self.status.set_last_commit(SystemTime::now());
        }
        let mut newly_failed = self.sort_paths(&attempt.paths, &outcome);
        self.drop_settled(&attempt.paths);
        if attempt.tree_when.is_some() {
            newly_failed |= self.settle_whole_tree(attempt.now, &outcome);
        }
        // A path that kept changing is being written by another request, which is answered
        // only after its own commit. Look at it again shortly in any case.
        self.blocked = attempt
            .paths
            .iter()
            .any(|path| self.changing.contains(path))
            .then(|| (Instant::now() + RETRY_AFTER_CHANGING, Backoff::Changing));
        if newly_failed {
            self.retry_failed_at = Some(Instant::now() + RETRY_AFTER_FAILURE);
            let problems = self.problems();
            self.report_failure(format!(
                "{} path(s) could not be committed:\n{}",
                problems.len(),
                list_paths(&problems)
            ));
        } else if self.problems().is_empty() {
            self.recovered();
        }
        self.answer_waiters();
    }

    /// Sort each attempted path into committed, failed or still changing. The whole-tree
    /// commit reports what it could not stage by file, which may lie inside a recorded
    /// folder or contain a recorded file. True if a path failed.
    fn sort_paths(&mut self, paths: &BTreeSet<String>, outcome: &CommitOutcome) -> bool {
        let mut newly_failed = false;
        for path in paths {
            if let Some((leaf, e)) = outcome.failed.iter().find(|(f, _)| related(path, f)) {
                let reason = if leaf == path {
                    e.clone()
                } else {
                    format!("{leaf}: {e}")
                };
                self.failed.insert(path.clone(), reason);
                self.changing.remove(path);
                newly_failed = true;
            } else if outcome.changing.iter().any(|c| related(path, c)) {
                self.failed.remove(path);
                self.changing.insert(path.clone());
            } else {
                self.failed.remove(path);
                self.changing.remove(path);
            }
        }
        newly_failed
    }

    /// Forget the recorded changes that were committed. Failed and changing paths stay.
    fn drop_settled(&mut self, attempted: &BTreeSet<String>) {
        let (failed, changing) = (&self.failed, &self.changing);
        self.pending.retain(|p| {
            p.change.staged_paths().iter().any(|path| {
                !attempted.contains(*path) || failed.contains_key(*path) || changing.contains(*path)
            })
        });
        if self.pending.is_empty() {
            self.first_at = None;
            self.last_at = None;
        }
    }

    /// Answer the whole-tree request, and keep it for another try unless the outcome is
    /// complete. True if some file could not be staged.
    fn settle_whole_tree(&mut self, now: Instant, outcome: &CommitOutcome) -> bool {
        let Some(mut tree) = self.whole_tree.take() else {
            return false;
        };
        let result = if outcome.failed.is_empty() {
            Ok(())
        } else {
            Err(CommitError(format!(
                "not committed: {}",
                list_paths(&outcome.failed)
            )))
        };
        for tx in tree.waiters.drain(..) {
            let _ = tx.send(result.clone());
        }
        if !outcome.is_complete() {
            // Changes found by looking, not recorded, so a path that was changing is
            // looked at again too, but not as eagerly as a recorded one.
            let wait = if outcome.failed.is_empty() {
                RETRY_AFTER_FAILURE
            } else {
                RETRY_WHOLE_TREE
            };
            tree.retry_at = Some(now + wait);
            tree.failed = outcome.failed.clone();
            self.whole_tree = Some(tree);
        }
        !outcome.failed.is_empty()
    }

    /// The attempt failed as a whole (no space to write the commit, say): every path in it
    /// failed for the same reason.
    fn attempt_failed(&mut self, attempt: &Attempt, message: String) {
        for path in &attempt.paths {
            self.failed.insert(path.clone(), message.clone());
            self.changing.remove(path);
        }
        self.retry_failed_at = Some(Instant::now() + RETRY_AFTER_FAILURE);
        if attempt.tree_when.is_some()
            && let Some(tree) = &mut self.whole_tree
        {
            for tx in tree.waiters.drain(..) {
                let _ = tx.send(Err(CommitError(message.clone())));
            }
            // not one file's problem, so retried as soon as recorded changes are
            tree.retry_at = Some(Instant::now() + RETRY_AFTER_FAILURE);
            tree.failed = vec![("the working tree".to_string(), message.clone())];
        }
        self.report_failure(message);
        self.answer_waiters();
    }

    /// Everything not committed for a reason that is not a person's git state.
    fn problems(&self) -> Vec<(String, String)> {
        let mut problems: Vec<(String, String)> = self
            .failed
            .iter()
            .map(|(path, e)| (path.clone(), e.clone()))
            .collect();
        if let Some(tree) = &self.whole_tree {
            for (path, e) in &tree.failed {
                if !problems.iter().any(|(p, _)| p == path) {
                    problems.push((path.clone(), e.clone()));
                }
            }
        }
        problems
    }

    fn report_failure(&mut self, message: String) {
        error!(error = %message, "commit failed");
        self.status.set_commit_failing(true);
        self.failing = true;
        // Raised on every failed attempt, not only the first: the dispatcher's rate limit
        // turns that into one alert and a reminder per period, and an alert held back
        // because the problem came back soon after a recovery still goes out later.
        self.alerts.alert(Event::new(
            EventKind::CommitFailed,
            Severity::Error,
            "commit failed",
            format!(
                "Changes are on disk but not committed yet; the server keeps retrying.\n{message}"
            ),
        ));
    }

    fn recovered(&mut self) {
        self.status.set_commit_failing(false);
        if self.failing {
            self.failing = false;
            self.alerts.alert(Event::new(
                EventKind::Recovered(Box::new(EventKind::CommitFailed)),
                Severity::Recovered,
                "commits are working again",
                "The pending changes were committed.",
            ));
        }
    }

    /// A person has git state in `.git`: keep everything pending and look again shortly.
    fn defer_for_foreign_state(&mut self, foreign: ForeignState) {
        self.status.set_foreign_state(foreign);
        // Checked every second while it lasts; logged when it starts or changes.
        if self.deferred_for.replace(foreign) != Some(foreign) {
            warn!(?foreign, "not committing: a person has git state in .git");
        }
        self.blocked = Some((Instant::now() + RETRY_AFTER_FOREIGN, Backoff::Foreign));
        self.reply_all_waiters(&Err(CommitError(
            "a rebase, merge, index.lock or a HEAD moved off the branch blocks commits; they resume when it clears"
                .into(),
        )));
    }
}

/// "path: reason" lines, the first few of them.
fn list_paths(paths: &[(String, String)]) -> String {
    let mut lines: Vec<String> = paths
        .iter()
        .take(ALERT_PATH_LIMIT)
        .map(|(path, e)| format!("{path}: {e}"))
        .collect();
    if paths.len() > ALERT_PATH_LIMIT {
        lines.push(format!("... and {} more", paths.len() - ALERT_PATH_LIMIT));
    }
    lines.join("\n")
}

fn describe(change: &Change) -> String {
    match (&change.to, change.op) {
        (Some(to), op @ (Op::Move | Op::Copy)) => {
            format!("{} {} -> {}", op.word(), change.path, to)
        }
        _ => format!("{} {}", change.op.word(), change.path),
    }
}

/// One change in the words used for a commit summary: "update a.md", "delete b.md".
fn one_line(change: &Change) -> String {
    match change.op {
        Op::Put => format!("update {}", change.path),
        Op::Mkcol => format!("mkdir {}", change.path),
        _ => describe(change),
    }
}

/// What a commit contained, for the log: the change itself, or the first few of several.
fn log_summary(changes: &[Change]) -> String {
    const SHOWN: usize = 5;
    match changes {
        [one] => one_line(one),
        many => {
            let shown: Vec<String> = many.iter().take(SHOWN).map(one_line).collect();
            let more = many.len().saturating_sub(SHOWN);
            let tail = if more > 0 {
                format!(", and {more} more")
            } else {
                String::new()
            };
            format!("{} changes: {}{tail}", many.len(), shown.join("; "))
        }
    }
}

/// Commit message: the template with `{summary}` filled in, then a body listing the
/// changes when there is more than one (truncated after 50 lines).
pub fn render_message(template: &str, changes: &[Change]) -> String {
    let summary = match changes {
        [one] => one_line(one),
        many => format!("{} changes", many.len()),
    };
    let mut message = template.replace("{summary}", &summary);
    if changes.len() > 1 {
        message.push('\n');
        for change in changes.iter().take(BODY_LINE_LIMIT) {
            message.push('\n');
            message.push_str(&describe(change));
        }
        if changes.len() > BODY_LINE_LIMIT {
            message.push_str(&format!(
                "\n... and {} more",
                changes.len() - BODY_LINE_LIMIT
            ));
        }
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change::{Change, Op};

    const T: &str = "davlog: {summary}";

    #[test]
    fn the_log_names_the_changed_file_or_the_first_few() {
        let one = [Change::new(Op::Put, "notes/a.md".to_string())];
        assert_eq!(log_summary(&one), "update notes/a.md");
        let many: Vec<Change> = (0..7)
            .map(|i| Change::new(Op::Put, format!("f{i}.md")))
            .collect();
        assert_eq!(
            log_summary(&many),
            "7 changes: update f0.md; update f1.md; update f2.md; update f3.md; update f4.md, and 2 more"
        );
    }

    #[test]
    fn render_message_single_and_multi() {
        let single = render_message(T, &[Change::new(Op::Put, "notes/a.md")]);
        assert_eq!(single, "davlog: update notes/a.md");

        assert_eq!(
            render_message(T, &[Change::new(Op::Delete, "a")]),
            "davlog: delete a"
        );
        assert_eq!(
            render_message(T, &[Change::new(Op::Mkcol, "d")]),
            "davlog: mkdir d"
        );
        assert_eq!(
            render_message(T, &[Change::with_target(Op::Move, "a", "b")]),
            "davlog: move a -> b"
        );
        assert_eq!(
            render_message(T, &[Change::with_target(Op::Copy, "a", "b")]),
            "davlog: copy a -> b"
        );

        let multi = render_message(
            T,
            &[
                Change::new(Op::Put, "a"),
                Change::new(Op::Delete, "b"),
                Change::with_target(Op::Move, "c", "d"),
            ],
        );
        assert_eq!(multi, "davlog: 3 changes\n\nput a\ndelete b\nmove c -> d");
    }

    #[test]
    fn render_message_truncates_body_after_50_lines() {
        let changes: Vec<Change> = (0..60)
            .map(|i| Change::new(Op::Put, format!("f{i}")))
            .collect();
        let msg = render_message(T, &changes);
        let lines: Vec<&str> = msg.lines().collect();
        assert_eq!(lines[0], "davlog: 60 changes");
        assert_eq!(lines[1], "");
        assert_eq!(lines.len(), 2 + 50 + 1);
        assert_eq!(lines[2], "put f0");
        assert_eq!(*lines.last().unwrap(), "... and 10 more");
    }

    #[test]
    fn template_without_summary_variable_is_used_verbatim() {
        assert_eq!(render_message("sync", &[Change::new(Op::Put, "a")]), "sync");
    }
}
