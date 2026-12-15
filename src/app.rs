//! Wiring: bootstrap the repository, start the committer, the optional pusher, the
//! git-state monitor and the HTTP server, and shut them down in the right order.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::bootstrap::{self, Action, Choice, ResolveError, Terminal};
use crate::brand;
use crate::committer::Committer;
use crate::config::Config;
use crate::disk::DiskGuard;
use crate::notify::email::EmailNotifier;
use crate::notify::{AlertSink, Dispatcher, Event, EventKind, Notifier, Severity};
use crate::pusher::Pusher;
use crate::repo::{self, ForeignState, MaintenanceLimits, Repo};
use crate::server::Server;
use crate::status::Status;

const MONITOR_INTERVAL: Duration = Duration::from_secs(2);
/// How long the background tasks get, together, to stop at shutdown after the final commit.
const TASK_STOP_GRACE: Duration = Duration::from_secs(5);
const DISK_CHECK_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct Options {
    /// The operator's answer to a bootstrap question (`--bootstrap` or the env var).
    pub bootstrap: Option<Choice>,
    /// Notifiers added to those built from the config (used by tests).
    pub extra_notifiers: Vec<Arc<dyn Notifier>>,
}

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    /// The server needs a bootstrap answer and could not ask for one.
    #[error("{0}")]
    NeedsAnswer(String),
    #[error("{0:#}")]
    Other(anyhow::Error),
}

impl AppError {
    pub fn exit_code(&self) -> i32 {
        match self {
            AppError::NeedsAnswer(_) => bootstrap::EXIT_NEEDS_BOOTSTRAP_ANSWER,
            AppError::Other(_) => 1,
        }
    }
}

