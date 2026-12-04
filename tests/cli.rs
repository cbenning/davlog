use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn hash_password_subcommand_prints_a_verifiable_hash() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_davlog"))
        .arg("hash-password")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"s3cret\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let hash = String::from_utf8(out.stdout).unwrap();
    let hash = hash.trim();
    assert!(hash.starts_with("$argon2"), "{hash}");

    // the printed hash works as `auth.password_hash`
    let toml = format!(
        "[server]\nlisten = \"127.0.0.1:0\"\nrepo_path = \"/x\"\n[auth]\nusername = \"u\"\npassword_hash = \"{hash}\"\n"
    );
    assert!(davlog::config::Config::parse(&toml, &|_: &str| None).is_ok());
}

#[test]
fn hash_password_refuses_an_empty_password() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_davlog"))
        .arg("hash-password")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
}

fn davlog() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_davlog"));
    command
        .env("DAVLOG_PASSWORD", "p")
        .env_remove("DAVLOG_BOOTSTRAP")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

#[test]
fn unknown_arguments_are_refused_with_exit_code_2() {
    // A valid config for a directory that needs a bootstrap answer: before unknown
    // arguments were refused, `--bootsrap init` was ignored and this exited with code 10.
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    std::fs::write(data.join("note.md"), "x").unwrap();
    let config = dir.path().join("davlog.toml");
    std::fs::write(
        &config,
        format!(
            "[server]\nlisten = \"127.0.0.1:0\"\nrepo_path = \"{}\"\n[auth]\nusername = \"u\"\n",
            data.display()
        ),
    )
    .unwrap();
    let config = config.to_str().unwrap();

    for (args, named) in [
        (
            &["--config", config, "--bootsrap", "init"][..],
            "--bootsrap",
        ),
        (&["--config", config, "--verbose"], "--verbose"),
        (&["--config", config, "serve"], "serve"),
        (&["hash-password", "--cost"], "--cost"),
        (
            &[
                "maintain-worker",
                "--git-dir",
                "/x",
                "--loose-objects",
                "1",
                "--packs",
                "1",
                "--bogus",
                "1",
            ],
            "--bogus",
        ),
    ] {
        let out = davlog().args(args).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains(named), "{args:?}: {stderr}");
    }
    assert!(
        std::fs::read_dir(&data).unwrap().count() == 1,
        "nothing was created in the data directory"
    );
}

/// A git server that accepts connections and never answers, so a fetch from it hangs.
/// Returns the port and a receiver that yields each accepted connection.
fn silent_git_server() -> (u16, std::sync::mpsc::Receiver<std::net::TcpStream>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let _ = tx.send(stream);
        }
    });
    (port, rx)
}

struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn send(child: &std::process::Child, signal: rustix::process::Signal) {
    let pid = rustix::process::Pid::from_raw(child.id() as i32).unwrap();
    rustix::process::kill_process(pid, signal).unwrap();
}

