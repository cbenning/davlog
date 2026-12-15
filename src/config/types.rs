//! The validated configuration, as the rest of the program reads it.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;

use super::Secret;
use crate::brand;

#[derive(Debug, Clone)]
pub struct Config {
    pub server: ServerConfig,
    pub limits: LimitsConfig,
    pub auth: AuthConfig,
    pub commit: CommitConfig,
    pub push: Option<PushConfig>,
    pub git: GitConfig,
    pub maintenance: MaintenanceConfig,
    pub notify: NotifyConfig,
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub listen: SocketAddr,
    pub repo_path: PathBuf,
    /// 0 means one worker per CPU.
    pub worker_threads: usize,
}

#[derive(Debug, Clone)]
pub struct LimitsConfig {
    /// `None` means unlimited.
    pub max_file_size: Option<u64>,
    /// Writes that add data get 507 when the disk has less free space than this. 0 = off.
    pub min_free_space: u64,
    /// Writes that add data get 507 when the working tree plus `.git` is bigger than this.
    pub max_repo_size: Option<u64>,
    /// Simultaneous connections served; further ones wait. 0 = unlimited.
    pub max_connections: usize,
    /// How long a client gets to send a request's headers (also bounds idle keep-alive).
    pub header_read_timeout: Duration,
    /// How long an upload may stall between chunks, or a client may stop reading a
    /// response, before the connection is cut off.
    pub body_idle_timeout: Duration,
}

#[derive(Debug, Clone)]
pub enum PasswordCheck {
    Plain(Secret),
    /// A PHC-format argon2 hash.
    Argon2(String),
}

#[derive(Debug, Clone)]
pub struct AuthConfig {
    pub username: String,
    pub password: PasswordCheck,
    /// Pause before answering a wrong password. Slows guessing, but holds the connection
    /// while it waits. Zero means no delay.
    pub failed_login_delay: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitMode {
    PerRequest,
    Debounce,
    Interval,
}

#[derive(Debug, Clone)]
pub struct CommitConfig {
    pub mode: CommitMode,
    pub debounce: Duration,
    pub max_wait: Duration,
    pub interval: Duration,
    pub author_name: String,
    pub author_email: String,
    pub message_template: String,
    pub wait_for_commit: bool,
}

impl Default for CommitConfig {
    fn default() -> Self {
        CommitConfig {
            mode: CommitMode::PerRequest,
            debounce: Duration::from_secs(5),
            max_wait: Duration::from_secs(60),
            interval: Duration::from_secs(300),
            author_name: brand::DEFAULT_AUTHOR_NAME.to_string(),
            author_email: brand::DEFAULT_AUTHOR_EMAIL.to_string(),
            message_template: brand::DEFAULT_MESSAGE_TEMPLATE.to_string(),
            wait_for_commit: true,
        }
    }
}

#[derive(Debug, Clone)]
pub enum PushAuth {
    None,
    SshKey {
        path: PathBuf,
        passphrase: Option<Secret>,
        known_hosts: PathBuf,
    },
    Token {
        token: Secret,
    },
}

#[derive(Debug, Clone)]
pub struct PushConfig {
    pub remote: String,
    pub url: Option<String>,
    pub branch: String,
    pub interval: Duration,
    pub auth: PushAuth,
}

/// Extra git settings written to the repo-local config at startup.
#[derive(Debug, Clone, Default)]
pub struct GitConfig {
    pub config: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmailTls {
    Starttls,
    Implicit,
    None,
}

/// SMTP login. Both parts or neither: a local relay often needs no login.
#[derive(Debug, Clone)]
pub struct SmtpCredentials {
    pub username: String,
    pub password: Secret,
}

#[derive(Debug, Clone)]
pub struct EmailConfig {
    pub smtp_host: String,
    pub smtp_port: u16,
    pub tls: EmailTls,
    pub credentials: Option<SmtpCredentials>,
    pub from: String,
    pub to: Vec<String>,
}

/// Background repository upkeep (packing loose objects).
#[derive(Debug, Clone)]
pub struct MaintenanceConfig {
    pub enabled: bool,
    /// How often to check whether a repack is due.
    pub interval: Duration,
    /// Repack when there are more loose objects than this.
    pub loose_object_limit: usize,
    /// Repack when there are more packs than this.
    pub pack_limit: usize,
}

#[derive(Debug, Clone)]
pub struct NotifyConfig {
    pub rate_limit: Duration,
    pub email: Vec<EmailConfig>,
}
