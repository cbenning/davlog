mod common;

use common::*;
use davlog::config::GitConfig;
use davlog::repo::{ForeignState, Repo};

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

#[test]
fn init_creates_unborn_branch() {
    let (_dir, repo) = temp_repo("main");
    assert_eq!(repo.head_branch().unwrap(), Some("main".to_string()));
    assert_eq!(commit_count(&repo), 0);
    assert!(repo.head_commit_time().unwrap().is_none());
}

#[test]
fn first_commit_on_unborn_head() {
    let (dir, repo) = temp_repo("main");
    write(dir.path(), "a.md", b"hello");
    let oid = repo
        .commit_paths(&s(&["a.md"]), "first", &sig())
        .unwrap()
        .oid;
    assert!(oid.is_some());
    assert_eq!(commit_count(&repo), 1);
    assert_eq!(parent_count_of_head(&repo), 0);
    assert_eq!(head_paths(&repo), vec!["a.md"]);
    assert!(repo.head_commit_time().unwrap().is_some());
}

#[test]
fn a_client_written_gitattributes_does_not_change_the_committed_bytes() {
    let (dir, repo) = temp_repo("main");
    write(
        dir.path(),
        ".gitattributes",
        b"* text eol=lf ident\n*.txt crlf\n",
    );
    let crlf = b"line one\r\nline two\r\n$Id: 0123456789abcdef $\r\n";
    write(dir.path(), "notes.md", crlf);
    write(dir.path(), "old.txt", crlf);
    repo.commit_paths(
        &s(&[".gitattributes", "notes.md", "old.txt"]),
        "with attributes",
        &sig(),
    )
    .unwrap();
    assert_eq!(head_blob(&repo, "notes.md"), crlf, "commit_paths");
    assert_eq!(
        head_blob(&repo, "old.txt"),
        crlf,
        "commit_paths, legacy crlf"
    );

    write(dir.path(), "later.md", crlf);
    repo.commit_all("add all", &sig()).unwrap();
    assert_eq!(head_blob(&repo, "later.md"), crlf, "commit_all");
}

#[test]
fn opening_keeps_a_persons_own_info_attributes() {
    let (dir, repo) = temp_repo("main");
    drop(repo);
    let info = dir.path().join(".git/info/attributes");
    std::fs::write(&info, "*.psd binary\n").unwrap();
    Repo::open_or_init(dir.path(), "main").unwrap();
    Repo::open_or_init(dir.path(), "main").unwrap();
    let text = std::fs::read_to_string(&info).unwrap();
    // Later lines win, so the person's own line must stay after davlog's.
    assert!(text.ends_with("*.psd binary\n"), "{text}");
    assert_eq!(
        text.matches("!text").count(),
        1,
        "the override is added once: {text}"
    );
}

#[test]
fn the_operators_autocrlf_still_applies_over_a_client_gitattributes() {
    let (dir, repo) = temp_repo("main");
    let mut cfg = GitConfig::default();
    cfg.config
        .insert("core.autocrlf".to_string(), "true".to_string());
    repo.apply_config(&cfg).unwrap();
    write(dir.path(), ".gitattributes", b"* -text\n");
    write(dir.path(), "n.md", b"a\r\nb\r\n");
    repo.commit_paths(&s(&[".gitattributes", "n.md"]), "crlf", &sig())
        .unwrap();
    assert_eq!(head_blob(&repo, "n.md"), b"a\nb\n");
}

#[test]
fn commit_paths_stages_only_named_paths() {
    let (dir, repo) = temp_repo("main");
    write(dir.path(), "a.md", b"a");
    write(dir.path(), "b.md", b"b");
    repo.commit_paths(&s(&["a.md"]), "only a", &sig()).unwrap();
    assert_eq!(head_paths(&repo), vec!["a.md"]);
    assert!(repo.is_dirty().unwrap());
}

#[test]
fn commit_paths_handles_delete() {
    let (dir, repo) = temp_repo("main");
    write(dir.path(), "a.md", b"a");
    repo.commit_paths(&s(&["a.md"]), "add", &sig()).unwrap();
    std::fs::remove_file(dir.path().join("a.md")).unwrap();
    let oid = repo.commit_paths(&s(&["a.md"]), "rm", &sig()).unwrap().oid;
    assert!(oid.is_some());
    assert!(head_paths(&repo).is_empty());
}

