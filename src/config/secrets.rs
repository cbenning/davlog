//! Secret values, and where they are read from.

use std::fmt;
use std::path::Path;

use super::ConfigError;
use crate::brand;

/// A secret value. `Debug` never prints it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: String) -> Self {
        Secret(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

pub(super) type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Secrets lose a trailing line ending wherever they come from: an env file written on
/// Windows would otherwise leave a `\r` at the end of the password.
fn trim_secret(text: &str) -> Secret {
    Secret::new(text.trim_end_matches(['\r', '\n']).to_string())
}

pub(super) fn env_secret(env: Env, name: &str) -> Option<Secret> {
    env(&format!("{}_{}", brand::ENV_PREFIX, name)).map(|v| trim_secret(&v))
}

pub(super) fn file_secret(path: &Path) -> Result<Secret, ConfigError> {
    let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(trim_secret(&text))
}
