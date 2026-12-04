mod common;

use std::io::Cursor;
use std::path::Path;

use common::*;
use davlog::bootstrap::{
    Action, Choice, EXIT_NEEDS_BOOTSTRAP_ANSWER, Reason, ResolveError, Situation, Terminal, apply,
    bootstrap_flag, inspect, resolve,
};
use davlog::config::Config;

fn cfg(repo_path: &Path, push_url: Option<&str>) -> Config {
    let push = push_url
        .map(|u| format!("[push]\nurl = \"{u}\"\nbranch = \"main\"\n"))
        .unwrap_or_default();
    let toml = format!(
        "[server]\nlisten = \"127.0.0.1:0\"\nrepo_path = \"{}\"\n[auth]\nusername = \"u\"\n{push}",
        repo_path.display()
    );
    Config::parse(&toml, &|k: &str| {
        (k == "DAVLOG_PASSWORD").then(|| "p".to_string())
    })
    .unwrap()
}

fn remote_with_history() -> (tempfile::TempDir, String) {
    let (rdir, url) = bare_remote();
    other_writer_pushes(&url, "remote.md", "from remote", "remote history");
    (rdir, url)
}

fn needs_answer(s: Situation) -> Reason {
    match s {
        Situation::NeedsAnswer(r) => r,
        other => panic!("expected a question, got {other:?}"),
    }
}

#[test]
fn existing_repo_needs_no_question() {
    let (dir, _repo) = temp_repo("main");
    assert_eq!(
        inspect(&cfg(dir.path(), None)).unwrap(),
        Situation::ExistingRepo
    );
}

#[test]
fn empty_dir_without_a_remote_initialises() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        inspect(&cfg(dir.path(), None)).unwrap(),
        Situation::EmptyDirNoRemoteHistory
    );
}

#[test]
fn missing_dir_counts_as_empty() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("not-yet");
    assert_eq!(
        inspect(&cfg(&path, None)).unwrap(),
        Situation::EmptyDirNoRemoteHistory
    );
}

#[test]
fn empty_dir_and_empty_remote_initialises() {
    setup();
    let (_r, url) = bare_remote();
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        inspect(&cfg(dir.path(), Some(&url))).unwrap(),
        Situation::EmptyDirNoRemoteHistory
    );
}

#[test]
fn empty_dir_and_remote_with_history_needs_answer() {
    setup();
    let (_r, url) = remote_with_history();
    let dir = tempfile::tempdir().unwrap();
    let reason = needs_answer(inspect(&cfg(dir.path(), Some(&url))).unwrap());
    assert_eq!(reason, Reason::RemoteHasHistory);
}

#[test]
fn files_without_repo_needs_answer() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "notes.md", b"mine");
    let reason = needs_answer(inspect(&cfg(dir.path(), None)).unwrap());
    assert_eq!(reason, Reason::FilesButNoRepo);
}

#[test]
fn unrelated_histories_needs_answer() {
    setup();
    let (_r, url) = remote_with_history();
    let (dir, repo) = temp_repo("main");
    commit(&repo, dir.path(), "local.md", "local", "local history");
    let reason = needs_answer(inspect(&cfg(dir.path(), Some(&url))).unwrap());
    assert_eq!(reason, Reason::UnrelatedHistories);
}

#[test]
fn empty_existing_repo_with_remote_history_needs_answer() {
    setup();
    let (_r, url) = remote_with_history();
    let (dir, _repo) = temp_repo("main");
    let reason = needs_answer(inspect(&cfg(dir.path(), Some(&url))).unwrap());
    assert_eq!(reason, Reason::RemoteHasHistoryRepoEmpty);
}

#[test]
fn existing_repo_with_related_history_is_fine() {
    setup();
    let (_r, url) = bare_remote();
    let (dir, repo) = temp_repo("main");
    let pc = push_cfg(&url);
    repo.ensure_remote("origin", &url).unwrap();
    commit(&repo, dir.path(), "a.md", "one", "first");
    repo.push_branch(&pc).unwrap();
    other_writer_pushes(&url, "t.md", "t", "diverging later");
    assert_eq!(
        inspect(&cfg(dir.path(), Some(&url))).unwrap(),
        Situation::ExistingRepo,
        "divergence after a shared history is the pusher's business"
    );
}

#[test]
fn unreachable_remote_for_empty_dir_is_an_error_naming_the_remote() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let err = inspect(&cfg(dir.path(), Some("/definitely/not/a/repo"))).unwrap_err();
    assert!(format!("{err:#}").contains("remote"), "{err:#}");
}