#[test]
fn commit_paths_handles_directory_move() {
    let (dir, repo) = temp_repo("main");
    write(dir.path(), "old/x.md", b"x");
    write(dir.path(), "old/sub/y.md", b"y");
    repo.commit_paths(&s(&["old"]), "add dir", &sig()).unwrap();
    assert_eq!(head_paths(&repo), vec!["old/sub/y.md", "old/x.md"]);

    std::fs::rename(dir.path().join("old"), dir.path().join("new")).unwrap();
    repo.commit_paths(&s(&["old", "new"]), "move dir", &sig())
        .unwrap();
    assert_eq!(head_paths(&repo), vec!["new/sub/y.md", "new/x.md"]);
    assert!(!repo.is_dirty().unwrap());
}

#[test]
fn identical_content_makes_no_commit() {
    let (dir, repo) = temp_repo("main");
    write(dir.path(), "a.md", b"same");
    repo.commit_paths(&s(&["a.md"]), "add", &sig()).unwrap();
    write(dir.path(), "a.md", b"same");
    let oid = repo
        .commit_paths(&s(&["a.md"]), "again", &sig())
        .unwrap()
        .oid;
    assert!(oid.is_none());
    assert_eq!(commit_count(&repo), 1);
}

#[test]
fn zero_byte_file_commits_once() {
    let (dir, repo) = temp_repo("main");
    write(dir.path(), "empty.md", b"");
    assert!(
        repo.commit_paths(&s(&["empty.md"]), "empty", &sig())
            .unwrap()
            .oid
            .is_some()
    );
    assert!(
        repo.commit_paths(&s(&["empty.md"]), "empty again", &sig())
            .unwrap()
            .oid
            .is_none()
    );
    assert_eq!(commit_count(&repo), 1);
    assert_eq!(head_paths(&repo), vec!["empty.md"]);
}

#[test]
fn gitignored_file_is_not_committed() {
    let (dir, repo) = temp_repo("main");
    write(dir.path(), ".gitignore", b"*.log\n");
    repo.commit_paths(&s(&[".gitignore"]), "ignore", &sig())
        .unwrap();
    write(dir.path(), "a.log", b"noise");
    let oid = repo
        .commit_paths(&s(&["a.log"]), "log", &sig())
        .unwrap()
        .oid;
    assert!(oid.is_none());
    assert!(dir.path().join("a.log").exists());
    assert_eq!(head_paths(&repo), vec![".gitignore"]);
}

#[test]
fn names_with_glob_characters_are_literal() {
    let (dir, repo) = temp_repo("main");
    write(dir.path(), "a[1]*?.md", b"one");
    write(dir.path(), "other.md", b"two");
    repo.commit_paths(&s(&["a[1]*?.md"]), "glob", &sig())
        .unwrap();
    assert_eq!(head_paths(&repo), vec!["a[1]*?.md"]);
}

#[test]
fn spaces_hashes_and_unicode_names_commit() {
    let (dir, repo) = temp_repo("main");
    write(dir.path(), "a b#c%d é.md", b"x");
    repo.commit_paths(&s(&["a b#c%d é.md"]), "odd", &sig())
        .unwrap();
    assert_eq!(head_paths(&repo), vec!["a b#c%d é.md"]);
}

#[test]
fn commit_all_commits_everything_and_skips_when_clean() {
    let (dir, repo) = temp_repo("main");
    write(dir.path(), "a.md", b"a");
    write(dir.path(), "d/b.md", b"b");
    assert!(repo.commit_all("all", &sig()).unwrap().oid.is_some());
    assert_eq!(head_paths(&repo), vec!["a.md", "d/b.md"]);
    assert!(!repo.is_dirty().unwrap());
    assert!(repo.commit_all("again", &sig()).unwrap().oid.is_none());
    std::fs::remove_file(dir.path().join("a.md")).unwrap();
    assert!(repo.commit_all("rm", &sig()).unwrap().oid.is_some());
    assert_eq!(head_paths(&repo), vec!["d/b.md"]);
}

#[test]
fn open_existing_repo_leaves_head_alone() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    drop(Repo::open_or_init(dir.path(), "dev").unwrap());
    let repo = Repo::open_or_init(dir.path(), "main").unwrap();
    assert_eq!(repo.head_branch().unwrap(), Some("dev".to_string()));
}

