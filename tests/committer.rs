mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use davlog::change::{Change, Op};
use davlog::committer::{Committer, Scope};
use davlog::config::{CommitConfig, CommitMode};
use davlog::notify::EventKind;
use davlog::repo::Repo;
use davlog::status::Status;

struct Fixture {
    dir: tempfile::TempDir,
    repo: Repo,
    sink: Arc<RecordingSink>,
    status: Arc<Status>,
    committer: Committer,
}

fn fixture(mode: CommitMode) -> Fixture {
    let (dir, repo) = temp_repo("main");
    let sink = RecordingSink::new();
    let status = Arc::new(Status::new());
    let cfg = CommitConfig {
        mode,
        ..CommitConfig::default()
    };
    let committer = Committer::spawn(repo.clone(), cfg, status.clone(), sink.clone());
    Fixture {
        dir,
        repo,
        sink,
        status,
        committer,
    }
}

fn put(f: &Fixture, rel: &str) {
    write(f.dir.path(), rel, rel.as_bytes());
    f.committer.record(Change::new(Op::Put, rel));
}

/// Write a file the way a request does: its change is recorded through a scope of its own,
/// which the request then waits on.
fn put_in_scope(f: &Fixture, rel: &str) -> Scope {
    write(f.dir.path(), rel, rel.as_bytes());
    let scope = f.committer.scope();
    davlog::change::ChangeSink::record(&scope, Change::new(Op::Put, rel));
    scope
}

#[tokio::test(start_paused = true)]
async fn per_request_commits_each_change_immediately() {
    let f = fixture(CommitMode::PerRequest);
    put(&f, "a.md");
    wait_until(|| commit_count(&f.repo) == 1).await;
    put(&f, "b.md");
    wait_until(|| commit_count(&f.repo) == 2).await;
    assert_eq!(head_paths(&f.repo), vec!["a.md", "b.md"]);
    assert!(f.status.snapshot().last_commit_unix.is_some());
}

#[tokio::test(start_paused = true)]
async fn per_request_group_commit_coalesces_burst() {
    let f = fixture(CommitMode::PerRequest);
    for i in 0..100 {
        put(&f, &format!("d/f{i:03}.md"));
    }
    wait_until(|| head_paths(&f.repo).len() == 100).await;
    let commits = commit_count(&f.repo);
    assert!(commits < 100, "expected coalescing, got {commits} commits");
}

#[tokio::test(start_paused = true)]
async fn flush_waits_for_commit_and_returns_ok() {
    let f = fixture(CommitMode::Debounce);
    put(&f, "a.md");
    f.committer.flush().await.unwrap();
    assert_eq!(commit_count(&f.repo), 1);
    // nothing pending: flush is a no-op that succeeds
    f.committer.flush().await.unwrap();
    assert_eq!(commit_count(&f.repo), 1);
}

#[tokio::test(start_paused = true)]
async fn flush_returns_err_when_commit_fails() {
    let f = fixture(CommitMode::Debounce);
    put(&f, "a.md");
    set_objects_readonly(f.dir.path(), true);
    let result = f.committer.flush().await;
    set_objects_readonly(f.dir.path(), false);
    assert!(result.is_err());
    assert_eq!(commit_count(&f.repo), 0);
}

#[tokio::test(start_paused = true)]
async fn debounce_waits_for_quiet() {
    let f = fixture(CommitMode::Debounce);
    put(&f, "a.md");
    tokio::time::advance(Duration::from_secs(4)).await;
    settle().await;
    assert_eq!(commit_count(&f.repo), 0);
    tokio::time::advance(Duration::from_secs(1)).await;
    wait_until(|| commit_count(&f.repo) == 1).await;
}

#[tokio::test(start_paused = true)]
async fn debounce_max_wait_caps_continuous_stream() {
    let f = fixture(CommitMode::Debounce);
    for t in 1..=59 {
        put(&f, &format!("f{t}.md"));
        tokio::time::advance(Duration::from_secs(1)).await;
    }
    settle().await;
    assert_eq!(commit_count(&f.repo), 0, "quiet period never elapsed");
    put(&f, "f60.md");
    tokio::time::advance(Duration::from_secs(1)).await;
    wait_until(|| commit_count(&f.repo) >= 1).await;
}