#[test]
fn unambiguous_situations_resolve_without_a_flag() {
    assert_eq!(
        resolve(Situation::ExistingRepo, None, None).unwrap(),
        Action::UseExisting
    );
    assert_eq!(
        resolve(Situation::EmptyDirNoRemoteHistory, None, None).unwrap(),
        Action::Init
    );
}

#[test]
fn flag_answers_without_prompt() {
    let q = Situation::NeedsAnswer(Reason::RemoteHasHistory);
    assert_eq!(
        resolve(q.clone(), Some(Choice::Clone), None).unwrap(),
        Action::Clone
    );
    assert_eq!(
        resolve(q.clone(), Some(Choice::Init), None).unwrap(),
        Action::Init
    );
    assert_eq!(
        resolve(q, Some(Choice::Abort), None).unwrap(),
        Action::Abort
    );
}

#[test]
fn no_tty_and_no_flag_asks_via_exit_code_and_names_flag_and_env() {
    let q = Situation::NeedsAnswer(Reason::FilesButNoRepo);
    match resolve(q, None, None) {
        Err(e @ ResolveError::NeedsAnswer(_)) => {
            assert_eq!(e.exit_code(), EXIT_NEEDS_BOOTSTRAP_ANSWER);
            assert_eq!(EXIT_NEEDS_BOOTSTRAP_ANSWER, 10);
            let text = e.to_string();
            assert!(text.contains("--bootstrap"), "{text}");
            assert!(text.contains("DAVLOG_BOOTSTRAP"), "{text}");
            assert!(text.contains("init") && text.contains("abort"), "{text}");
            // The directory is not empty, so clone could not work and is not offered.
            assert!(!text.contains("clone"), "{text}");
        }
        other => panic!("expected NeedsAnswer, got {other:?}"),
    }
}

#[test]
fn tty_prompt_reads_choice_from_input() {
    let q = Situation::NeedsAnswer(Reason::RemoteHasHistory);
    let mut out = Vec::new();
    let mut input = Cursor::new(b"clone\n".to_vec());
    let mut term = Terminal::new(&mut input, &mut out);
    assert_eq!(
        resolve(q.clone(), None, Some(&mut term)).unwrap(),
        Action::Clone
    );
    assert!(String::from_utf8(out.clone()).unwrap().contains("remote"));

    let mut out = Vec::new();
    let mut input = Cursor::new(b"what\n\nI\n".to_vec());
    let mut term = Terminal::new(&mut input, &mut out);
    assert_eq!(
        resolve(q.clone(), None, Some(&mut term)).unwrap(),
        Action::Init
    );

    let mut out = Vec::new();
    let mut input = Cursor::new(b"".to_vec());
    let mut term = Terminal::new(&mut input, &mut out);
    assert!(
        matches!(
            resolve(q, None, Some(&mut term)),
            Err(ResolveError::NeedsAnswer(_))
        ),
        "end of input without an answer behaves like no TTY"
    );
}

#[test]
fn flag_beats_env_and_env_is_used_when_flag_absent() {
    let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let env = |k: &str| (k == "DAVLOG_BOOTSTRAP").then(|| "abort".to_string());
    let none = |_: &str| None;
    assert_eq!(bootstrap_flag(&args(&[]), &none).unwrap(), None);
    let empty = |k: &str| (k == "DAVLOG_BOOTSTRAP").then(String::new);
    assert_eq!(
        bootstrap_flag(&args(&[]), &empty).unwrap(),
        None,
        "an empty variable (compose passes one when unset) means no answer"
    );
    assert_eq!(
        bootstrap_flag(&args(&[]), &env).unwrap(),
        Some(Choice::Abort)
    );
    assert_eq!(
        bootstrap_flag(&args(&["--bootstrap", "clone"]), &env).unwrap(),
        Some(Choice::Clone)
    );
    assert_eq!(
        bootstrap_flag(&args(&["--bootstrap=init"]), &env).unwrap(),
        Some(Choice::Init)
    );
    assert!(bootstrap_flag(&args(&["--bootstrap", "maybe"]), &none).is_err());
    assert!(bootstrap_flag(&args(&["--bootstrap"]), &none).is_err());
}

#[test]
fn clone_populates_worktree_from_local_bare_remote() {
    setup();
    let (_r, url) = remote_with_history();
    let dir = tempfile::tempdir().unwrap();
    let repo = apply(&cfg(dir.path(), Some(&url)), Action::Clone).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("remote.md")).unwrap(),
        "from remote"
    );
    assert_eq!(repo.head_branch().unwrap(), Some("main".to_string()));
    assert!(!repo.is_dirty().unwrap());
}

