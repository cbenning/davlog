mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use davlog::change::{Change, Op};
use davlog::committer::Committer;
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