#[test]
fn foreign_state_detects_rebase_dir_and_index_lock() {
    let (dir, repo) = temp_repo("main");
    assert_eq!(repo.foreign_state(), ForeignState::None);

    let rebase = dir.path().join(".git/rebase-merge");
    std::fs::create_dir(&rebase).unwrap();
    assert_eq!(repo.foreign_state(), ForeignState::RebaseOrMerge);
    std::fs::remove_dir(&rebase).unwrap();

    let merge_head = dir.path().join(".git/MERGE_HEAD");
    std::fs::write(&merge_head, "x").unwrap();
    assert_eq!(repo.foreign_state(), ForeignState::RebaseOrMerge);
    std::fs::remove_file(&merge_head).unwrap();

    let lock = dir.path().join(".git/index.lock");
    std::fs::write(&lock, "").unwrap();
    assert_eq!(repo.foreign_state(), ForeignState::IndexLock);
    std::fs::remove_file(&lock).unwrap();
    assert_eq!(repo.foreign_state(), ForeignState::None);
}

/// Holding the repo mutex says nothing about who made `.git/index.lock` or a rebase
/// directory: other checks and commits hold it all the time.
#[test]
fn foreign_state_is_seen_while_another_thread_holds_the_repo_mutex() {
    let (dir, repo) = temp_repo("main");
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = {
        let repo = repo.clone();
        std::thread::spawn(move || {
            repo.with_repository(|_| {
                held_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
        })
    };
    held_rx.recv().unwrap();

    let rebase = dir.path().join(".git/rebase-merge");
    std::fs::create_dir(&rebase).unwrap();
    assert_eq!(repo.foreign_state(), ForeignState::RebaseOrMerge);
    std::fs::remove_dir(&rebase).unwrap();

    let lock = dir.path().join(".git/index.lock");
    std::fs::write(&lock, "").unwrap();
    assert_eq!(repo.foreign_state(), ForeignState::IndexLock);
    std::fs::remove_file(&lock).unwrap();
    assert_eq!(repo.foreign_state(), ForeignState::None);

    release_tx.send(()).unwrap();
    holder.join().unwrap();
}

/// The server holds `.git/index.lock` itself for a moment in every commit. However often it
/// is looked at during commits, that is never taken for a person working in the repository.
#[test]
fn the_servers_own_index_writes_are_never_taken_for_a_person() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (dir, repo) = temp_repo("main");
    let done = Arc::new(AtomicBool::new(false));
    let committer = {
        let (repo, root, done) = (repo.clone(), dir.path().to_path_buf(), done.clone());
        std::thread::spawn(move || {
            for i in 0..300 {
                write(&root, &format!("f{}.md", i % 10), format!("{i}").as_bytes());
                repo.commit_paths(&[format!("f{}.md", i % 10)], "c", &sig())
                    .unwrap();
            }
            done.store(true, Ordering::SeqCst);
        })
    };
    let mut checks = 0u64;
    let mut seen = Vec::new();
    while !done.load(Ordering::SeqCst) {
        let state = repo.foreign_state();
        if state != ForeignState::None {
            seen.push(state);
        }
        checks += 1;
    }
    committer.join().unwrap();
    assert!(
        checks > 300,
        "the check ran alongside the commits ({checks})"
    );
    assert!(
        seen.is_empty(),
        "{} of {checks} checks saw {:?}",
        seen.len(),
        seen.first()
    );
}

#[test]
fn commits_are_refused_while_a_person_has_git_state() {
    use davlog::repo::ForeignStateError;
    let (dir, repo) = temp_repo("main");
    write(dir.path(), "a.md", b"a");
    repo.commit_paths(&s(&["a.md"]), "seed", &sig()).unwrap();
    write(dir.path(), "b.md", b"b");

    for (name, is_dir, expected) in [
        ("rebase-merge", true, ForeignState::RebaseOrMerge),
        ("MERGE_HEAD", false, ForeignState::RebaseOrMerge),
        ("index.lock", false, ForeignState::IndexLock),
    ] {
        let path = dir.path().join(".git").join(name);
        if is_dir {
            std::fs::create_dir(&path).unwrap();
        } else {
            std::fs::write(&path, "x").unwrap();
        }
        let err = repo
            .commit_paths(&s(&["b.md"]), "b", &sig())
            .expect_err(name);
        assert_eq!(
            err.downcast_ref::<ForeignStateError>(),
            Some(&ForeignStateError(expected)),
            "{name}: {err:#}"
        );
        let err = repo.commit_all("all", &sig()).expect_err(name);
        assert!(err.is::<ForeignStateError>(), "{name}: {err:#}");
        assert_eq!(commit_count(&repo), 1, "{name}: nothing was committed");
        assert!(path.exists(), "{name}: the person's state is untouched");
        if is_dir {
            std::fs::remove_dir(&path).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
    }
    repo.commit_paths(&s(&["b.md"]), "b", &sig()).unwrap();
    assert_eq!(head_paths(&repo), vec!["a.md", "b.md"]);
}

/// The check inside a commit runs under the repo mutex, so a rebase that starts while a
/// commit waits for the mutex is still seen by that commit.
#[test]
fn a_rebase_that_starts_while_a_commit_waits_for_the_mutex_stops_that_commit() {
    use davlog::repo::ForeignStateError;
    let (dir, repo) = temp_repo("main");
    write(dir.path(), "a.md", b"a");
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = {
        let repo = repo.clone();
        std::thread::spawn(move || {
            repo.with_repository(|_| {
                held_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
        })
    };
    held_rx.recv().unwrap();
    let waiting = {
        let repo = repo.clone();
        std::thread::spawn(move || repo.commit_paths(&["a.md".to_string()], "a", &sig()))
    };
    std::thread::sleep(std::time::Duration::from_millis(50));
    std::fs::create_dir(dir.path().join(".git/rebase-merge")).unwrap();
    release_tx.send(()).unwrap();
    holder.join().unwrap();
    let err = waiting
        .join()
        .unwrap()
        .expect_err("the commit must not happen");
    assert!(err.is::<ForeignStateError>(), "{err:#}");
    assert_eq!(commit_count(&repo), 0);
}

#[test]
fn apply_config_writes_repo_local_values_idempotently() {
    let (dir, repo) = temp_repo("main");
    let mut cfg = GitConfig::default();
    cfg.config
        .insert("core.autocrlf".to_string(), "false".to_string());
    repo.apply_config(&cfg).unwrap();
    repo.apply_config(&cfg).unwrap();
    let value = repo.with_repository(|r| {
        r.config()
            .unwrap()
            .snapshot()
            .unwrap()
            .get_string("core.autocrlf")
            .unwrap()
    });
    assert_eq!(value, "false");
    let text = std::fs::read_to_string(dir.path().join(".git/config")).unwrap();
    assert_eq!(text.matches("autocrlf").count(), 1, "{text}");
}

#[test]
fn crlf_file_roundtrips_byte_identical_when_autocrlf_false() {
    let crlf = b"a\r\nb\r\n";
    let commit_with = |autocrlf: &str| {
        let (dir, repo) = temp_repo("main");
        let mut cfg = GitConfig::default();
        cfg.config
            .insert("core.autocrlf".to_string(), autocrlf.to_string());
        repo.apply_config(&cfg).unwrap();
        write(dir.path(), "n.md", crlf);
        repo.commit_paths(&s(&["n.md"]), "crlf", &sig()).unwrap();
        head_blob(&repo, "n.md")
    };
    assert_eq!(commit_with("false"), crlf);
    // proves the setting is what made the difference
    assert_eq!(commit_with("true"), b"a\nb\n");
}

#[test]
fn legal_but_awkward_linux_filenames_commit() {
    let names = [
        "trailing.dot.",
        "trailing space ",
        "what?.md",
        "a:b.md",
        "back\\slash.md",
        "CON.md",
        "aux",
        "star*.md",
        "quote\".md",
        "lt<gt>.md",
        "pipe|.md",
        "tab\tname.md",
        "newline\nname.md",
        "-leading-dash.md",
        ".hidden",
        "dir. /file.md",
        "GIT~2.md",
        "\u{1F4DD} emoji.md",
    ];
    let mut failed = Vec::new();
    for name in names {
        let (dir, repo) = temp_repo("main");
        write(dir.path(), name, b"x");
        match repo.commit_paths(&[name.to_string()], "awkward", &sig()) {
            Ok(outcome) if outcome.oid.is_some() && outcome.is_complete() => {}
            other => failed.push(format!("{name:?}: {other:?}")),
        }
    }
    assert!(failed.is_empty(), "libgit2 refused:\n{}", failed.join("\n"));
}

/// An outside tool (the git CLI, a person repairing the repo) commits through its own
/// handle. davlog's next commit must build on that, not on its cached index.
#[test]
fn a_commit_made_outside_davlog_is_not_undone_by_the_next_davlog_commit() {
    let (dir, repo) = temp_repo("main");
    write(dir.path(), "a.md", b"a");
    repo.commit_paths(&s(&["a.md"]), "a", &sig()).unwrap();

    let outside = git2::Repository::open(dir.path()).unwrap();
    write(dir.path(), "b.md", b"b");
    let mut index = outside.index().unwrap();
    index.add_path(std::path::Path::new("b.md")).unwrap();
    index.write().unwrap();
    let tree = outside.find_tree(index.write_tree().unwrap()).unwrap();
    let parent = outside.head().unwrap().peel_to_commit().unwrap();
    outside
        .commit(
            Some("HEAD"),
            &sig(),
            &sig(),
            "b, made outside",
            &tree,
            &[&parent],
        )
        .unwrap();

    write(dir.path(), "c.md", b"c");
    repo.commit_paths(&s(&["c.md"]), "c", &sig()).unwrap();
    assert_eq!(head_paths(&repo), vec!["a.md", "b.md", "c.md"]);
    assert!(!repo.is_dirty().unwrap());
}

#[test]
fn an_unreadable_file_does_not_block_the_other_paths_and_is_reported() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, repo) = temp_repo("main");
    write(dir.path(), "bad.md", b"secret");
    write(dir.path(), "good.md", b"fine");
    std::fs::set_permissions(
        dir.path().join("bad.md"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();

    let outcome = repo
        .commit_paths(&s(&["bad.md", "good.md"]), "mixed", &sig())
        .unwrap();
    std::fs::set_permissions(
        dir.path().join("bad.md"),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    assert!(outcome.oid.is_some(), "the readable file was committed");
    assert_eq!(head_paths(&repo), vec!["good.md"]);
    assert_eq!(outcome.failed.len(), 1, "{outcome:?}");
    assert_eq!(outcome.failed[0].0, "bad.md");
    assert!(
        outcome.failed[0]
            .1
            .to_lowercase()
            .contains("permission denied"),
        "{outcome:?}"
    );
    assert!(outcome.changing.is_empty(), "{outcome:?}");

    // once readable again, it commits
    let outcome = repo
        .commit_paths(&s(&["bad.md"]), "now readable", &sig())
        .unwrap();
    assert!(outcome.is_complete());
    assert_eq!(head_paths(&repo), vec!["bad.md", "good.md"]);
}

#[test]
fn only_unreadable_paths_commit_nothing_and_report_every_path() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, repo) = temp_repo("main");
    write(dir.path(), "bad.md", b"secret");
    std::fs::set_permissions(
        dir.path().join("bad.md"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    let outcome = repo
        .commit_paths(&s(&["bad.md"]), "only bad", &sig())
        .unwrap();
    std::fs::set_permissions(
        dir.path().join("bad.md"),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    assert!(outcome.oid.is_none());
    assert_eq!(outcome.failed.len(), 1, "{outcome:?}");
    assert_eq!(commit_count(&repo), 0);
}

/// A file in a directory the server cannot enter fails with an error that is not about the
/// file changing, so it must be reported, not quietly left behind.
#[test]
fn a_path_in_an_unreadable_directory_is_reported_as_failed() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, repo) = temp_repo("main");
    write(dir.path(), "locked/a.md", b"a");
    write(dir.path(), "ok.md", b"ok");
    let locked = dir.path().join("locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let outcome = repo
        .commit_paths(&s(&["locked/a.md", "ok.md"]), "x", &sig())
        .unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(head_paths(&repo), vec!["ok.md"]);
    let failed: Vec<&str> = outcome.failed.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(failed, vec!["locked/a.md"], "{outcome:?}");
}

#[test]
fn every_unfinished_git_operation_counts_as_a_person_working() {
    let (dir, repo) = temp_repo("main");
    for (name, is_dir) in [
        ("rebase-merge", true),
        ("rebase-apply", true),
        ("MERGE_HEAD", false),
        ("CHERRY_PICK_HEAD", false),
        ("REVERT_HEAD", false),
        ("sequencer", true),
    ] {
        let path = dir.path().join(".git").join(name);
        if is_dir {
            std::fs::create_dir(&path).unwrap();
        } else {
            std::fs::write(&path, "x").unwrap();
        }
        assert_eq!(repo.foreign_state(), ForeignState::RebaseOrMerge, "{name}");
        if is_dir {
            std::fs::remove_dir(&path).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
        assert_eq!(repo.foreign_state(), ForeignState::None, "{name} removed");
    }
}

/// Other requests change a folder while it is being committed. That is normal under load and
/// must not make the commit fail: a file that vanishes mid-way is just a delete, and one that
/// changes mid-read is read again.
#[test]
fn committing_a_folder_that_changes_underneath_still_succeeds() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let _ = tracing_subscriber::fmt()
        .with_env_filter("davlog=warn")
        .with_test_writer()
        .try_init();
    let (dir, repo) = temp_repo("main");
    for i in 0..30 {
        write(dir.path(), &format!("d/f{i}.md"), b"start");
    }
    let stop = Arc::new(AtomicBool::new(false));
    let churn = {
        let (root, stop) = (dir.path().to_path_buf(), stop.clone());
        std::thread::spawn(move || {
            let mut n = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let path = root.join(format!("d/f{}.md", n % 30));
                match n % 3 {
                    0 => {
                        let _ = std::fs::remove_file(&path);
                    }
                    _ => {
                        // replace atomically, the way uploads do (writing in place would
                        // truncate a file libgit2 may have mapped, which can kill the process)
                        let temp = root.join(format!("d/.tmp{n}"));
                        if std::fs::write(&temp, format!("v{n}")).is_ok() {
                            let _ = std::fs::rename(&temp, &path);
                        }
                    }
                }
                n += 1;
            }
        })
    };

    let mut failures = Vec::new();
    for round in 0..150 {
        match repo.commit_paths(&s(&["d"]), &format!("round {round}"), &sig()) {
            // a folder that keeps changing is left for the next commit; only a real error
            // counts as a failure
            Ok(outcome) if outcome.failed.is_empty() => {}
            Ok(outcome) => failures.push(format!("{:?}", outcome.failed)),
            Err(e) => failures.push(format!("{e:#}")),
        }
    }
    stop.store(true, Ordering::Relaxed);
    churn.join().unwrap();
    assert!(
        failures.is_empty(),
        "{} commits failed, first: {}",
        failures.len(),
        failures[0]
    );

    // once the churn stops, one more commit makes git match the disk exactly
    let settled = repo.commit_paths(&s(&["d"]), "settle", &sig()).unwrap();
    assert!(settled.is_complete(), "{settled:?}");
    assert!(!repo.is_dirty().unwrap());
}

fn set_mtime(path: &std::path::Path, ago: std::time::Duration) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - ago)
        .unwrap();
}

/// `git commit -a` holds index.lock, unchanged and closed, for as long as the editor is
/// open. However old it is, a running server must not remove it.
#[test]
fn an_old_index_lock_is_never_removed_while_running() {
    let (dir, repo) = temp_repo("main");
    let lock = dir.path().join(".git/index.lock");
    std::fs::write(&lock, "").unwrap();
    set_mtime(&lock, std::time::Duration::from_secs(600));
    for _ in 0..3 {
        assert_eq!(repo.foreign_state(), ForeignState::IndexLock);
    }
    assert!(lock.exists(), "the person's lock is untouched");
    write(dir.path(), "a.md", b"a");
    assert!(repo.commit_paths(&s(&["a.md"]), "a", &sig()).is_err());
    assert!(lock.exists());
}

#[test]
fn a_fresh_index_lock_is_left_alone() {
    let (dir, repo) = temp_repo("main");
    let lock = dir.path().join(".git/index.lock");
    std::fs::write(&lock, "").unwrap();
    assert_eq!(repo.foreign_state(), ForeignState::IndexLock);
    assert!(lock.exists());
}

/// What the server leaves when it is killed while writing the index: the marker it writes
/// around every index write, then libgit2's lock.
fn leave_a_lock_as_if_killed_mid_commit(dir: &std::path::Path) -> std::path::PathBuf {
    let marker = dir.join(".git/davlog-index-write");
    std::fs::write(&marker, "").unwrap();
    let lock = dir.join(".git/index.lock");
    std::fs::write(&lock, "partial index").unwrap();
    lock
}

#[test]
fn a_lock_left_by_a_commit_that_was_killed_is_removed_at_startup() {
    let (dir, repo) = temp_repo("main");
    let lock = leave_a_lock_as_if_killed_mid_commit(dir.path());
    // reopened, as after a restart
    let repo2 = Repo::open_or_init(dir.path(), "main").unwrap();
    drop(repo);
    assert!(repo2.remove_own_stale_index_lock());
    assert!(!lock.exists());
    assert!(!dir.path().join(".git/davlog-index-write").exists());
    assert_eq!(repo2.foreign_state(), ForeignState::None);
    write(dir.path(), "a.md", b"hello\n");
    repo2
        .commit_paths(&["a.md".to_string()], "add a", &sig())
        .unwrap();
    assert!(
        !dir.path().join(".git/davlog-index-write").exists(),
        "the marker exists only during an index write"
    );
}

#[test]
fn a_persons_lock_survives_startup_however_old() {
    let (dir, repo) = temp_repo("main");
    let lock = dir.path().join(".git/index.lock");
    std::fs::write(&lock, "").unwrap();
    set_mtime(&lock, std::time::Duration::from_secs(3600));
    assert!(!repo.remove_own_stale_index_lock());
    assert!(lock.exists());
    assert_eq!(repo.foreign_state(), ForeignState::IndexLock);
}

/// A marker left by a crash, and a lock a person made long after it: not ours.
#[test]
fn a_lock_made_long_after_a_crash_is_not_taken_for_the_servers() {
    let (dir, repo) = temp_repo("main");
    let lock = leave_a_lock_as_if_killed_mid_commit(dir.path());
    set_mtime(
        &dir.path().join(".git/davlog-index-write"),
        std::time::Duration::from_secs(3600),
    );
    assert!(!repo.remove_own_stale_index_lock());
    assert!(lock.exists());
    assert!(
        !dir.path().join(".git/davlog-index-write").exists(),
        "the old marker is cleared so it cannot vouch for a later lock"
    );
}

/// DELETE `a` and MKCOL `a` in one group commit: the file's old blob must not survive,
/// whether the new directory is empty or not. (libgit2's `add_all` removes the entry for
/// the file that is gone; this guards that.)
#[test]
fn a_file_replaced_by_a_directory_in_one_commit_is_removed() {
    for with_child in [false, true] {
        let (dir, repo) = temp_repo("main");
        write(dir.path(), "a", b"was a file");
        write(dir.path(), "b.md", b"b");
        repo.commit_paths(&s(&["a", "b.md"]), "seed", &sig())
            .unwrap();
        std::fs::remove_file(dir.path().join("a")).unwrap();
        std::fs::create_dir(dir.path().join("a")).unwrap();
        if with_child {
            write(dir.path(), "a/x.md", b"x");
        }
        let outcome = repo
            .commit_paths(&s(&["a"]), "delete a; mkdir a", &sig())
            .unwrap();
        assert!(outcome.is_complete(), "{outcome:?}");
        let expected = if with_child {
            vec!["a/x.md", "b.md"]
        } else {
            vec!["b.md"]
        };
        assert_eq!(head_paths(&repo), expected);
    }
}

/// A person's `git switch` or detached checkout leaves no rebase marker, but commits made
/// then would land on the wrong branch or on no branch at all.
#[test]
fn head_moved_off_the_required_branch_counts_as_a_person_working() {
    use davlog::repo::ForeignStateError;
    let (dir, repo) = temp_repo("main");
    write(dir.path(), "a.md", b"a");
    repo.commit_paths(&s(&["a.md"]), "a", &sig()).unwrap();
    assert_eq!(
        repo.foreign_state(),
        ForeignState::None,
        "nothing required yet"
    );
    repo.require_head_on("main");
    assert_eq!(repo.required_branch(), Some("main"));
    assert_eq!(repo.foreign_state(), ForeignState::None);

    let outside = git2::Repository::open(dir.path()).unwrap();
    let tip = outside.head().unwrap().peel_to_commit().unwrap();
    outside.branch("fix", &tip, false).unwrap();
    write(dir.path(), "b.md", b"b");
    for (what, switch) in [
        (
            "another branch",
            Box::new(|r: &git2::Repository| r.set_head("refs/heads/fix"))
                as Box<dyn Fn(&git2::Repository) -> Result<(), git2::Error>>,
        ),
        (
            "a detached HEAD",
            Box::new(move |r: &git2::Repository| r.set_head_detached(tip.id())),
        ),
    ] {
        switch(&outside).unwrap();
        assert_eq!(repo.foreign_state(), ForeignState::WrongBranch, "{what}");
        let err = repo
            .commit_paths(&s(&["b.md"]), "b", &sig())
            .expect_err(what);
        assert_eq!(
            err.downcast_ref::<ForeignStateError>(),
            Some(&ForeignStateError(ForeignState::WrongBranch)),
            "{what}"
        );
        outside.set_head("refs/heads/main").unwrap();
        assert_eq!(repo.foreign_state(), ForeignState::None, "{what}");
    }
    assert_eq!(
        commit_count(&repo),
        1,
        "nothing was committed off the branch"
    );
    let fix_tip = outside.refname_to_id("refs/heads/fix").unwrap();
    assert_eq!(fix_tip, local_tip(&repo), "the other branch is untouched");
    repo.commit_paths(&s(&["b.md"]), "b", &sig()).unwrap();
    assert_eq!(head_paths(&repo), vec!["a.md", "b.md"]);
}

fn unreadable(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
}

fn readable(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
}

/// A file the server cannot read (a person's root-owned file, say) must not stop the rest of
/// the working tree from being committed. It is reported by path, not as a failed commit.
#[test]
fn the_whole_tree_commit_skips_an_unreadable_file_and_commits_the_rest() {
    let (dir, repo) = temp_repo("main");
    write(dir.path(), "a.md", b"a");
    write(dir.path(), "d/b.md", b"b");
    write(dir.path(), "d/bad.md", b"secret");
    write(dir.path(), "d/e/c.md", b"c");
    let bad = dir.path().join("d/bad.md");
    unreadable(&bad);
    let outcome = repo.commit_all("all", &sig());
    readable(&bad);
    assert_eq!(head_paths(&repo), vec!["a.md", "d/b.md", "d/e/c.md"]);
    let outcome = outcome.unwrap();
    let failed: Vec<&str> = outcome.failed.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(failed, vec!["d/bad.md"]);
    assert!(outcome.changing.is_empty(), "{outcome:?}");
}

/// The same for a recorded folder (a MOVE of a folder holding such a file): the rest of the
/// folder is committed, and only the unreadable file is reported.
#[test]
fn a_recorded_folder_with_an_unreadable_file_commits_the_rest_of_it() {
    let (dir, repo) = temp_repo("main");
    write(dir.path(), "d/b.md", b"b");
    write(dir.path(), "d/bad.md", b"secret");
    let bad = dir.path().join("d/bad.md");
    unreadable(&bad);
    let outcome = repo.commit_paths(&s(&["d"]), "move", &sig());
    readable(&bad);
    assert_eq!(head_paths(&repo), vec!["d/b.md"]);
    let failed: Vec<String> = outcome
        .unwrap()
        .failed
        .into_iter()
        .map(|(p, _)| p)
        .collect();
    assert_eq!(failed, vec!["d/bad.md"]);
}

/// DELETE /a then PUT /a (now a file) in one batch: `a/b.md` is gone because its folder is
/// now a file. Looking it up fails with ENOTDIR, which is a deletion, not an error.
#[test]
fn a_path_under_a_folder_that_became_a_file_is_a_deletion() {
    let (dir, repo) = temp_repo("main");
    write(dir.path(), "a/b.md", b"b");
    repo.commit_paths(&s(&["a/b.md"]), "seed", &sig()).unwrap();
    std::fs::remove_dir_all(dir.path().join("a")).unwrap();
    write(dir.path(), "a", b"now a file");
    let outcome = repo
        .commit_paths(&s(&["a/b.md", "a"]), "replace", &sig())
        .unwrap();
    assert!(outcome.is_complete(), "{outcome:?}");
    assert_eq!(head_paths(&repo), vec!["a"]);
}

/// Requests change files while the whole tree is being committed (the monitor asks for it
/// when a person's rebase ends, during live traffic). That must not fail the commit.
#[test]
fn committing_the_whole_tree_while_files_change_still_succeeds() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (dir, repo) = temp_repo("main");
    for i in 0..30 {
        write(dir.path(), &format!("d/f{i}.md"), b"start");
    }
    let stop = Arc::new(AtomicBool::new(false));
    let churn = {
        let (root, stop) = (dir.path().to_path_buf(), stop.clone());
        std::thread::spawn(move || {
            let mut n = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let path = root.join(format!("d/f{}.md", n % 30));
                if n.is_multiple_of(3) {
                    let _ = std::fs::remove_file(&path);
                } else {
                    let temp = root.join(format!("d/.tmp{n}"));
                    if std::fs::write(&temp, format!("v{n}")).is_ok() {
                        let _ = std::fs::rename(&temp, &path);
                    }
                }
                n += 1;
            }
        })
    };
    let mut failures = Vec::new();
    for round in 0..150 {
        match repo.commit_all(&format!("round {round}"), &sig()) {
            Ok(outcome) if outcome.failed.is_empty() => {}
            Ok(outcome) => failures.push(format!("{:?}", outcome.failed)),
            Err(e) => failures.push(format!("{e:#}")),
        }
    }
    stop.store(true, Ordering::Relaxed);
    churn.join().unwrap();
    assert!(
        failures.is_empty(),
        "{} commits failed, first: {}",
        failures.len(),
        failures[0]
    );
}