impl From<anyhow::Error> for AppError {
    fn from(e: anyhow::Error) -> Self {
        AppError::Other(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppExit {
    Clean,
    /// The operator chose `abort` at the bootstrap question.
    Aborted,
}

/// A running server. Call `shutdown` to stop it cleanly.
pub struct App {
    addr: SocketAddr,
    stop: watch::Sender<bool>,
    server: JoinHandle<Result<()>>,
    tasks: Vec<(&'static str, JoinHandle<()>)>,
    committer: Committer,
    dispatcher: Arc<Dispatcher>,
}

impl App {
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn committer(&self) -> &Committer {
        &self.committer
    }

    /// Resolves with the name of a core part that has stopped without being asked to. If the
    /// committer or the pusher died quietly, the server would keep accepting uploads that
    /// never get committed, so the caller should exit and let the container restart.
    /// Never resolves once shutdown has begun.
    pub async fn failure(&self) -> String {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if *self.stop.borrow() {
                std::future::pending::<()>().await;
            }
            let dead = if !self.committer.is_running() {
                Some("committer")
            } else if self.server.is_finished() {
                Some("http server")
            } else {
                self.tasks
                    .iter()
                    .find(|(_, t)| t.is_finished())
                    .map(|(name, _)| *name)
            };
            if let Some(name) = dead {
                // `shutdown` drains the dispatcher, so this goes out before the exit
                self.dispatcher.alert(component_stopped(name));
                return name.to_string();
            }
        }
    }

    /// Kill the HTTP server task, to test that shutdown still makes the final commit.
    #[doc(hidden)]
    pub fn abort_server_for_test(&self) {
        self.server.abort();
    }

    /// Kill a background task, to test that its death is noticed.
    #[doc(hidden)]
    pub fn abort_task_for_test(&self, name: &str) {
        for (task_name, task) in &self.tasks {
            if *task_name == name {
                task.abort();
            }
        }
    }

    /// Stop accepting requests, let in-flight ones finish, make a final commit, and
    /// deliver any queued alerts.
    pub async fn shutdown(self) -> Result<()> {
        let _ = self.stop.send(true);
        // Whatever became of the server, the final commit and the alert drain still run.
        let failed = match self.server.await {
            Ok(Ok(())) => false,
            Ok(Err(e)) => {
                error!(error = %format!("{e:#}"), "the http server stopped with an error");
                true
            }
            Err(e) => {
                error!(error = %e, "the http server task failed");
                e.is_panic()
            }
        };
        if failed {
            // the rate limit keeps this to one alert if `failure` already raised it
            self.dispatcher.alert(component_stopped("http server"));
        }
        // Make the final commit before waiting on anything that can be slow: a push stuck on
        // an unresponsive remote must not delay it, or cost us the chance to make it.
        let committed = self.committer.shutdown().await;
        stop_tasks(self.tasks, TASK_STOP_GRACE).await;
        self.dispatcher.drain().await;
        committed.map_err(|e| anyhow!("final commit failed: {e}"))
    }
}

fn component_stopped(name: &str) -> Event {
    Event::new(
        EventKind::ComponentStopped,
        Severity::Error,
        format!("the {name} stopped unexpectedly"),
        format!(
            "{} is exiting so that it can be restarted (by Docker's restart policy or your service manager). The log says why.",
            brand::NAME
        ),
    )
}

/// Wait for the tasks to stop, all against one deadline (the container's stop timeout is
/// shared by every step of the shutdown), and abandon those still running then.
async fn stop_tasks(tasks: Vec<(&'static str, JoinHandle<()>)>, grace: Duration) {
    let deadline = tokio::time::Instant::now() + grace;
    let waits = tasks.into_iter().map(|(name, mut task)| async move {
        if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
            warn!(
                task = name,
                "a background task did not stop in time and was abandoned"
            );
            task.abort();
        }
    });
    futures_util::future::join_all(waits).await;
}

async fn stopped(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}

/// Set everything up and start serving. `Ok(None)` means the operator chose `abort`.
pub async fn start(
    cfg: Config,
    options: Options,
    terminal: Option<&mut Terminal<'_>>,
) -> Result<Option<App>, AppError> {
    let Some(repo) = prepare_repository(&cfg, options.bootstrap, terminal)? else {
        return Ok(None);
    };
    let dispatcher = start_dispatcher(&cfg, options.extra_notifiers)?;
    let alerts: Arc<dyn AlertSink> = dispatcher.clone();
    let status = Arc::new(Status::new());
    check_branch(&cfg, &repo, &*alerts, &dispatcher).await?;

    // /healthz shows when the last commit was made, also across a restart
    match repo.head_commit_time() {
        Ok(Some(at)) => status.set_last_commit(at),
        Ok(None) => {}
        Err(e) => warn!(error = %format!("{e:#}"), "could not read the time of the last commit"),
    }

    let committer = Committer::spawn(
        repo.clone(),
        cfg.commit.clone(),
        status.clone(),
        alerts.clone(),
    );
    // Changes left on disk by a crash. The committer retries this like any other commit
    // (and after a person's rebase or merge has finished) until it succeeds.
    if let Err(e) = committer.commit_all("at startup").await {
        warn!(error = %e, "could not commit the changes found at startup yet; retrying");
    }
    // Bind first: if the port is taken, nothing else (a push, a repack) may have started.
    let server = Server::bind(&cfg, repo.clone(), committer.clone(), status.clone()).await?;
    let (stop, stop_rx) = watch::channel(false);
    let tasks = spawn_tasks(
        &cfg,
        &repo,
        &committer,
        &status,
        &alerts,
        server.disk(),
        &stop_rx,
    );
    let addr = server.local_addr();
    info!(%addr, "{} is serving", brand::NAME);
    let server = tokio::spawn(server.serve(stopped(stop_rx)));

    Ok(Some(App {
        addr,
        stop,
        server,
        tasks,
        committer,
        dispatcher,
    }))
}

/// Find out what is in the repository's folder, settle with the operator what to do about
/// it, and make the repository ready for commits. `None` means the operator chose `abort`.
fn prepare_repository(
    cfg: &Config,
    answer: Option<Choice>,
    terminal: Option<&mut Terminal<'_>>,
) -> Result<Option<Repo>, AppError> {
    repo::isolate_from_user_git_config();

    let situation = bootstrap::inspect(cfg)?;
    let action = bootstrap::resolve(situation, answer, terminal).map_err(|e| match e {
        ResolveError::NeedsAnswer(message) => AppError::NeedsAnswer(message),
        ResolveError::Other(e) => AppError::Other(e),
    })?;
    if action == Action::Abort {
        return Ok(None);
    }
    let repo = bootstrap::apply(cfg, action)?;
    // Only now, before anything commits, can a lock this server left when it was killed
    // be told apart from a person's; a person's lock is never removed.
    repo.remove_own_stale_index_lock();
    repo.apply_config(&cfg.git)?;
    Ok(Some(repo))
}

/// The notifiers from the config and from the options, behind one rate-limited queue.
fn start_dispatcher(
    cfg: &Config,
    mut notifiers: Vec<Arc<dyn Notifier>>,
) -> Result<Arc<Dispatcher>, AppError> {
    for email in &cfg.notify.email {
        notifiers.push(Arc::new(EmailNotifier::new(email)?));
    }
    Ok(Arc::new(Dispatcher::spawn(
        notifiers,
        cfg.notify.rate_limit,
    )))
}

/// Commits go to the branch HEAD points at, so it must be the right one: the pushed
/// branch with [push], and without it whatever branch HEAD is on now. A detached HEAD is
/// refused in both cases, because nothing would keep the commits made on it.
async fn check_branch(
    cfg: &Config,
    repo: &Repo,
    alerts: &dyn AlertSink,
    dispatcher: &Dispatcher,
) -> Result<(), AppError> {
    let head = repo.head_branch()?;
    let problem = match (&cfg.push, &head) {
        (Some(push), _) if head.as_deref() != Some(push.branch.as_str()) => Some(format!(
            "HEAD is on {} but [push].branch is {}; refusing to start so commits do not land on the wrong branch",
            head.as_deref().unwrap_or("(detached)"),
            push.branch
        )),
        (None, None) => Some(
            "HEAD is detached (not on a branch); refusing to start so commits are not made where no branch keeps them. Switch to a branch (git switch <branch>) and start again"
                .to_string(),
        ),
        _ => None,
    };
    if let Some(message) = problem {
        alerts.alert(Event::new(
            EventKind::RepoBadState,
            Severity::Error,
            "repository is on the wrong branch",
            message.clone(),
        ));
        dispatcher.drain().await;
        return Err(AppError::Other(anyhow!(message)));
    }
    // From here on, HEAD moving to another branch or commit pauses commits, pushes and
    // writes, like a rebase does.
    if let Some(branch) = &head {
        repo.require_head_on(branch);
    }
    Ok(())
}

/// The background tasks that run beside the server, by the name used in alerts.
fn spawn_tasks(
    cfg: &Config,
    repo: &Repo,
    committer: &Committer,
    status: &Arc<Status>,
    alerts: &Arc<dyn AlertSink>,
    disk: Arc<DiskGuard>,
    stop_rx: &watch::Receiver<bool>,
) -> Vec<(&'static str, JoinHandle<()>)> {
    let mut tasks = Vec::new();
    if let Some(push) = cfg.push.clone() {
        let pusher = Pusher::new(
            repo.clone(),
            push,
            committer.clone(),
            alerts.clone(),
            status.clone(),
        );
        tasks.push(("pusher", tokio::spawn(pusher.run(stopped(stop_rx.clone())))));
    }
    if cfg.maintenance.enabled {
        tasks.push((
            "maintenance",
            tokio::spawn(maintain_repository(
                repo.clone(),
                cfg.maintenance.clone(),
                alerts.clone(),
                stop_rx.clone(),
            )),
        ));
    }
    tasks.push((
        "git state monitor",
        tokio::spawn(monitor_git_state(
            repo.clone(),
            committer.clone(),
            status.clone(),
            alerts.clone(),
            stop_rx.clone(),
        )),
    ));
    tasks.push((
        "disk size refresh",
        tokio::spawn(disk.clone().run_refresh(stopped(stop_rx.clone()))),
    ));
    tasks.push((
        "disk monitor",
        tokio::spawn(monitor_disk(
            disk,
            status.clone(),
            alerts.clone(),
            stop_rx.clone(),
        )),
    ));
    tasks
}

/// Start, wait for `shutdown`, then stop cleanly.
pub async fn run(
    cfg: Config,
    options: Options,
    terminal: Option<&mut Terminal<'_>>,
    shutdown: impl Future<Output = ()>,
) -> Result<AppExit, AppError> {
    let Some(app) = start(cfg, options, terminal).await? else {
        return Ok(AppExit::Aborted);
    };
    tokio::select! {
        _ = shutdown => {}
        who = app.failure() => {
            error!(component = %who, "a core component stopped unexpectedly; exiting so it can be restarted");
            let _ = app.shutdown().await;
            return Err(AppError::Other(anyhow!("{who} stopped unexpectedly")));
        }
    }
    info!("shutting down");
    app.shutdown().await?;
    Ok(AppExit::Clean)
}

/// Watch for a person leaving rebase/merge state or an index.lock in `.git`.
async fn monitor_git_state(
    repo: Repo,
    committer: Committer,
    status: Arc<Status>,
    alerts: Arc<dyn AlertSink>,
    stop: watch::Receiver<bool>,
) {
    let mut held = false;
    let mut ticker = tokio::time::interval(MONITOR_INTERVAL);
    let stopped = stopped(stop);
    tokio::pin!(stopped);
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                // a few file-system calls; off the runtime threads that serve requests
                let target = repo.clone();
                let Ok(now) = tokio::task::spawn_blocking(move || target.foreign_state()).await
                else {
                    continue;
                };
                status.set_foreign_state(now);
                match level_change(&mut held, now != ForeignState::None) {
                    Level::Started => info!(state = ?now, "a person has git state in the repository"),
                    Level::Cleared => {
                        info!("the repository is free again");
                        alerts.alert(Event::new(
                            EventKind::Recovered(Box::new(EventKind::ForeignGitState)),
                            Severity::Recovered,
                            "the repository is free again",
                            "Commits, pushes and writes over WebDAV have resumed.",
                        ));
                        // Changes written while it lasted, or left by a crash that also left
                        // the lock, were skipped by the startup check and by the committer.
                        committer.request_commit_all("after the repository was freed");
                    }
                    Level::Ongoing | Level::Fine => {}
                }
                if held {
                    // every tick: the rate limit makes it one alert and a reminder per period
                    alerts.alert(foreign_state_alert(now, repo.required_branch()));
                }
            }
            _ = &mut stopped => break,
        }
    }
}