#[tokio::test(start_paused = true)]
async fn interval_commits_only_when_dirty() {
    let f = fixture(CommitMode::Interval);
    tokio::time::advance(Duration::from_secs(300)).await;
    settle().await;
    assert_eq!(commit_count(&f.repo), 0);
    put(&f, "a.md");
    tokio::time::advance(Duration::from_secs(240)).await;
    settle().await;
    assert_eq!(commit_count(&f.repo), 0);
    tokio::time::advance(Duration::from_secs(60)).await;
    wait_until(|| commit_count(&f.repo) == 1).await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_flushes_pending() {
    let f = fixture(CommitMode::Debounce);
    put(&f, "a.md");
    f.committer.shutdown().await.unwrap();
    assert_eq!(commit_count(&f.repo), 1);
}

#[tokio::test(start_paused = true)]
async fn commit_failure_sends_alert_and_keeps_running() {
    let f = fixture(CommitMode::PerRequest);
    set_objects_readonly(f.dir.path(), true);
    put(&f, "a.md");
    wait_until(|| f.sink.count() == 1).await;
    assert_eq!(f.sink.kinds(), vec![EventKind::CommitFailed]);
    assert!(f.status.snapshot().commit_failing);
    set_objects_readonly(f.dir.path(), false);

    // the failed change stays pending and is retried
    tokio::time::advance(Duration::from_secs(6)).await;
    wait_until(|| commit_count(&f.repo) == 1).await;
    put(&f, "b.md");
    wait_until(|| commit_count(&f.repo) == 2).await;
    assert_eq!(head_paths(&f.repo), vec!["a.md", "b.md"]);
    assert!(
        !f.status.snapshot().commit_failing,
        "cleared once commits work again"
    );
    assert_eq!(
        f.sink.kinds(),
        vec![
            EventKind::CommitFailed,
            EventKind::Recovered(Box::new(EventKind::CommitFailed))
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn foreign_state_defers_commit_until_it_clears() {
    let f = fixture(CommitMode::PerRequest);
    let rebase = f.dir.path().join(".git/rebase-merge");
    std::fs::create_dir(&rebase).unwrap();
    put(&f, "a.md");
    settle().await;
    assert_eq!(commit_count(&f.repo), 0);
    assert!(f.status.snapshot().foreign_git_state);
    std::fs::remove_dir(&rebase).unwrap();
    tokio::time::advance(Duration::from_secs(2)).await;
    wait_until(|| commit_count(&f.repo) == 1).await;
    assert!(!f.status.snapshot().foreign_git_state);
}

#[tokio::test(start_paused = true)]
async fn move_stages_both_paths() {
    let f = fixture(CommitMode::PerRequest);
    put(&f, "old.md");
    wait_until(|| commit_count(&f.repo) == 1).await;
    std::fs::rename(f.dir.path().join("old.md"), f.dir.path().join("new.md")).unwrap();
    f.committer
        .record(Change::with_target(Op::Move, "old.md", "new.md"));
    wait_until(|| commit_count(&f.repo) == 2).await;
    assert_eq!(head_paths(&f.repo), vec!["new.md"]);
}

/// The committer's own look at `.git` can pass just before a person starts a rebase. The
/// repository checks again under its lock; that must defer the commit, not count as a
/// commit failure.
#[tokio::test(start_paused = true)]
async fn a_rebase_caught_by_the_check_under_the_repo_lock_defers_without_an_alert() {
    let f = fixture(CommitMode::PerRequest);
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = {
        let repo = f.repo.clone();
        std::thread::spawn(move || {
            repo.with_repository(|_| {
                held_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
        })
    };
    held_rx.recv().unwrap();
    put(&f, "a.md");
    // the committer has looked and is now waiting for the repo mutex
    settle().await;
    let rebase = f.dir.path().join(".git/rebase-merge");
    std::fs::create_dir(&rebase).unwrap();
    release_tx.send(()).unwrap();
    holder.join().unwrap();
    wait_until(|| f.status.snapshot().foreign_git_state).await;
    assert_eq!(commit_count(&f.repo), 0);
    assert!(f.sink.kinds().is_empty(), "{:?}", f.sink.kinds());
    assert!(!f.status.snapshot().commit_failing);

    std::fs::remove_dir(&rebase).unwrap();
    tokio::time::advance(Duration::from_secs(2)).await;
    wait_until(|| commit_count(&f.repo) == 1).await;
    assert!(f.sink.kinds().is_empty(), "{:?}", f.sink.kinds());
}

/// A path that cannot be staged must not be acknowledged as committed just because the
/// other paths in the same commit were. It stays pending, is retried, and is committed once
/// the problem clears.
#[tokio::test(start_paused = true)]
async fn a_path_that_cannot_be_staged_is_not_acknowledged_and_is_committed_later() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture(CommitMode::Debounce);
    put(&f, "good.md");
    put(&f, "bad.md");
    let bad = f.dir.path().join("bad.md");
    std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o000)).unwrap();

    let result = f.committer.flush().await;
    assert!(result.is_err(), "bad.md was not committed: {result:?}");
    assert!(
        result.unwrap_err().0.contains("bad.md"),
        "the error names the path"
    );
    assert_eq!(
        head_paths(&f.repo),
        vec!["good.md"],
        "the rest was committed"
    );
    assert_eq!(f.sink.kinds(), vec![EventKind::CommitFailed]);
    assert!(f.status.snapshot().commit_failing);

    std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o644)).unwrap();
    // retried by itself after the backoff, without a new change to it
    tokio::time::advance(Duration::from_secs(6)).await;
    wait_until(|| head_paths(&f.repo) == vec!["bad.md", "good.md"]).await;
    wait_until(|| !f.status.snapshot().commit_failing).await;
    assert_eq!(
        f.sink.kinds(),
        vec![
            EventKind::CommitFailed,
            EventKind::Recovered(Box::new(EventKind::CommitFailed))
        ]
    );
    f.committer.flush().await.unwrap();
}

/// Every failed attempt raises the alert again, so the dispatcher can send reminders and
/// does not lose an alert it held back.
#[tokio::test(start_paused = true)]
async fn every_failed_attempt_raises_commit_failed_again() {
    let f = fixture(CommitMode::PerRequest);
    set_objects_readonly(f.dir.path(), true);
    put(&f, "a.md");
    wait_until(|| f.sink.count() == 1).await;
    tokio::time::advance(Duration::from_secs(6)).await;
    wait_until(|| f.sink.count() == 2).await;
    set_objects_readonly(f.dir.path(), false);
    assert_eq!(
        f.sink.kinds(),
        vec![EventKind::CommitFailed, EventKind::CommitFailed]
    );
}

/// The case that went unreported: commits fail, recover, then fail again soon after. The
/// second failure is held back by the flap guard, and must still be sent once it passes.
#[tokio::test(start_paused = true)]
async fn a_commit_failure_soon_after_a_recovery_is_reported_once_the_guard_passes() {
    use davlog::notify::{Dispatcher, FLAP_GUARD};
    let (dir, repo) = temp_repo("main");
    let notifier = RecordingNotifier::new();
    let dispatcher = Arc::new(Dispatcher::spawn(
        vec![notifier.clone()],
        Duration::from_secs(24 * 3600),
    ));
    let committer = Committer::spawn(
        repo.clone(),
        CommitConfig::default(),
        Arc::new(Status::new()),
        dispatcher.clone(),
    );
    let put = |rel: &str| {
        write(dir.path(), rel, rel.as_bytes());
        committer.record(Change::new(Op::Put, rel));
    };
    let delivered = |kind: EventKind| notifier.kinds().iter().filter(|k| **k == kind).count();

    set_objects_readonly(dir.path(), true);
    put("a.md");
    wait_until(|| delivered(EventKind::CommitFailed) == 1).await;
    set_objects_readonly(dir.path(), false);
    tokio::time::advance(Duration::from_secs(6)).await;
    let recovered = EventKind::Recovered(Box::new(EventKind::CommitFailed));
    wait_until(|| delivered(recovered.clone()) == 1).await;

    // fails again a minute later and stays broken
    tokio::time::advance(Duration::from_secs(60)).await;
    set_objects_readonly(dir.path(), true);
    put("b.md");
    let mut waited = Duration::ZERO;
    while waited < FLAP_GUARD + Duration::from_secs(60) {
        tokio::time::advance(Duration::from_secs(60)).await;
        settle().await;
        waited += Duration::from_secs(60);
    }
    dispatcher.drain().await;
    set_objects_readonly(dir.path(), false);
    assert_eq!(
        delivered(EventKind::CommitFailed),
        2,
        "{:?}",
        notifier.kinds()
    );
}

/// Changes left on disk (by a crash, or by a person) go through the committer, so a
/// failure is retried, shows in the status and alerts, and its recovery is reported.
#[tokio::test(start_paused = true)]
async fn a_failed_commit_of_the_whole_tree_is_retried_and_recovers() {
    let f = fixture(CommitMode::PerRequest);
    // on disk, never recorded as a change
    write(f.dir.path(), "left-behind.md", b"x");
    set_objects_readonly(f.dir.path(), true);
    assert!(f.committer.commit_all("at startup").await.is_err());
    assert_eq!(f.sink.kinds(), vec![EventKind::CommitFailed]);
    assert!(f.status.snapshot().commit_failing);
    set_objects_readonly(f.dir.path(), false);

    // what the whole tree could not commit is retried on a slower timer
    tokio::time::advance(Duration::from_secs(61)).await;
    wait_until(|| head_paths(&f.repo) == vec!["left-behind.md"]).await;
    wait_until(|| !f.status.snapshot().commit_failing).await;
    assert!(f.status.snapshot().last_commit_unix.is_some());
    assert_eq!(
        f.sink.kinds(),
        vec![
            EventKind::CommitFailed,
            EventKind::Recovered(Box::new(EventKind::CommitFailed))
        ]
    );
    let message = f.repo.with_repository(|r| {
        r.head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .message()
            .unwrap()
            .to_string()
    });
    assert_eq!(message, "davlog: commit changes found at startup");
}

#[tokio::test(start_paused = true)]
async fn the_whole_tree_is_committed_once_a_persons_rebase_ends() {
    let f = fixture(CommitMode::PerRequest);
    write(f.dir.path(), "left-behind.md", b"x");
    let rebase = f.dir.path().join(".git/rebase-merge");
    std::fs::create_dir(&rebase).unwrap();
    assert!(f.committer.commit_all("at startup").await.is_err());
    tokio::time::advance(Duration::from_secs(3)).await;
    settle().await;
    assert_eq!(commit_count(&f.repo), 0);
    std::fs::remove_dir(&rebase).unwrap();
    tokio::time::advance(Duration::from_secs(2)).await;
    wait_until(|| head_paths(&f.repo) == vec!["left-behind.md"]).await;
    assert!(f.sink.kinds().is_empty(), "{:?}", f.sink.kinds());
}

fn head_message(repo: &Repo) -> String {
    repo.with_repository(|r| {
        r.head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .message()
            .unwrap()
            .to_string()
    })
}

/// While commits fail for every path (here: the object store is read-only), each write is
/// told so; none is acknowledged before its change is committed. Once the problem clears,
/// the retry commits everything.
#[tokio::test(start_paused = true)]
async fn writes_while_every_commit_fails_get_an_error_and_are_committed_later() {
    let f = fixture(CommitMode::PerRequest);
    set_objects_readonly(f.dir.path(), true);
    put(&f, "a.md");
    wait_until(|| f.sink.count() == 1).await;
    for i in 0..20 {
        put(&f, &format!("f{i}.md"));
        let result = f.committer.flush().await;
        assert!(result.is_err(), "commits are failing: {result:?}");
    }
    set_objects_readonly(f.dir.path(), false);
    tokio::time::advance(Duration::from_secs(6)).await;
    wait_until(|| head_paths(&f.repo).len() == 21).await;
    f.committer.flush().await.unwrap();
}

/// One path that keeps failing must not turn every later write into an error, and must not
/// be staged again for each of them: the requests that wrote it are told, however late they
/// ask, the alert stays up, and it is retried on the backoff timer only.
#[tokio::test(start_paused = true)]
async fn a_path_that_keeps_failing_does_not_fail_later_writes_to_other_paths() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture(CommitMode::PerRequest);
    let own_scope = put_in_scope(&f, "bad.md");
    let bad = f.dir.path().join("bad.md");
    std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o000)).unwrap();
    let own = own_scope.flush().await;
    assert!(
        own.as_ref().is_err_and(|e| e.0.contains("bad.md")),
        "its own request is told: {own:?}"
    );
    // a while later, the file is still unreadable, and its request is still told
    tokio::time::advance(Duration::from_secs(30)).await;
    settle().await;
    let late = own_scope.flush().await;
    assert!(
        late.as_ref().is_err_and(|e| e.0.contains("bad.md")),
        "a request that asks late is told too: {late:?}"
    );
    let alerts = f.sink.count();
    for i in 0..20 {
        put_in_scope(&f, &format!("f{i:02}.md"))
            .flush()
            .await
            .unwrap_or_else(|e| panic!("f{i:02}.md was committed, yet: {e}"));
    }
    settle().await;
    assert_eq!(
        f.sink.count(),
        alerts,
        "the failing path was not retried for each write"
    );
    let paths = head_paths(&f.repo);
    assert_eq!(paths.len(), 20, "{paths:?}");
    assert!(!paths.contains(&"bad.md".to_string()));
    assert!(f.status.snapshot().commit_failing, "still failing");
    std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o644)).unwrap();
    tokio::time::advance(Duration::from_secs(6)).await;
    wait_until(|| head_paths(&f.repo).len() == 21).await;
    wait_until(|| !f.status.snapshot().commit_failing).await;
}