#[test]
fn clone_refuses_a_non_empty_directory() {
    setup();
    let (_r, url) = remote_with_history();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "mine.md", b"mine");
    assert!(apply(&cfg(dir.path(), Some(&url)), Action::Clone).is_err());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("mine.md")).unwrap(),
        "mine"
    );
}

#[test]
fn clone_without_a_remote_is_an_error() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    assert!(apply(&cfg(dir.path(), None), Action::Clone).is_err());
}

#[test]
fn init_keeps_existing_files_and_adds_the_remote() {
    setup();
    let (_r, url) = bare_remote();
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "mine.md", b"mine");
    let repo = apply(&cfg(dir.path(), Some(&url)), Action::Init).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("mine.md")).unwrap(),
        "mine"
    );
    assert_eq!(repo.head_branch().unwrap(), Some("main".to_string()));
    assert!(
        repo.is_dirty().unwrap(),
        "files stay uncommitted until the first commit"
    );
    repo.with_repository(|r| assert_eq!(r.find_remote("origin").unwrap().url().unwrap(), url));
}

#[test]
fn use_existing_does_not_touch_head() {
    let (dir, _repo) = temp_repo("dev");
    let repo = apply(&cfg(dir.path(), None), Action::UseExisting).unwrap();
    assert_eq!(repo.head_branch().unwrap(), Some("dev".to_string()));
}

#[test]
fn abort_is_not_applied() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    assert!(apply(&cfg(dir.path(), None), Action::Abort).is_err());
}

/// A remote that accepts the connection and never answers must not hold up starting an
/// existing repository: the check against the remote is best-effort and time-limited.
#[test]
fn an_unresponsive_remote_does_not_hold_up_an_existing_repo() {
    use std::net::TcpListener;
    use std::time::{Duration, Instant};
    setup();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "git://127.0.0.1:{}/r.git",
        listener.local_addr().unwrap().port()
    );
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let _ = tx.send(stream);
        }
    });
    let (dir, repo) = temp_repo("main");
    commit(&repo, dir.path(), "a.md", "one", "first");

    let started = Instant::now();
    let situation = inspect(&cfg(dir.path(), Some(&url))).unwrap();
    assert_eq!(situation, Situation::ExistingRepo);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    drop(rx); // closes the silent connections so the abandoned fetch ends
}

/// Builds a scenario afresh: the temporary directories to keep alive, and the config.
type Scenario = Box<dyn Fn() -> (Vec<tempfile::TempDir>, Config)>;

/// The situations that ask a question, each built fresh, with the reason it asks.
fn question_scenarios() -> Vec<(&'static str, Reason, Scenario)> {
    vec![
        (
            "empty directory, remote with history",
            Reason::RemoteHasHistory,
            Box::new(|| {
                let (r, url) = remote_with_history();
                let dir = tempfile::tempdir().unwrap();
                let c = cfg(dir.path(), Some(&url));
                (vec![r, dir], c)
            }),
        ),
        (
            "files but no repository",
            Reason::FilesButNoRepo,
            Box::new(|| {
                let (r, url) = remote_with_history();
                let dir = tempfile::tempdir().unwrap();
                write(dir.path(), "mine.md", b"mine");
                let c = cfg(dir.path(), Some(&url));
                (vec![r, dir], c)
            }),
        ),
        (
            "existing repository without commits, remote with history",
            Reason::RemoteHasHistoryRepoEmpty,
            Box::new(|| {
                let (r, url) = remote_with_history();
                let (dir, _repo) = temp_repo("main");
                let c = cfg(dir.path(), Some(&url));
                (vec![r, dir], c)
            }),
        ),
        (
            "unrelated histories",
            Reason::UnrelatedHistories,
            Box::new(|| {
                let (r, url) = remote_with_history();
                let (dir, repo) = temp_repo("main");
                commit(&repo, dir.path(), "local.md", "local", "local history");
                let c = cfg(dir.path(), Some(&url));
                (vec![r, dir], c)
            }),
        ),
    ]
}