fn wait_with_timeout(
    child: &mut std::process::Child,
    limit: std::time::Duration,
) -> std::process::ExitStatus {
    let started = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(
            started.elapsed() < limit,
            "davlog did not exit in {limit:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Starts davlog on an existing repository with a dirty file and a remote that never
/// answers, and returns once startup is inside its remote check.
fn start_stuck_in_startup(
    dir: &std::path::Path,
) -> (
    KillOnDrop,
    std::sync::mpsc::Receiver<std::net::TcpStream>,
    std::net::TcpStream,
) {
    let (port, connections) = silent_git_server();
    let repo_path = dir.join("repo");
    drop(davlog::repo::Repo::open_or_init(&repo_path, "main").unwrap());
    std::fs::write(repo_path.join("a.md"), "x").unwrap();
    let config = dir.join("davlog.toml");
    std::fs::write(
        &config,
        format!(
            "[server]\nlisten = \"127.0.0.1:0\"\nrepo_path = \"{}\"\n[auth]\nusername = \"u\"\n[maintenance]\nenabled = false\n[push]\nurl = \"git://127.0.0.1:{port}/r.git\"\nbranch = \"main\"\n",
            repo_path.display()
        ),
    )
    .unwrap();
    let child = davlog()
        .arg("--config")
        .arg(&config)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let child = KillOnDrop(child);
    let held = connections
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect("davlog connected to the remote during startup");
    (child, connections, held)
}

#[test]
fn sigterm_during_startup_is_handled_not_fatal() {
    let dir = tempfile::tempdir().unwrap();
    let (mut child, _connections, _held) = start_stuck_in_startup(dir.path());

    send(&child.0, rustix::process::Signal::TERM);
    let status = wait_with_timeout(&mut child.0, std::time::Duration::from_secs(30));
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        None,
        "davlog was killed by the signal instead of shutting down: {status:?}"
    );
    assert_eq!(status.code(), Some(0), "{status:?}");
    assert!(
        !dir.path().join("repo/.git/index.lock").exists(),
        "a lock was left behind"
    );
}

#[test]
fn a_second_signal_during_startup_exits_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let (mut child, _connections, _held) = start_stuck_in_startup(dir.path());

    // The startup remote check waits up to 5 seconds; a second signal must not.
    send(&child.0, rustix::process::Signal::INT);
    std::thread::sleep(std::time::Duration::from_millis(200));
    let sent = std::time::Instant::now();
    send(&child.0, rustix::process::Signal::INT);
    let status = wait_with_timeout(&mut child.0, std::time::Duration::from_secs(30));
    assert!(
        sent.elapsed() < std::time::Duration::from_secs(3),
        "took {:?}",
        sent.elapsed()
    );
    assert_eq!(status.code(), Some(130), "{status:?}");
}

/// Opens a pseudo-terminal and returns (master, slave).
fn open_pty() -> (std::fs::File, std::fs::File) {
    use std::os::fd::FromRawFd;
    // SAFETY: plain libc calls on a descriptor this function owns; ptsname_r writes into
    // a buffer of the length it is given.
    unsafe {
        let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(master >= 0, "posix_openpt");
        assert_eq!(libc::grantpt(master), 0);
        assert_eq!(libc::unlockpt(master), 0);
        let mut name = [0 as libc::c_char; 128];
        assert_eq!(libc::ptsname_r(master, name.as_mut_ptr(), name.len()), 0);
        let name = std::ffi::CStr::from_ptr(name.as_ptr()).to_str().unwrap();
        let slave = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(name)
            .unwrap();
        (std::fs::File::from_raw_fd(master), slave)
    }
}

#[test]
fn hash_password_on_a_terminal_prompts_without_echo() {
    use std::io::Read;
    use std::sync::{Arc, Mutex};

    let (master, slave) = open_pty();
    let mut child = Command::new(env!("CARGO_BIN_EXE_davlog"))
        .arg("hash-password")
        .stdin(slave.try_clone().unwrap())
        .stderr(slave.try_clone().unwrap())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    drop(slave);

    // Everything the terminal shows: the prompts, and the password if it were echoed.
    let screen = Arc::new(Mutex::new(String::new()));
    let mut reader = master.try_clone().unwrap();
    let shown = screen.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 256];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            shown
                .lock()
                .unwrap()
                .push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    });
    let wait_for = |text: &str, count: usize| {
        let started = std::time::Instant::now();
        while screen.lock().unwrap().matches(text).count() < count {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "no {text:?} on the terminal: {:?}",
                screen.lock().unwrap()
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };

    let mut master = master;
    wait_for("assword", 1);
    master.write_all(b"s3cret\n").unwrap();
    wait_for("assword", 2);
    master.write_all(b"s3cret\n").unwrap();

    let mut hash = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut hash)
        .unwrap();
    assert!(child.wait().unwrap().success());
    let hash = hash.trim();
    assert!(hash.starts_with("$argon2"), "{hash}");
    // The hash accepts the typed password.
    use base64::Engine;
    let auth = davlog::config::AuthConfig {
        username: "u".into(),
        password: davlog::config::PasswordCheck::Argon2(hash.to_string()),
        failed_login_delay: std::time::Duration::ZERO,
    };
    let header = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("u:s3cret")
    );
    // Checked through the public `Authenticator`, as the server does.
    let authenticator = std::sync::Arc::new(davlog::auth::Authenticator::new(auth));
    let accepted = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(authenticator.check(Some(&header)));
    assert!(accepted);
    assert!(
        !screen.lock().unwrap().contains("s3cret"),
        "the password was echoed: {:?}",
        screen.lock().unwrap()
    );
}
