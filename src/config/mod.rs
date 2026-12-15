//! Application configuration: TOML file plus environment overrides for secrets.
//!
//! Parsing is two-stage. Serde fills the `Raw*` structs (unknown keys are errors),
//! then `Config::parse` builds each section from its raw form: applying defaults,
//! resolving secrets and validating.

mod build;
mod checks;
mod raw;
mod secrets;
mod types;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};

pub use secrets::Secret;
pub use types::*;

use build::{
    build_auth, build_commit, build_git, build_limits, build_maintenance, build_notify, build_push,
    build_server,
};
use checks::check_outside_repo;
use raw::Raw;
use secrets::Env;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {}: {source}", path.display())]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid config: {0}")]
    Parse(String),
    #[error("invalid config: {0}")]
    Invalid(String),
}

fn invalid<T>(msg: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError::Invalid(msg.into()))
}

impl Config {
    pub fn load(path: &Path, env: Env) -> Result<Config, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Config::parse(&text, env)
    }

    pub fn parse(text: &str, env: Env) -> Result<Config, ConfigError> {
        let raw: Raw = toml::from_str(text).map_err(|e| ConfigError::Parse(e.to_string()))?;
        check_outside_repo(&raw)?;
        Ok(Config {
            server: build_server(raw.server),
            limits: build_limits(raw.limits),
            auth: build_auth(raw.auth, env)?,
            commit: build_commit(raw.commit)?,
            push: match raw.push {
                Some(p) if p.enabled != Some(false) => Some(build_push(p, env)?),
                _ => None,
            },
            git: build_git(raw.git)?,
            maintenance: build_maintenance(raw.maintenance)?,
            notify: build_notify(raw.notify, env)?,
        })
    }
}
