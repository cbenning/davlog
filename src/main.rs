use std::future::Future;
use std::io::{BufRead, IsTerminal, Write};
use std::process::ExitCode;
use std::time::Duration;

use davlog::app::{self, AppError, AppExit, Options};
use davlog::bootstrap::{Terminal, bootstrap_flag};
use davlog::brand;
use davlog::config::Config;

/// How long to wait before exiting with the "needs an answer" code, so a container
/// restart loop does not flood the logs.
const NEEDS_ANSWER_DELAY: Duration = Duration::from_secs(5);

fn usage() -> String {
    format!(
        "{name} {version}\n\n\
         Usage: {name} [--config <path>] [--bootstrap clone|init|abort]\n\
         \x20      {name} hash-password     (prompts for a password, or reads stdin; prints an argon2 hash)\n\n\
         \x20 --config <path>      configuration file (default {config})\n\
         \x20 --bootstrap <choice> answer the first-start question without a prompt\n\
         \x20                      (or set {env}_BOOTSTRAP)\n\
         \x20 -h, --help           show this help\n",
        name = brand::NAME,
        version = env!("CARGO_PKG_VERSION"),
        config = brand::DEFAULT_CONFIG_PATH,
        env = brand::ENV_PREFIX,
    )
}

fn config_path(args: &[String]) -> Result<String, String> {
    let mut path = brand::DEFAULT_CONFIG_PATH.to_string();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--config" {
            path = iter.next().ok_or("--config needs a path")?.clone();
        } else if let Some(v) = arg.strip_prefix("--config=") {
            path = v.to_string();
        }
    }
    Ok(path)
}

/// Refuses arguments the server does not know. Ignoring them would turn a typo such as
/// `--bootsrap init` into a start without the answer the operator meant to give.
fn check_server_args(args: &[String]) -> Result<(), String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--config" | "--bootstrap" => {
                if iter.next().is_none() {
                    return Err(format!("{arg} needs a value"));
                }
            }
            "-h" | "--help" => {}
            a if a.starts_with("--config=") || a.starts_with("--bootstrap=") => {}
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok(())
}

fn init_tracing(default_filter: &str) {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_filter)),
        )
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();
}

/// Installs the SIGTERM and SIGINT handlers now and returns a future that completes on the
/// first of them. The handlers must exist before startup begins: until then a signal
/// gets the default action, which kills the process in the middle of a commit or a clone.
/// A signal during startup is held until the server is ready to shut down. A second
/// signal exits at once, so Ctrl-C still works while startup waits on a slow remote or
/// on the bootstrap prompt. Needs a tokio runtime context.
fn termination_signal() -> std::io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let (first_tx, first_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let mut first = Some(first_tx);
        loop {
            let signal = tokio::select! {
                _ = term.recv() => libc::SIGTERM,
                _ = int.recv() => libc::SIGINT,
            };
            let Some(first) = first.take() else {
                eprintln!(
                    "{}: second stop signal; exiting without finishing the shutdown",
                    brand::NAME
                );
                std::process::exit(128 + signal);
            };
            let _ = first.send(());
        }
    });
    Ok(async move {
        let _ = first_rx.await;
    })
}

/// Turns terminal echo off for as long as it lives.
struct NoEcho {
    saved: rustix::termios::Termios,
}

impl NoEcho {
    fn new() -> std::io::Result<NoEcho> {
        use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
        let stdin = std::io::stdin();
        let saved = tcgetattr(&stdin)?;
        let mut quiet = saved.clone();
        quiet.local_modes.remove(LocalModes::ECHO);
        tcsetattr(&stdin, OptionalActions::Now, &quiet)?;
        Ok(NoEcho { saved })
    }
}

impl Drop for NoEcho {
    fn drop(&mut self) {
        let _ = rustix::termios::tcsetattr(
            std::io::stdin(),
            rustix::termios::OptionalActions::Now,
            &self.saved,
        );
    }
}

/// Asks for a password on the terminal without showing it, twice so that a typo does not
/// end up in the hash. The prompts go to stderr, so stdout holds only the hash.
fn prompt_password() -> Result<String, String> {
    let read = |prompt: &str| -> Result<String, String> {
        let _quiet = NoEcho::new().map_err(|e| format!("could not turn off terminal echo: {e}"))?;
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        let result = std::io::stdin().lock().read_line(&mut line);
        // The Enter key was not echoed either.
        eprintln!();
        result.map_err(|e| format!("could not read the password: {e}"))?;
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    };
    let password = read("Password: ")?;
    if password.is_empty() {
        return Ok(password);
    }
    if read("Same password again: ")? != password {
        return Err("the passwords do not match".to_string());
    }
    Ok(password)
}

