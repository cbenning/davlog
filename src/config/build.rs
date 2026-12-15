//! One function per config section: defaults, secrets and validation.

use std::time::Duration;

use super::checks::{is_loopback_host, push_url_is_ssh, validate_git_key};
use super::raw::{
    RawAuth, RawCommit, RawEmail, RawGit, RawLimits, RawMaintenance, RawNotify, RawPush, RawServer,
};
use super::secrets::{Env, env_secret, file_secret};
use super::types::*;
use super::{ConfigError, Secret, invalid};
use crate::brand;

const DEFAULT_MAX_FILE_SIZE: u64 = 100 * 1024 * 1024;
const DEFAULT_MIN_FREE_SPACE: u64 = 100 * 1024 * 1024;
const DEFAULT_MAX_CONNECTIONS: usize = 256;

pub(super) fn build_server(s: RawServer) -> ServerConfig {
    ServerConfig {
        listen: s.listen,
        repo_path: s.repo_path,
        worker_threads: s.worker_threads,
    }
}

pub(super) fn build_limits(l: RawLimits) -> LimitsConfig {
    LimitsConfig {
        max_file_size: match l.max_file_size.map(|b| b.as_u64()) {
            None => Some(DEFAULT_MAX_FILE_SIZE),
            Some(0) => None,
            Some(n) => Some(n),
        },
        min_free_space: l
            .min_free_space
            .map_or(DEFAULT_MIN_FREE_SPACE, |b| b.as_u64()),
        max_repo_size: l.max_repo_size.map(|b| b.as_u64()).filter(|n| *n > 0),
        max_connections: l.max_connections.unwrap_or(DEFAULT_MAX_CONNECTIONS),
        header_read_timeout: l.header_read_timeout.unwrap_or(Duration::from_secs(30)),
        body_idle_timeout: l.body_idle_timeout.unwrap_or(Duration::from_secs(60)),
    }
}

pub(super) fn build_auth(a: RawAuth, env: Env) -> Result<AuthConfig, ConfigError> {
    let password = if let Some(secret) = env_secret(env, "PASSWORD") {
        // The variable wins, which is easy to forget once a hash is in the config.
        if a.password_hash.is_some() {
            tracing::warn!(
                "{}_PASSWORD is set, so auth.password_hash is ignored",
                brand::ENV_PREFIX
            );
        } else if a.password_file.is_some() {
            tracing::info!(
                "{}_PASSWORD is set, so auth.password_file is ignored",
                brand::ENV_PREFIX
            );
        }
        PasswordCheck::Plain(secret)
    } else {
        match (&a.password_file, a.password_hash) {
            (Some(_), Some(_)) => {
                return invalid("auth.password_file and auth.password_hash are both set");
            }
            (Some(path), None) => PasswordCheck::Plain(file_secret(path)?),
            (None, Some(hash)) => PasswordCheck::Argon2(hash),
            (None, None) => {
                return invalid(format!(
                    "no auth password: set auth.password_file, auth.password_hash or {}_PASSWORD",
                    brand::ENV_PREFIX
                ));
            }
        }
    };
    if a.username.trim().is_empty() {
        return invalid("auth.username must not be empty");
    }
    match &password {
        PasswordCheck::Plain(secret) if secret.expose().is_empty() => {
            return invalid("the auth password must not be empty");
        }
        PasswordCheck::Argon2(hash) if hash.trim().is_empty() => {
            return invalid("auth.password_hash must not be empty");
        }
        _ => {}
    }
    Ok(AuthConfig {
        username: a.username,
        password,
        failed_login_delay: a.failed_login_delay.unwrap_or(Duration::ZERO),
    })
}

pub(super) fn build_commit(c: RawCommit) -> Result<CommitConfig, ConfigError> {
    let d = CommitConfig::default();
    let commit = CommitConfig {
        mode: c.mode.unwrap_or(d.mode),
        debounce: c.debounce.unwrap_or(d.debounce),
        max_wait: c.max_wait.unwrap_or(d.max_wait),
        interval: c.interval.unwrap_or(d.interval),
        author_name: c.author_name.unwrap_or(d.author_name),
        author_email: c.author_email.unwrap_or(d.author_email),
        message_template: c.message_template.unwrap_or(d.message_template),
        wait_for_commit: c.wait_for_commit.unwrap_or(d.wait_for_commit),
    };
    if commit.interval.is_zero() {
        return invalid("commit.interval must be greater than zero");
    }
    if commit.author_name.trim().is_empty() {
        return invalid("commit.author_name must not be empty");
    }
    if commit.author_email.trim().is_empty() {
        return invalid("commit.author_email must not be empty");
    }
    // libgit2 refuses some names (angle brackets, for one); find out now rather than at
    // the first commit.
    if let Err(e) = git2::Signature::now(&commit.author_name, &commit.author_email) {
        return invalid(format!(
            "commit.author_name and commit.author_email are not a valid git author: {}",
            e.message()
        ));
    }
    Ok(commit)
}

pub(super) fn build_git(g: RawGit) -> Result<GitConfig, ConfigError> {
    for key in g.config.keys() {
        validate_git_key(key)?;
    }
    Ok(GitConfig { config: g.config })
}

pub(super) fn build_maintenance(m: RawMaintenance) -> Result<MaintenanceConfig, ConfigError> {
    if m.interval.is_some_and(|d| d.is_zero()) {
        return invalid("maintenance.interval must be greater than zero");
    }
    Ok(MaintenanceConfig {
        enabled: m.enabled.unwrap_or(true),
        interval: m.interval.unwrap_or(Duration::from_secs(6 * 3600)),
        loose_object_limit: m.loose_object_limit.unwrap_or(2000),
        pack_limit: m.pack_limit.unwrap_or(20),
    })
}

