use super::*;
use std::time::Duration;

fn pw_env(key: &str) -> Option<String> {
    (key == "DAVLOG_PASSWORD").then(|| "hunter2".to_string())
}

fn no_env(_: &str) -> Option<String> {
    None
}

const BASE: &str = r#"
[server]
listen = "127.0.0.1:8080"
repo_path = "/srv/notes"

[auth]
username = "notes"
"#;

fn parse(extra: &str) -> Result<Config, ConfigError> {
    Config::parse(&format!("{BASE}\n{extra}"), &pw_env)
}

#[test]
fn defaults_match_design() {
    let cfg = parse("").unwrap();
    assert_eq!(cfg.commit.mode, CommitMode::PerRequest);
    assert!(cfg.commit.wait_for_commit);
    assert_eq!(cfg.limits.max_file_size, Some(100 * 1024 * 1024));
    assert!(cfg.push.is_none());
    assert_eq!(cfg.commit.author_name, crate::brand::DEFAULT_AUTHOR_NAME);
    assert_eq!(cfg.commit.author_email, crate::brand::DEFAULT_AUTHOR_EMAIL);
    assert_eq!(
        cfg.commit.message_template,
        crate::brand::DEFAULT_MESSAGE_TEMPLATE
    );
    assert_eq!(cfg.server.worker_threads, 0);
}

#[test]
fn hardening_defaults() {
    let cfg = parse("").unwrap();
    assert_eq!(
        cfg.auth.failed_login_delay,
        Duration::ZERO,
        "no delay unless asked for"
    );
    assert_eq!(cfg.limits.min_free_space, 100 * 1024 * 1024);
    assert_eq!(cfg.limits.max_repo_size, None);
    assert_eq!(cfg.limits.max_connections, 256);
    assert_eq!(cfg.limits.header_read_timeout, Duration::from_secs(30));
    assert_eq!(cfg.limits.body_idle_timeout, Duration::from_secs(60));
    assert!(cfg.maintenance.enabled);
    assert_eq!(cfg.maintenance.interval, Duration::from_secs(6 * 3600));
    assert_eq!(cfg.maintenance.loose_object_limit, 2000);
    assert_eq!(cfg.maintenance.pack_limit, 20);
}

#[test]
fn hardening_settings_parse() {
    let cfg = Config::parse(
        &format!(
            "{BASE}\nfailed_login_delay = \"250ms\"\n[limits]\nmin_free_space = \"1GiB\"\nmax_repo_size = \"20GiB\"\nmax_connections = 0\nheader_read_timeout = \"5s\"\nbody_idle_timeout = \"10s\"\n[maintenance]\nenabled = false\ninterval = \"1h\"\nloose_object_limit = 50\npack_limit = 3\n"
        ),
        &pw_env,
    )
    .unwrap();
    assert_eq!(cfg.auth.failed_login_delay, Duration::from_millis(250));
    assert_eq!(cfg.limits.min_free_space, 1024 * 1024 * 1024);
    assert_eq!(cfg.limits.max_repo_size, Some(20 * 1024 * 1024 * 1024));
    assert_eq!(cfg.limits.max_connections, 0);
    assert_eq!(cfg.limits.header_read_timeout, Duration::from_secs(5));
    assert!(!cfg.maintenance.enabled);
    assert_eq!(cfg.maintenance.interval, Duration::from_secs(3600));
    assert_eq!(cfg.maintenance.loose_object_limit, 50);
    assert_eq!(cfg.maintenance.pack_limit, 3);
}

#[test]
fn min_free_space_and_max_repo_size_zero_mean_off() {
    let cfg = parse("[limits]\nmin_free_space = \"0\"\nmax_repo_size = \"0\"").unwrap();
    assert_eq!(cfg.limits.min_free_space, 0);
    assert_eq!(cfg.limits.max_repo_size, None);
}

#[test]
fn an_empty_username_or_password_is_rejected() {
    let empty_pw = |k: &str| (k == "DAVLOG_PASSWORD").then(String::new);
    let err = Config::parse(BASE, &empty_pw).unwrap_err();
    assert!(err.to_string().contains("password"), "{err}");

    let err = Config::parse(
        &BASE.replace("username = \"notes\"", "username = \"\""),
        &pw_env,
    )
    .unwrap_err();
    assert!(err.to_string().contains("username"), "{err}");

    let err = Config::parse(&format!("{BASE}\npassword_hash = \"\"\n"), &no_env).unwrap_err();
    assert!(err.to_string().contains("password"), "{err}");

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("pw");
    std::fs::write(&file, "\n").unwrap();
    let toml = format!("{BASE}\npassword_file = \"{}\"\n", file.display());
    let err = Config::parse(&toml, &no_env).unwrap_err();
    assert!(err.to_string().contains("password"), "{err}");
}