/// `davlog hash-password`: read a password, print an argon2 hash for
/// `auth.password_hash`. On a terminal it prompts without echo; otherwise it reads stdin
/// to the end, so `printf '%s' pw | davlog hash-password` works.
fn hash_password_command(args: &[String]) -> ExitCode {
    if let Some(arg) = args.first() {
        eprintln!(
            "{}: unknown argument {arg:?}: hash-password takes none\n\n{}",
            brand::NAME,
            usage()
        );
        return ExitCode::from(2);
    }
    let input = if std::io::stdin().is_terminal() {
        match prompt_password() {
            Ok(password) => password,
            Err(message) => {
                eprintln!("{}: {message}", brand::NAME);
                return ExitCode::FAILURE;
            }
        }
    } else {
        let mut input = String::new();
        if std::io::Read::read_to_string(&mut std::io::stdin(), &mut input).is_err() {
            eprintln!("{}: could not read the password from stdin", brand::NAME);
            return ExitCode::FAILURE;
        }
        input
    };
    let password = input.trim_end_matches(['\r', '\n']);
    if password.is_empty() {
        eprintln!("{}: the password is empty", brand::NAME);
        return ExitCode::FAILURE;
    }
    match davlog::auth::hash_password(password) {
        Ok(hash) => {
            println!("{hash}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{}: could not hash the password: {e}", brand::NAME);
            ExitCode::FAILURE
        }
    }
}

/// `davlog maintain-worker --git-dir <dir> --loose-objects <n> --packs <n>`: repack one
/// repository and print the result as JSON. The server runs this as a child process.
fn maintain_worker_command(args: &[String]) -> ExitCode {
    let mut git_dir = None;
    let mut loose_objects = None;
    let mut packs = None;
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let value = it.next();
        match (flag.as_str(), value) {
            ("--git-dir", Some(v)) => git_dir = Some(std::path::PathBuf::from(v)),
            ("--loose-objects", Some(v)) => loose_objects = v.parse::<usize>().ok(),
            ("--packs", Some(v)) => packs = v.parse::<usize>().ok(),
            _ => {
                eprintln!(
                    "{}: maintain-worker: unknown or incomplete argument {flag:?}",
                    brand::NAME
                );
                return ExitCode::from(2);
            }
        }
    }
    let (Some(git_dir), Some(loose_objects), Some(packs)) = (git_dir, loose_objects, packs) else {
        eprintln!(
            "usage: {} maintain-worker --git-dir <dir> --loose-objects <n> --packs <n>",
            brand::NAME
        );
        return ExitCode::from(2);
    };
    let limits = davlog::repo::MaintenanceLimits {
        loose_objects,
        packs,
    };
    match davlog::repo::run_maintenance_worker(&git_dir, &limits) {
        Ok(report) => {
            println!(
                "{}",
                serde_json::to_string(&report).expect("serialise the report")
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("maintain-worker") {
        // The server keeps the worker's stderr and shows it if the repack fails; warnings
        // are enough there.
        init_tracing("warn");
        return maintain_worker_command(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("hash-password") {
        return hash_password_command(&args[1..]);
    }
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{}", usage());
        return ExitCode::SUCCESS;
    }
    if let Err(message) = check_server_args(&args) {
        eprintln!("{}: {message}\n\n{}", brand::NAME, usage());
        return ExitCode::from(2);
    }

    init_tracing("info");

    let env = |key: &str| std::env::var(key).ok();
    let setup = (|| -> Result<_, String> {
        let path = config_path(&args)?;
        let cfg = Config::load(std::path::Path::new(&path), &env).map_err(|e| e.to_string())?;
        let flag = bootstrap_flag(&args, &env).map_err(|e| format!("{e:#}"))?;
        Ok((cfg, flag))
    })();
    let (cfg, flag) = match setup {
        Ok(pair) => pair,
        Err(message) => {
            eprintln!("{}: {message}\n\n{}", brand::NAME, usage());
            return ExitCode::from(2);
        }
    };

    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    if cfg.server.worker_threads > 0 {
        builder.worker_threads(cfg.server.worker_threads);
    }
    let runtime = builder.build().expect("build tokio runtime");
    let shutdown = {
        let _context = runtime.enter();
        match termination_signal() {
            Ok(shutdown) => shutdown,
            Err(e) => {
                eprintln!("{}: could not install signal handlers: {e}", brand::NAME);
                return ExitCode::FAILURE;
            }
        }
    };

    let options = Options {
        bootstrap: flag,
        extra_notifiers: Vec::new(),
    };
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let outcome = runtime.block_on(async {
        if interactive {
            let stdin = std::io::stdin();
            let mut input = stdin.lock();
            let mut output = std::io::stdout();
            let mut terminal = Terminal::new(&mut input, &mut output);
            app::run(cfg, options, Some(&mut terminal), shutdown).await
        } else {
            app::run(cfg, options, None, shutdown).await
        }
    });

    // a git call stuck on an unresponsive remote must not keep the process alive
    runtime.shutdown_timeout(Duration::from_secs(3));

    match outcome {
        Ok(AppExit::Clean) => ExitCode::SUCCESS,
        Ok(AppExit::Aborted) => {
            eprintln!(
                "{}: aborted at the bootstrap question; nothing was changed",
                brand::NAME
            );
            ExitCode::SUCCESS
        }
        Err(e @ AppError::NeedsAnswer(_)) => {
            eprintln!("{e}");
            std::thread::sleep(NEEDS_ANSWER_DELAY);
            ExitCode::from(e.exit_code() as u8)
        }
        Err(e) => {
            eprintln!("{}: {e}", brand::NAME);
            ExitCode::from(e.exit_code() as u8)
        }
    }
}
