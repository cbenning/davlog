//! The commit scheduler: one actor that owns the pending change set and decides
//! when to commit it, according to the configured policy. Changes that arrive while
//! a commit runs queue up and go into the next one (group commit).

use std::collections::BTreeSet;
use std::sync::Arc;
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
/// How long to wait before retrying after a failed commit.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(5);
/// How long to wait before retrying while a person has rebase/merge state in `.git`.
const RETRY_AFTER_FOREIGN: Duration = Duration::from_secs(1);
/// How long to wait before looking again at a path that kept changing while being staged.
const RETRY_AFTER_CHANGING: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct CommitError(pub String);

type Waiter = oneshot::Sender<Result<(), CommitError>>;

enum Msg {
    /// The change and when it was recorded (not when the actor got to it).
    Change(Change, Instant),
    Flush(Waiter),
    /// Commit everything in the working tree, not only the recorded paths. `String` says
    /// what prompted it ("at startup", ...), for the commit message and the log.
    CommitAll(String, Option<Waiter>),
    Shutdown(Waiter),
}

/// Handle to the commit actor. Cheap to clone.
#[derive(Clone)]
pub struct Committer {
    tx: mpsc::UnboundedSender<Msg>,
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
            paths: BTreeSet::new(),
            first_at: None,
            last_at: None,
            blocked: None,
            deferred_for: None,
            failing: false,
            commit_all: None,
            waiters: Vec::new(),
        };
        tokio::spawn(actor.run());
        Committer { tx }
    }

    /// False once the actor has stopped, whether it was told to or died.
    pub fn is_running(&self) -> bool {
        !self.tx.is_closed()
    }

    /// Report a mutation. Never blocks and never fails the caller.
    pub fn record(&self, change: Change) {
        if self.tx.send(Msg::Change(change, Instant::now())).is_err() {
            error!("committer has stopped; change was not recorded");
        }
    }

    /// Commit everything recorded so far now, and wait for the result.
    pub async fn flush(&self) -> Result<(), CommitError> {
        self.request(Msg::Flush).await
    }

    /// Commit everything in the working tree that differs from HEAD, for example changes
    /// left on disk by a crash, and wait for the first attempt. It goes through the same
    /// retries, status and alerts as any other commit: if the attempt fails, or a person
    /// has git state in `.git`, it is tried again until it succeeds.
    pub async fn commit_all(&self, when: &str) -> Result<(), CommitError> {
        let when = when.to_string();
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Msg::CommitAll(when, Some(tx)))
            .map_err(|_| CommitError("committer has stopped".into()))?;
        rx.await
            .map_err(|_| CommitError("committer has stopped".into()))?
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

    async fn request(&self, make: fn(Waiter) -> Msg) -> Result<(), CommitError> {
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

struct Actor {
    repo: Repo,
    cfg: CommitConfig,
    status: Arc<Status>,
    alerts: Arc<dyn AlertSink>,
    rx: mpsc::UnboundedReceiver<Msg>,
    pending: Vec<Change>,
    paths: BTreeSet<String>,
    first_at: Option<Instant>,
    last_at: Option<Instant>,
    /// No commit is tried before this, and why.
    blocked: Option<(Instant, Backoff)>,
    /// The person's git state that commits are waiting on, to log only when it changes.
    deferred_for: Option<ForeignState>,
    next_tick: Instant,
    failing: bool,
    /// A pending request to commit the whole working tree, and what prompted it.
    commit_all: Option<String>,
    waiters: Vec<Waiter>,
}

/// Why the next commit waits.
enum Backoff {
    /// The last attempt failed with this error.
    Failure(String),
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
            self.answer_waiters_during_failure_backoff();

            // Shutdown tries once more whatever the backoff says; a waiter waits for it
            // (see `deadline`).
            let force = shutdown.is_some() || closed;
            let due = self.deadline().is_some_and(|d| d <= Instant::now());
            if force || due {
                self.commit_now().await;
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
        if self.pending.is_empty() && self.commit_all.is_none() {
            Ok(())
        } else {
            Err(CommitError(
                "changes could not be committed at shutdown".into(),
            ))
        }
    }

    fn absorb(&mut self, msg: Msg, shutdown: &mut Option<Waiter>) {
        match msg {
            Msg::Change(change, at) => {
                self.first_at.get_or_insert(at);
                self.last_at = Some(at);
                for path in change.staged_paths() {
                    self.paths.insert(path.to_string());
                }
                // The same change again (a client retrying an upload while commits fail)
                // is kept once, at its latest place, so the list stays bounded by the
                // number of distinct changes and the message still reads in order.
                self.pending.retain(|pending| *pending != change);
                self.pending.push(change);
            }
            Msg::Flush(tx) => self.waiters.push(tx),
            Msg::CommitAll(when, tx) => {
                self.commit_all = Some(when);
                self.waiters.extend(tx);
            }
            Msg::Shutdown(tx) => *shutdown = Some(tx),
        }
    }

    /// When the next non-forced commit is due. `None` means nothing to wait for.
    fn deadline(&self) -> Option<Instant> {
        let policy = match self.cfg.mode {
            // Someone waits for a commit, or the whole tree is to be committed: now, but
            // not before the backoff ends.
            _ if !self.waiters.is_empty() || self.commit_all.is_some() => Some(Instant::now()),
            CommitMode::Interval => Some(self.next_tick),
            _ if self.pending.is_empty() => None,
            CommitMode::PerRequest => Some(Instant::now()),
            CommitMode::Debounce => {
                let quiet = self.last_at? + self.cfg.debounce;
                let cap = self.first_at? + self.cfg.max_wait;
                Some(quiet.min(cap))
            }
        };
        let blocked_until = match &self.blocked {
            // Looking for a person's rebase is cheap, so a waiter is answered at once
            // rather than after the next look.
            Some((_, Backoff::Foreign)) if !self.waiters.is_empty() => None,
            Some((until, _)) => Some(*until),
            None => None,
        };
        match (policy, blocked_until) {
            (Some(p), Some(b)) => Some(p.max(b)),
            (p, _) => p,
        }
    }

    /// While commits are failing, a request waiting for its commit gets the last error at
    /// once instead of starting another attempt: in a long outage every request would
    /// re-stage every pending path. Its change stays pending for the retry.
    fn answer_waiters_during_failure_backoff(&mut self) {
        if self.waiters.is_empty() {
            return;
        }
        if let Some((until, Backoff::Failure(message))) = &self.blocked
            && *until > Instant::now()
        {
            let error = CommitError(message.clone());
            self.reply_waiters(Err(error));
        }
    }

    fn reply_waiters(&mut self, result: Result<(), CommitError>) {
        for tx in self.waiters.drain(..) {
            let _ = tx.send(result.clone());
        }
    }

    async fn commit_now(&mut self) {
        if self.pending.is_empty() && self.commit_all.is_none() {
            self.reply_waiters(Ok(()));
            return;
        }

        let foreign = self.repo.foreign_state();
        self.status.set_foreign_state(foreign);
        if foreign != ForeignState::None {
            self.defer_for_foreign_state(foreign);
            return;
        }
        if self.deferred_for.take().is_some() {
            info!("the person's git state has cleared; committing again");
        }

        let repo = self.repo.clone();
        let (name, email) = (self.cfg.author_name.clone(), self.cfg.author_email.clone());
        let outcome = if let Some(when) = &self.commit_all {
            // The whole tree includes every recorded path, so this covers them too.
            let message = self
                .cfg
                .message_template
                .replace("{summary}", &format!("commit changes found {when}"));
            tokio::task::spawn_blocking(move || {
                let sig = Signature::now(&name, &email)?;
                let oid = repo.commit_all(&message, &sig)?;
                Ok(CommitOutcome {
                    oid,
                    ..CommitOutcome::default()
                })
            })
            .await
        } else {
            let message = render_message(&self.cfg.message_template, &self.pending);
            let paths: Vec<String> = self.paths.iter().cloned().collect();
            tokio::task::spawn_blocking(move || {
                let sig = Signature::now(&name, &email)?;
                repo.commit_paths(&paths, &message, &sig)
            })
            .await
        };

        let result = match outcome {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(e)) => {
                // The repository checks again under its lock, so a rebase that started
                // after the check above is caught there and is not a commit failure.
                if let Some(ForeignStateError(state)) = e.downcast_ref::<ForeignStateError>() {
                    self.defer_for_foreign_state(*state);
                    return;
                }
                Err(format!("{e:#}"))
            }
            Err(e) => Err(format!("commit task failed: {e}")),
        };
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(message) => {
                self.on_failure(message);
                return;
            }
        };
        let commit_all = self.commit_all.take();
        if let Some(oid) = outcome.oid {
            let short = &oid.to_string()[..7];
            match &commit_all {
                Some(when) => info!(oid = %short, "committed changes found {when}"),
                None => info!(oid = %short, "committed {}", log_summary(&self.pending)),
            }
            self.status.set_last_commit(SystemTime::now());
        }
        self.keep_only(&outcome);
        if !outcome.failed.is_empty() {
            // The rest was committed, but these paths were not, and nothing will retry them
            // unless they stay pending. A waiter cannot be told apart by path, so every
            // waiter hears about it: answering one whose file was not committed with
            // success is the one thing that must not happen.
            let list: Vec<String> = outcome
                .failed
                .iter()
                .map(|(path, error)| format!("{path}: {error}"))
                .collect();
            self.on_failure(format!(
                "{} path(s) could not be committed:\n{}",
                list.len(),
                list.join("\n")
            ));
            return;
        }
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
        // A path that kept changing is being written by another request, which is answered
        // only after its own commit. Look at it again shortly in any case.
        self.blocked = (!outcome.changing.is_empty())
            .then(|| (Instant::now() + RETRY_AFTER_CHANGING, Backoff::Changing));
        self.reply_waiters(Ok(()));
    }

    /// After a commit, keep pending only what it left out.
    fn keep_only(&mut self, outcome: &CommitOutcome) {
        if outcome.is_complete() {
            self.pending.clear();
            self.paths.clear();
            self.first_at = None;
            self.last_at = None;
            return;
        }
        let left: BTreeSet<String> = outcome
            .changing
            .iter()
            .chain(outcome.failed.iter().map(|(path, _)| path))
            .cloned()
            .collect();
        self.pending
            .retain(|change| change.staged_paths().iter().any(|p| left.contains(*p)));
        self.paths = left;
    }

    fn on_failure(&mut self, message: String) {
        error!(error = %message, "commit failed");
        self.blocked = Some((
            Instant::now() + RETRY_AFTER_FAILURE,
            Backoff::Failure(message.clone()),
        ));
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
                "Changes are on disk but not committed yet; the server retries every {} s.\n{message}",
                RETRY_AFTER_FAILURE.as_secs()
            ),
        ));
        self.reply_waiters(Err(CommitError(message)));
    }
}

impl Actor {
    /// A person has git state in `.git`: keep everything pending and look again shortly.
    fn defer_for_foreign_state(&mut self, foreign: ForeignState) {
        self.status.set_foreign_state(foreign);
        // Checked every second while it lasts; logged when it starts or changes.
        if self.deferred_for.replace(foreign) != Some(foreign) {
            warn!(?foreign, "not committing: a person has git state in .git");
        }
        self.blocked = Some((Instant::now() + RETRY_AFTER_FOREIGN, Backoff::Foreign));
        self.reply_waiters(Err(CommitError(
            "a rebase, merge, index.lock or a HEAD moved off the branch blocks commits; they resume when it clears"
                .into(),
        )));
    }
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