fn foreign_state_alert(state: ForeignState, branch: Option<&str>) -> Event {
    const WHILE: &str =
        "While it lasts, commits and pushes are skipped and changes over WebDAV return 503.";
    match (state, branch) {
        (ForeignState::WrongBranch, Some(branch)) => Event::new(
            EventKind::ForeignGitState,
            Severity::Warning,
            format!("HEAD is no longer on {branch}"),
            format!(
                "Someone switched the repository to another branch or commit. {WHILE} It clears when HEAD is back on {branch} (git switch {branch})."
            ),
        ),
        _ => Event::new(
            EventKind::ForeignGitState,
            Severity::Warning,
            "a person has rebase or merge state in the repository",
            format!(
                "{WHILE} It clears when the rebase or merge is finished or aborted. If nothing is running, a crashed git command may have left a stale .git/index.lock or rebase directory; remove it."
            ),
        ),
    }
}

/// How a condition a monitor watches has changed since its last check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Fine,
    Started,
    Ongoing,
    Cleared,
}

/// Record whether a problem is present now and say how that changed. Monitors raise their
/// alert on every check while the problem lasts, not only when it starts: the dispatcher's
/// rate limit turns that into one alert and a reminder per period, and an alert held back
/// because the problem came back soon after its recovery is sent once the hold-back ends.
fn level_change(held: &mut bool, now: bool) -> Level {
    let change = match (*held, now) {
        (false, false) => Level::Fine,
        (false, true) => Level::Started,
        (true, true) => Level::Ongoing,
        (true, false) => Level::Cleared,
    };
    *held = now;
    change
}