#[test]
fn zero_intervals_are_rejected() {
    for (extra, key) in [
        ("[push]\nurl = \"x\"\ninterval = \"0s\"", "push.interval"),
        ("[maintenance]\ninterval = \"0s\"", "maintenance.interval"),
        ("[commit]\ninterval = \"0s\"", "commit.interval"),
    ] {
        let err = parse(extra).unwrap_err();
        assert!(err.to_string().contains(key), "{key}: {err}");
    }
}

#[test]
fn an_empty_commit_author_is_rejected() {
    let err = parse("[commit]\nauthor_name = \" \"").unwrap_err();
    assert!(err.to_string().contains("author_name"), "{err}");
    let err = parse("[commit]\nauthor_email = \"\"").unwrap_err();
    assert!(err.to_string().contains("author_email"), "{err}");
}

#[test]
fn max_file_size_zero_is_unlimited() {
    let cfg = parse("[limits]\nmax_file_size = \"0\"").unwrap();
    assert_eq!(cfg.limits.max_file_size, None);
}

#[test]
fn push_enabled_false_yields_none() {
    let cfg = parse("[push]\nenabled = false\nurl = \"file:///tmp/x\"").unwrap();
    assert!(cfg.push.is_none());
}

#[test]
fn push_section_gets_defaults() {
    let cfg = parse("[push]\nurl = \"file:///tmp/x\"").unwrap();
    let push = cfg.push.unwrap();
    assert_eq!(push.remote, "origin");
    assert_eq!(push.branch, "main");
    assert_eq!(push.interval, Duration::from_secs(600));
    assert_eq!(push.url.as_deref(), Some("file:///tmp/x"));
    assert!(matches!(push.auth, PushAuth::None));
}

#[test]
fn debounce_mode_requires_valid_durations() {
    let cfg =
        parse("[commit]\nmode = \"debounce\"\ndebounce = \"5s\"\nmax_wait = \"60s\"").unwrap();
    assert_eq!(cfg.commit.mode, CommitMode::Debounce);
    assert_eq!(cfg.commit.debounce, Duration::from_secs(5));
    assert_eq!(cfg.commit.max_wait, Duration::from_secs(60));

    let err = parse("[commit]\nmode = \"debounce\"\ndebounce = \"banana\"").unwrap_err();
    assert!(err.to_string().contains("debounce"), "{err}");
}