#[test]
fn every_offered_answer_works() {
    setup();
    for (name, expected, scenario) in question_scenarios() {
        let (_dirs, c) = scenario();
        let reason = needs_answer(inspect(&c).unwrap());
        assert_eq!(reason, expected, "{name}");
        let offered = reason.choices();
        assert!(offered.contains(&Choice::Abort), "{name}: {offered:?}");

        // The question lists exactly what is offered.
        let Err(ResolveError::NeedsAnswer(text)) =
            resolve(Situation::NeedsAnswer(reason.clone()), None, None)
        else {
            panic!("{name}: expected a question");
        };
        for word in ["clone", "init", "abort"] {
            let choice = Choice::parse(word).unwrap();
            assert_eq!(
                text.contains(word),
                offered.contains(&choice),
                "{name}: {word} in {text:?}"
            );
        }

        for &choice in offered {
            let (_dirs, c) = scenario();
            let situation = inspect(&c).unwrap();
            let action = resolve(situation, Some(choice), None)
                .unwrap_or_else(|e| panic!("{name}: {choice:?}: {e}"));
            if action == Action::Abort {
                continue;
            }
            apply(&c, action).unwrap_or_else(|e| panic!("{name}: {choice:?}: {e:#}"));
        }
    }
}

#[test]
fn an_answer_that_cannot_work_is_refused_before_anything_happens() {
    let q = Situation::NeedsAnswer(Reason::UnrelatedHistories);
    match resolve(q.clone(), Some(Choice::Clone), None) {
        Err(e @ ResolveError::NeedsAnswer(_)) => {
            let text = e.to_string();
            assert!(text.contains("clone"), "{text}");
            assert!(text.contains("init"), "{text}");
        }
        other => panic!("expected the question again, got {other:?}"),
    }

    // On a terminal, the impossible answer is asked again.
    let mut out = Vec::new();
    let mut input = Cursor::new(b"clone\ninit\n".to_vec());
    let mut term = Terminal::new(&mut input, &mut out);
    assert_eq!(resolve(q, None, Some(&mut term)).unwrap(), Action::Init);
    let shown = String::from_utf8(out).unwrap();
    assert!(shown.contains("Please answer init or abort"), "{shown}");
}

#[test]
fn a_second_start_after_answering_init_does_not_ask_again() {
    setup();
    for (name, _expected, scenario) in question_scenarios() {
        let (_dirs, c) = scenario();
        let situation = inspect(&c).unwrap();
        let Ok(action) = resolve(situation, Some(Choice::Init), None) else {
            continue;
        };
        let repo = apply(&c, action).unwrap();
        // the first start commits what it finds
        let _ = repo.commit_all("startup", &sig());
        assert_eq!(
            inspect(&c).unwrap(),
            Situation::ExistingRepo,
            "{name}: asked again on the next start"
        );
    }
}

#[test]
fn a_different_remote_asks_again() {
    setup();
    let (_r, url) = remote_with_history();
    let (dir, repo) = temp_repo("main");
    commit(&repo, dir.path(), "local.md", "local", "local history");
    let c = cfg(dir.path(), Some(&url));
    let action = resolve(inspect(&c).unwrap(), Some(Choice::Init), None).unwrap();
    apply(&c, action).unwrap();
    assert_eq!(inspect(&c).unwrap(), Situation::ExistingRepo);

    // The answer was about that remote. Another one with unrelated history asks again
    // (here the old remote entry is removed first, as an operator would).
    let (_r2, url2) = remote_with_history();
    repo.with_repository(|r| r.remote_delete("origin").unwrap());
    let reason = needs_answer(inspect(&cfg(dir.path(), Some(&url2))).unwrap());
    assert_eq!(reason, Reason::UnrelatedHistories);
}

#[test]
fn inspecting_an_existing_repo_changes_no_config_or_refs() {
    setup();
    let (_r, url) = remote_with_history();
    let (dir, repo) = temp_repo("main");
    commit(&repo, dir.path(), "local.md", "local", "local history");
    let config_before = std::fs::read(dir.path().join(".git/config")).unwrap();

    let reason = needs_answer(inspect(&cfg(dir.path(), Some(&url))).unwrap());
    assert_eq!(reason, Reason::UnrelatedHistories);

    // An abort here must leave the repository as it was: no remote added, nothing fetched
    // into refs, no FETCH_HEAD.
    assert_eq!(
        std::fs::read(dir.path().join(".git/config")).unwrap(),
        config_before
    );
    repo.with_repository(|r| {
        assert!(r.find_remote("origin").is_err(), "a remote was added");
        let refs: Vec<String> = r
            .references()
            .unwrap()
            .map(|reference| reference.unwrap().name().unwrap().to_string())
            .collect();
        assert_eq!(refs, vec!["refs/heads/main".to_string()]);
    });
    assert!(!dir.path().join(".git/FETCH_HEAD").exists());
}