/// Alert when the disk gets too full for new data, and again when it recovers.
async fn monitor_disk(
    disk: Arc<DiskGuard>,
    status: Arc<Status>,
    alerts: Arc<dyn AlertSink>,
    stop: watch::Receiver<bool>,
) {
    let mut low = false;
    let mut ticker = tokio::time::interval(DISK_CHECK_INTERVAL);
    let stopped = stopped(stop);
    tokio::pin!(stopped);
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                // statvfs, and a size that may need a tree walk: off the runtime threads
                let target = disk.clone();
                let Ok(problem) = tokio::task::spawn_blocking(move || target.check().err()).await
                else {
                    continue;
                };
                status.set_disk_low(problem.is_some());
                match level_change(&mut low, problem.is_some()) {
                    Level::Started => {
                        if let Some(problem) = &problem {
                            warn!(%problem, "writes that add data are being refused");
                        }
                    }
                    Level::Cleared => {
                        info!("there is room for new data again");
                        alerts.alert(Event::new(
                            EventKind::Recovered(Box::new(EventKind::DiskLow)),
                            Severity::Recovered,
                            "there is room for new data again",
                            "Writes have resumed.",
                        ));
                    }
                    Level::Ongoing | Level::Fine => {}
                }
                if let Some(problem) = problem {
                    alerts.alert(Event::new(
                        EventKind::DiskLow,
                        Severity::Error,
                        "the disk is too full for new data",
                        format!(
                            "{problem}.\nWrites that add data return 507 until this clears; reads and deletes still work. Free some space or raise the limit."
                        ),
                    ));
                }
            }
            _ = &mut stopped => break,
        }
    }
}

