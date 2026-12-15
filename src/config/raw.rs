//! The configuration file as written: every key optional or defaulted, nothing checked.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use bytesize::ByteSize;
use serde::Deserialize;

use super::{CommitMode, EmailTls};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Raw {
    pub(super) server: RawServer,
    #[serde(default)]
    pub(super) limits: RawLimits,
    pub(super) auth: RawAuth,
    #[serde(default)]
    pub(super) commit: RawCommit,
    pub(super) push: Option<RawPush>,
    #[serde(default)]
    pub(super) git: RawGit,
    #[serde(default)]
    pub(super) maintenance: RawMaintenance,
    #[serde(default)]
    pub(super) notify: RawNotify,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawServer {
    pub(super) listen: SocketAddr,
    pub(super) repo_path: PathBuf,
    #[serde(default)]
    pub(super) worker_threads: usize,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct RawLimits {
    pub(super) max_file_size: Option<ByteSize>,
    pub(super) min_free_space: Option<ByteSize>,
    pub(super) max_repo_size: Option<ByteSize>,
    pub(super) max_connections: Option<usize>,
    #[serde(default, with = "humantime_serde")]
    pub(super) header_read_timeout: Option<Duration>,
    #[serde(default, with = "humantime_serde")]
    pub(super) body_idle_timeout: Option<Duration>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawAuth {
    pub(super) username: String,
    pub(super) password_file: Option<PathBuf>,
    pub(super) password_hash: Option<String>,
    #[serde(default, with = "humantime_serde")]
    pub(super) failed_login_delay: Option<Duration>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct RawMaintenance {
    pub(super) enabled: Option<bool>,
    #[serde(default, with = "humantime_serde")]
    pub(super) interval: Option<Duration>,
    pub(super) loose_object_limit: Option<usize>,
    pub(super) pack_limit: Option<usize>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct RawCommit {
    pub(super) mode: Option<CommitMode>,
    #[serde(default, with = "humantime_serde")]
    pub(super) debounce: Option<Duration>,
    #[serde(default, with = "humantime_serde")]
    pub(super) max_wait: Option<Duration>,
    #[serde(default, with = "humantime_serde")]
    pub(super) interval: Option<Duration>,
    pub(super) author_name: Option<String>,
    pub(super) author_email: Option<String>,
    pub(super) message_template: Option<String>,
    pub(super) wait_for_commit: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawPush {
    pub(super) enabled: Option<bool>,
    pub(super) remote: Option<String>,
    pub(super) url: Option<String>,
    pub(super) branch: Option<String>,
    #[serde(default, with = "humantime_serde")]
    pub(super) interval: Option<Duration>,
    pub(super) ssh_key: Option<PathBuf>,
    pub(super) ssh_passphrase_file: Option<PathBuf>,
    pub(super) known_hosts: Option<PathBuf>,
    pub(super) token_file: Option<PathBuf>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct RawGit {
    #[serde(default)]
    pub(super) config: BTreeMap<String, String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct RawNotify {
    #[serde(default, with = "humantime_serde")]
    pub(super) rate_limit: Option<Duration>,
    #[serde(default)]
    pub(super) email: Vec<RawEmail>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawEmail {
    pub(super) smtp_host: String,
    pub(super) smtp_port: Option<u16>,
    pub(super) tls: Option<EmailTls>,
    pub(super) username: Option<String>,
    pub(super) password_file: Option<PathBuf>,
    pub(super) from: String,
    pub(super) to: Vec<String>,
}