/// A file in the working tree that the server cannot read, and that no request touched,
/// must not stop recorded changes from being committed (the whole-tree commit at startup
/// used to take precedence and fail forever), nor fail the final commit.
#[tokio::test(start_paused = true)]
async fn an_unreadable_file_left_in_the_tree_does_not_stop_recorded_changes() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture(CommitMode::PerRequest);
    write(f.dir.path(), "root-owned.md", b"secret");
    let bad = f.dir.path().join("root-owned.md");
    std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o000)).unwrap();
    assert!(f.committer.commit_all("at startup").await.is_err());
    put(&f, "a.md");
    let result = f.committer.flush().await;
    let shutdown = f.committer.shutdown().await;
    std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o644)).unwrap();
    result.unwrap();
    assert_eq!(head_paths(&f.repo), vec!["a.md"]);
    shutdown.unwrap();
}

/// The same change recorded again and again (a client retrying an upload while commits fail)
/// is kept once, so the pending list does not grow without bound and the commit message
/// does not repeat it.
#[tokio::test(start_paused = true)]
async fn a_change_recorded_many_times_is_kept_once() {
    let f = fixture(CommitMode::PerRequest);
    set_objects_readonly(f.dir.path(), true);
    for _ in 0..50 {
        put(&f, "a.md");
    }
    put(&f, "b.md");
    put(&f, "a.md");
    wait_until(|| f.sink.count() >= 1).await;
    set_objects_readonly(f.dir.path(), false);
    tokio::time::advance(Duration::from_secs(6)).await;
    wait_until(|| commit_count(&f.repo) == 1).await;
    assert_eq!(
        head_message(&f.repo),
        "davlog: 2 changes\n\nput b.md\nput a.md"
    );
}

/// A request whose change was recorded again by a later request (a client retrying) must
/// still be told its change failed: the two share one pending entry, and the first request
/// must not read its disappearance from the list as a commit.
#[tokio::test(start_paused = true)]
async fn a_change_recorded_again_still_fails_the_request_that_recorded_it_first() {
    let f = fixture(CommitMode::PerRequest);
    set_objects_readonly(f.dir.path(), true);
    let first = put_in_scope(&f, "a.md");
    let second = put_in_scope(&f, "a.md");
    assert!(first.flush().await.is_err(), "commits are failing");
    assert!(second.flush().await.is_err(), "commits are failing");
    set_objects_readonly(f.dir.path(), false);
    tokio::time::advance(Duration::from_secs(6)).await;
    wait_until(|| head_paths(&f.repo) == vec!["a.md"]).await;
    first.flush().await.unwrap();
    second.flush().await.unwrap();
}