pub(super) fn build_notify(n: RawNotify, env: Env) -> Result<NotifyConfig, ConfigError> {
    // Zero would turn the rate limit off and send an alert on every check.
    if n.rate_limit.is_some_and(|d| d.is_zero()) {
        return invalid("notify.rate_limit must be greater than zero");
    }
    // The variable holds one password, so it may only go to one entry.
    let env_smtp = env_secret(env, "SMTP_PASSWORD");
    let with_username = n.email.iter().filter(|e| e.username.is_some()).count();
    if env_smtp.is_some() && with_username > 1 {
        return invalid(format!(
            "{}_SMTP_PASSWORD is set, but {with_username} [[notify.email]] entries have a username, so it is unclear which one it is for; give each its own password_file",
            brand::ENV_PREFIX
        ));
    }
    let email = n
        .email
        .into_iter()
        .enumerate()
        .map(|(i, e)| build_email(i, e, env_smtp.as_ref()))
        .collect::<Result<_, _>>()?;
    Ok(NotifyConfig {
        rate_limit: n.rate_limit.unwrap_or(Duration::from_secs(24 * 3600)),
        email,
    })
}

/// One `[[notify.email]]` entry; `i` is its position, for error messages.
pub(super) fn build_email(
    i: usize,
    e: RawEmail,
    env_smtp: Option<&Secret>,
) -> Result<EmailConfig, ConfigError> {
    let credentials = match (e.username, &e.password_file) {
        (None, None) => None,
        (None, Some(_)) => {
            return invalid(format!(
                "notify.email[{i}]: password_file is set but username is not"
            ));
        }
        (Some(username), file) => {
            let password = match (env_smtp, file) {
                (Some(s), _) => s.clone(),
                (None, Some(path)) => file_secret(path)?,
                (None, None) => {
                    return invalid(format!(
                        "notify.email[{i}]: smtp password missing for username {username:?}: set password_file or {}_SMTP_PASSWORD, or remove username for a relay that needs no login",
                        brand::ENV_PREFIX
                    ));
                }
            };
            if username.trim().is_empty() || password.expose().is_empty() {
                return invalid(format!(
                    "notify.email[{i}]: the smtp username and password must not be empty"
                ));
            }
            Some(SmtpCredentials { username, password })
        }
    };
    if e.to.is_empty() {
        return invalid(format!("notify.email[{i}]: `to` must not be empty"));
    }
    let tls = e.tls.unwrap_or(EmailTls::Starttls);
    // lettre sends AUTH whenever it has credentials, encrypted or not.
    if tls == EmailTls::None && credentials.is_some() && !is_loopback_host(&e.smtp_host) {
        return invalid(format!(
            "notify.email[{i}]: tls = \"none\" would send the smtp password unencrypted to {}; use starttls or implicit, or drop the login (allowed without tls only for a relay on localhost)",
            e.smtp_host
        ));
    }
    let smtp_port = e.smtp_port.unwrap_or(match tls {
        EmailTls::Starttls => 587,
        EmailTls::Implicit => 465,
        EmailTls::None => 25,
    });
    Ok(EmailConfig {
        smtp_host: e.smtp_host,
        smtp_port,
        tls,
        credentials,
        from: e.from,
        to: e.to,
    })
}

pub(super) fn build_push(p: RawPush, env: Env) -> Result<PushConfig, ConfigError> {
    let env_token = env_secret(env, "PUSH_TOKEN");
    if p.ssh_key.is_some() && (env_token.is_some() || p.token_file.is_some()) {
        return invalid("push.ssh_key and a push token are both set: choose one");
    }
    let token = match env_token {
        Some(s) => Some(s),
        None => p.token_file.as_deref().map(file_secret).transpose()?,
    };
    let auth = match (p.ssh_key, token) {
        (Some(_), Some(_)) => unreachable!("checked above"),
        (Some(path), None) => {
            let Some(known_hosts) = p.known_hosts else {
                return invalid("push.known_hosts is required with push.ssh_key");
            };
            let passphrase = match env_secret(env, "PUSH_SSH_PASSPHRASE") {
                Some(s) => Some(s),
                None => p
                    .ssh_passphrase_file
                    .as_deref()
                    .map(file_secret)
                    .transpose()?,
            };
            PushAuth::SshKey {
                path,
                passphrase,
                known_hosts,
            }
        }
        (None, Some(token)) => PushAuth::Token { token },
        (None, None) => PushAuth::None,
    };
    let interval = p.interval.unwrap_or(Duration::from_secs(600));
    if interval.is_zero() {
        return invalid("push.interval must be greater than zero");
    }
    if let Some(url) = &p.url
        && push_url_is_ssh(url)?
        && !matches!(auth, PushAuth::SshKey { .. })
    {
        // Without a key there is no known_hosts either, and libgit2 would fall back to
        // the host's own ~/.ssh/known_hosts.
        return invalid("push.url is an SSH url, which needs push.ssh_key and push.known_hosts");
    }
    let remote = p.remote.unwrap_or_else(|| "origin".to_string());
    if !git2::Remote::is_valid_name(&remote) {
        return invalid(format!("push.remote {remote:?} is not a valid remote name"));
    }
    // The branch goes into the push refspec, where `*` or `:` would change its meaning.
    let branch = p.branch.unwrap_or_else(|| "main".to_string());
    if !git2::Branch::name_is_valid(&branch).unwrap_or(false) {
        return invalid(format!("push.branch {branch:?} is not a valid branch name"));
    }
    Ok(PushConfig {
        remote,
        url: p.url,
        branch,
        interval,
        auth,
    })
}