#[test]
fn env_secret_overrides_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("pw");
    std::fs::write(&file, "from-file\n").unwrap();
    let toml = format!(
        "[server]\nlisten = \"127.0.0.1:1\"\nrepo_path = \"/x\"\n[auth]\nusername = \"u\"\npassword_file = \"{}\"\n",
        file.display()
    );

    let from_file = Config::parse(&toml, &no_env).unwrap();
    match from_file.auth.password {
        PasswordCheck::Plain(s) => assert_eq!(s.expose(), "from-file"),
        other => panic!("unexpected {other:?}"),
    }

    let from_env = Config::parse(&toml, &pw_env).unwrap();
    match from_env.auth.password {
        PasswordCheck::Plain(s) => assert_eq!(s.expose(), "hunter2"),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn password_hash_is_accepted() {
    let toml =
        format!("{BASE}\npassword_hash = \"$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHQ$abc\"\n");
    let cfg = Config::parse(&toml, &no_env).unwrap();
    assert!(matches!(cfg.auth.password, PasswordCheck::Argon2(_)));
}

#[test]
fn missing_password_is_error() {
    let err = Config::parse(BASE, &no_env).unwrap_err();
    assert!(err.to_string().contains("password"), "{err}");
}

#[test]
fn secret_debug_is_redacted() {
    let s = Secret::new("hunter2".to_string());
    assert!(!format!("{s:?}").contains("hunter2"));
}

#[test]
fn unknown_key_is_rejected() {
    let err = parse("[commit]\nmodee = \"debounce\"").unwrap_err();
    assert!(err.to_string().contains("modee"), "{err}");
}

#[test]
fn git_config_table_parses() {
    let cfg = parse("[git.config]\n\"core.autocrlf\" = \"false\"\n\"user.name\" = \"x\"").unwrap();
    assert_eq!(cfg.git.config.get("core.autocrlf").unwrap(), "false");
    assert_eq!(cfg.git.config.len(), 2);
}

#[test]
fn git_config_rejects_remote_and_bare_keys() {
    for key in ["remote.origin.url", "core.bare", "core.worktree", "nodot"] {
        let err = parse(&format!("[git.config]\n\"{key}\" = \"v\"")).unwrap_err();
        assert!(err.to_string().contains(key), "{key}: {err}");
    }
}

#[test]
fn push_ssh_requires_known_hosts() {
    let err = parse("[push]\nurl = \"git@h:r.git\"\nssh_key = \"/k\"").unwrap_err();
    assert!(err.to_string().contains("known_hosts"), "{err}");
}

#[test]
fn push_ssh_and_token_together_is_error() {
    let err =
        parse("[push]\nurl = \"x\"\nssh_key = \"/k\"\nknown_hosts = \"/kh\"\ntoken_file = \"/t\"")
            .unwrap_err();
    assert!(err.to_string().contains("ssh_key"), "{err}");
}

#[test]
fn email_section_parses() {
    let cfg = parse(
        r#"
[notify]
rate_limit = "12h"

[[notify.email]]
smtp_host = "smtp.example.com"
smtp_port = 587
tls = "starttls"
username = "alerts@example.com"
from = "davlog <alerts@example.com>"
to = ["me@example.com"]
"#,
    )
    .unwrap_err();
    // no SMTP password configured anywhere: must be an error naming it
    assert!(cfg.to_string().contains("smtp"), "{cfg}");

    let env =
        |k: &str| (k == "DAVLOG_SMTP_PASSWORD" || k == "DAVLOG_PASSWORD").then(|| "p".to_string());
    let cfg = Config::parse(
        &format!(
            "{BASE}\n[notify]\nrate_limit = \"12h\"\n[[notify.email]]\nsmtp_host = \"smtp.example.com\"\nsmtp_port = 587\ntls = \"starttls\"\nusername = \"a\"\nfrom = \"d <a@x>\"\nto = [\"me@example.com\"]\n"
        ),
        &env,
    )
    .unwrap();
    assert_eq!(cfg.notify.rate_limit, Duration::from_secs(12 * 3600));
    assert_eq!(cfg.notify.email.len(), 1);
    assert_eq!(cfg.notify.email[0].tls, EmailTls::Starttls);
}

fn email(extra: &str) -> String {
    format!(
        "[[notify.email]]\nsmtp_host = \"smtp.example.com\"\nfrom = \"d <a@x>\"\nto = [\"me@example.com\"]\n{extra}\n"
    )
}

#[test]
fn an_author_that_git_rejects_is_refused() {
    // libgit2 refuses angle brackets in a signature, so every commit would fail.
    let err = parse("[commit]\nauthor_email = \"<a@b>\"").unwrap_err();
    assert!(err.to_string().contains("author"), "{err}");
    let err = parse("[commit]\nauthor_name = \"a > b\"").unwrap_err();
    assert!(err.to_string().contains("author"), "{err}");
}

#[test]
fn smtp_credentials_are_optional() {
    let cfg = parse(&email("tls = \"none\"").replace("smtp.example.com", "relay.lan")).unwrap();
    assert!(cfg.notify.email[0].credentials.is_none());
    assert_eq!(cfg.notify.email[0].smtp_port, 25);
}

#[test]
fn smtp_username_and_password_come_together() {
    let err = parse(&email("username = \"a\"")).unwrap_err();
    assert!(err.to_string().contains("smtp password"), "{err}");

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("smtp");
    std::fs::write(&file, "s\n").unwrap();
    let err = parse(&email(&format!("password_file = \"{}\"", file.display()))).unwrap_err();
    assert!(err.to_string().contains("username"), "{err}");

    let cfg = parse(&email(&format!(
        "username = \"a\"\npassword_file = \"{}\"",
        file.display()
    )))
    .unwrap();
    let creds = cfg.notify.email[0].credentials.as_ref().unwrap();
    assert_eq!(creds.username, "a");
    assert_eq!(creds.password.expose(), "s");
}

#[test]
fn smtp_credentials_without_tls_are_refused_unless_the_relay_is_local() {
    let env =
        |k: &str| (k == "DAVLOG_PASSWORD" || k == "DAVLOG_SMTP_PASSWORD").then(|| "p".to_string());
    let with_host = |host: &str| {
        format!(
            "{BASE}\n{}",
            email("tls = \"none\"\nusername = \"a\"").replace("smtp.example.com", host)
        )
    };
    let err = Config::parse(&with_host("smtp.example.com"), &env).unwrap_err();
    assert!(err.to_string().contains("tls"), "{err}");
    assert!(!err.to_string().contains("\"p\""), "{err}");
    for host in ["localhost", "127.0.0.1", "::1", "[::1]", "LOCALHOST"] {
        Config::parse(&with_host(host), &env).unwrap_or_else(|e| panic!("{host}: {e}"));
    }
    // Encrypted transports may use credentials with any host.
    Config::parse(
        &format!("{BASE}\n{}", email("tls = \"starttls\"\nusername = \"a\"")),
        &env,
    )
    .unwrap();
}

#[test]
fn the_smtp_password_env_var_needs_a_single_entry_to_go_to() {
    let env =
        |k: &str| (k == "DAVLOG_PASSWORD" || k == "DAVLOG_SMTP_PASSWORD").then(|| "p".to_string());
    // Two entries with a username: the env var cannot say which one it is for.
    let two = format!(
        "{BASE}\n{}{}",
        email("username = \"a\""),
        email("username = \"b\"")
    );
    let err = Config::parse(&two, &env).unwrap_err();
    assert!(err.to_string().contains("DAVLOG_SMTP_PASSWORD"), "{err}");

    // A second entry without credentials (a local relay) does not take it.
    let mixed = format!(
        "{BASE}\n{}{}",
        email("username = \"a\""),
        email("tls = \"none\"").replace("smtp.example.com", "relay.lan")
    );
    let cfg = Config::parse(&mixed, &env).unwrap();
    assert_eq!(
        cfg.notify.email[0]
            .credentials
            .as_ref()
            .unwrap()
            .password
            .expose(),
        "p"
    );
    assert!(cfg.notify.email[1].credentials.is_none());
}

#[test]
fn env_secrets_are_trimmed_like_file_secrets() {
    let env = |k: &str| match k {
        "DAVLOG_PASSWORD" => Some("pw\r\n".to_string()),
        "DAVLOG_PUSH_TOKEN" => Some("tok\n".to_string()),
        _ => None,
    };
    let cfg = Config::parse(
        &format!("{BASE}\n[push]\nurl = \"https://example.com/r.git\"\n"),
        &env,
    )
    .unwrap();
    match cfg.auth.password {
        PasswordCheck::Plain(s) => assert_eq!(s.expose(), "pw"),
        other => panic!("unexpected {other:?}"),
    }
    match cfg.push.unwrap().auth {
        PushAuth::Token { token } => assert_eq!(token.expose(), "tok"),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn secret_files_inside_the_repository_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let inside = repo.join("secret");
    std::fs::write(&inside, "s\n").unwrap();
    // The same file through `..`, which a plain prefix check would miss.
    let dotted = repo.join("sub").join("..").join("secret");
    let base = format!(
        "[server]\nlisten = \"127.0.0.1:1\"\nrepo_path = \"{}\"\n[auth]\nusername = \"u\"\n",
        repo.display()
    );
    let cases = [
        (
            "auth.password_file",
            format!("password_file = \"{}\"\n", inside.display()),
        ),
        (
            "auth.password_file",
            format!("password_file = \"{}\"\n", dotted.display()),
        ),
        (
            "push.token_file",
            format!(
                "[push]\nurl = \"https://h/r.git\"\ntoken_file = \"{}\"\n",
                inside.display()
            ),
        ),
        (
            "push.ssh_key",
            format!(
                "[push]\nurl = \"ssh://h/r.git\"\nssh_key = \"{}\"\nknown_hosts = \"/kh\"\n",
                inside.display()
            ),
        ),
        (
            "push.known_hosts",
            format!(
                "[push]\nurl = \"ssh://h/r.git\"\nssh_key = \"/k\"\nknown_hosts = \"{}\"\n",
                inside.display()
            ),
        ),
        (
            "notify.email[0].password_file",
            email(&format!(
                "username = \"a\"\npassword_file = \"{}\"",
                inside.display()
            )),
        ),
    ];
    for (key, extra) in cases {
        let err = Config::parse(&format!("{base}{extra}"), &pw_env).unwrap_err();
        assert!(err.to_string().contains(key), "{key}: {err}");
        assert!(err.to_string().contains("repo_path"), "{key}: {err}");
    }

    // A file next to the repository is fine.
    let outside = dir.path().join("pw");
    std::fs::write(&outside, "s\n").unwrap();
    Config::parse(
        &format!("{base}password_file = \"{}\"\n", outside.display()),
        &no_env,
    )
    .unwrap();
}

#[test]
fn a_zero_rate_limit_is_refused() {
    let err = parse("[notify]\nrate_limit = \"0s\"").unwrap_err();
    assert!(err.to_string().contains("notify.rate_limit"), "{err}");
}

#[test]
fn a_push_url_with_a_password_is_refused_without_echoing_it() {
    for url in [
        "https://me:ghp_s3cret@github.com/me/notes.git",
        "ssh://me:s3cret@host/notes.git",
        "me:s3cret@host:notes.git",
    ] {
        let err = parse(&format!(
            "[push]\nurl = \"{url}\"\nssh_key = \"/k\"\nknown_hosts = \"/kh\""
        ))
        .unwrap_err();
        assert!(err.to_string().contains("password"), "{url}: {err}");
        assert!(!err.to_string().contains("s3cret"), "{url}: {err}");
    }
    // A user name alone is fine.
    parse("[push]\nurl = \"https://me@github.com/me/notes.git\"").unwrap();
}

#[test]
fn an_ssh_push_url_needs_an_ssh_key() {
    for url in [
        "git@github.com:me/notes.git",
        "ssh://git@host/notes.git",
        "host:notes.git",
    ] {
        let err = parse(&format!("[push]\nurl = \"{url}\"")).unwrap_err();
        assert!(err.to_string().contains("ssh_key"), "{url}: {err}");
    }
    for url in [
        "https://github.com/me/notes.git",
        "file:///srv/backup.git",
        "/srv/backup.git",
        "git://127.0.0.1/r.git",
    ] {
        parse(&format!("[push]\nurl = \"{url}\"")).unwrap_or_else(|e| panic!("{url}: {e}"));
    }
}

#[test]
fn invalid_push_branch_and_remote_names_are_refused() {
    for branch in ["a*b", "a:b", "a..b", "", "-x", "a b", "HEAD"] {
        let err = parse(&format!(
            "[push]\nurl = \"/srv/b.git\"\nbranch = \"{branch}\""
        ))
        .unwrap_err();
        assert!(err.to_string().contains("push.branch"), "{branch:?}: {err}");
    }
    parse("[push]\nurl = \"/srv/b.git\"\nbranch = \"notes/main\"").unwrap();
    let err = parse("[push]\nurl = \"/srv/b.git\"\nremote = \"a b\"").unwrap_err();
    assert!(err.to_string().contains("push.remote"), "{err}");
}

#[test]
fn git_config_include_keys_are_refused() {
    for key in ["include.path", "INCLUDE.path", "includeIf.gitdir:/x/.path"] {
        let err = parse(&format!("[git.config]\n\"{key}\" = \"v\"")).unwrap_err();
        assert!(err.to_string().contains(key), "{key}: {err}");
    }
}

#[test]
fn the_password_env_var_overriding_the_config_is_logged() {
    use std::sync::{Arc, Mutex};
    #[derive(Clone)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let buf = Buf(Arc::new(Mutex::new(Vec::new())));
    let writer = buf.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        Config::parse(
            &format!(
                "{BASE}\npassword_hash = \"$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHQ$abc\"\n"
            ),
            &pw_env,
        )
        .unwrap();
    });
    let logged = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert!(logged.contains("DAVLOG_PASSWORD"), "{logged}");
    assert!(logged.contains("password_hash"), "{logged}");
    assert!(!logged.contains("hunter2"), "{logged}");
}

#[test]
fn example_config_parses() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config.example.toml");
    let env =
        |k: &str| (k == "DAVLOG_PASSWORD" || k == "DAVLOG_SMTP_PASSWORD").then(|| "p".to_string());
    Config::load(&path, &env).unwrap();
}