/// Pack loose objects now and then, since libgit2 cannot run `git gc`.
async fn maintain_repository(
    repo: Repo,
    cfg: crate::config::MaintenanceConfig,
    alerts: Arc<dyn AlertSink>,
    stop: watch::Receiver<bool>,
) {
    let limits = MaintenanceLimits {
        loose_objects: cfg.loose_object_limit,
        packs: cfg.pack_limit,
    };
    let stopped = stopped(stop);
    tokio::pin!(stopped);
    // first look soon after start, then every interval
    let mut wait = cfg.interval.min(Duration::from_secs(60));
    let mut failing = false;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = &mut stopped => break,
        }
        wait = cfg.interval;
        let target = repo.clone();
        let outcome = tokio::task::spawn_blocking(move || target.maintain_isolated(&limits)).await;
        match outcome {
            Ok(Ok(_)) => {
                if failing {
                    failing = false;
                    alerts.alert(Event::new(
                        EventKind::Recovered(Box::new(EventKind::MaintenanceFailed)),
                        Severity::Recovered,
                        "repository maintenance works again",
                        "The last repack succeeded.",
                    ));
                }
            }
            Ok(Err(e)) => {
                warn!(error = %format!("{e:#}"), "repository maintenance failed");
                failing = true;
                alerts.alert(Event::new(
                    EventKind::MaintenanceFailed,
                    Severity::Warning,
                    "repository maintenance failed",
                    format!(
                        "{e:#}\n\nNothing was deleted: a repack removes old files only after the new pack is verified. Commits and pushes are unaffected."
                    ),
                ));
            }
            Err(e) => warn!(error = %e, "maintenance task failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tasks share one deadline: two that never stop cost the grace period once, not
    /// once each.
    #[tokio::test(start_paused = true)]
    async fn tasks_that_do_not_stop_share_one_deadline() {
        let stuck = || tokio::spawn(std::future::pending::<()>());
        let quick = tokio::spawn(async {});
        let started = tokio::time::Instant::now();
        stop_tasks(
            vec![("a", stuck()), ("b", quick), ("c", stuck())],
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(started.elapsed(), Duration::from_secs(5));
    }

    /// The monitors raise their alert on every check while a problem lasts, so the
    /// dispatcher can send reminders and a re-raised alert after a recovery is not lost.
    #[test]
    fn a_problem_is_reported_on_every_check_while_it_lasts() {
        let mut held = false;
        let seen: Vec<(Level, bool)> = [false, true, true, true, false, false, true]
            .into_iter()
            .map(|now| (level_change(&mut held, now), held))
            .collect();
        assert_eq!(
            seen,
            vec![
                (Level::Fine, false),
                (Level::Started, true),
                (Level::Ongoing, true),
                (Level::Ongoing, true),
                (Level::Cleared, false),
                (Level::Fine, false),
                (Level::Started, true),
            ]
        );
    }
}
