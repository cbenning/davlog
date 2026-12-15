//! Checks on paths, URLs and keys that the section builders share.

use std::path::{Component, Path, PathBuf};

use super::raw::Raw;
use super::{ConfigError, invalid};
use crate::brand;

/// `path` made absolute against the current directory, with `.` and `..` resolved
/// without touching the filesystem.
fn lexical_absolute(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// `path` with symlinks resolved, for a file that may not exist yet (its directory is
/// resolved instead).
fn resolved(path: &Path) -> Option<PathBuf> {
    if let Ok(p) = std::fs::canonicalize(path) {
        return Some(p);
    }
    let path = lexical_absolute(path);
    let dir = std::fs::canonicalize(path.parent()?).ok()?;
    Some(dir.join(path.file_name()?))
}

/// Whether `path` lies inside `dir`, either as written or after following symlinks.
fn is_inside(path: &Path, dir: &Path) -> bool {
    if lexical_absolute(path).starts_with(lexical_absolute(dir)) {
        return true;
    }
    matches!((resolved(path), std::fs::canonicalize(dir)), (Some(p), Ok(d)) if p.starts_with(&d))
}

/// Refuses secret files (and `known_hosts`) inside the repository: there they would be
/// served over WebDAV, committed and pushed, and anyone with the WebDAV password could
/// replace them.
pub(super) fn check_outside_repo(raw: &Raw) -> Result<(), ConfigError> {
    let repo = &raw.server.repo_path;
    let mut files: Vec<(String, &Path)> = Vec::new();
    if let Some(p) = &raw.auth.password_file {
        files.push(("auth.password_file".into(), p));
    }
    if let Some(push) = &raw.push {
        for (key, path) in [
            ("push.ssh_key", &push.ssh_key),
            ("push.ssh_passphrase_file", &push.ssh_passphrase_file),
            ("push.known_hosts", &push.known_hosts),
            ("push.token_file", &push.token_file),
        ] {
            if let Some(p) = path {
                files.push((key.into(), p));
            }
        }
    }
    for (i, e) in raw.notify.email.iter().enumerate() {
        if let Some(p) = &e.password_file {
            files.push((format!("notify.email[{i}].password_file"), p));
        }
    }
    for (key, path) in files {
        if is_inside(path, repo) {
            return invalid(format!(
                "{key} ({}) is inside server.repo_path, where it would be served over WebDAV and committed; move it outside the repository",
                path.display()
            ));
        }
    }
    Ok(())
}

pub(super) fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// What the push url says about the transport libgit2 will pick for it.
pub(super) fn push_url_is_ssh(url: &str) -> Result<bool, ConfigError> {
    let password_in_url = || {
        invalid(format!(
            "push.url must not contain a password (user:password@host); it would show up in logs and alerts. Use push.token_file or {}_PUSH_TOKEN",
            brand::ENV_PREFIX
        ))
    };
    if let Some((scheme, rest)) = url.split_once("://") {
        let authority = rest.split('/').next().unwrap_or_default();
        if let Some((userinfo, _)) = authority.rsplit_once('@')
            && userinfo.contains(':')
        {
            return password_in_url();
        }
        let scheme = scheme.to_ascii_lowercase();
        return Ok(matches!(scheme.as_str(), "ssh" | "ssh+git" | "git+ssh"));
    }
    // Without a scheme, libgit2 reads anything with a colon as scp-style SSH
    // (`user@host:path`), and the rest as a local path.
    if !url.contains(':') {
        return Ok(false);
    }
    let before_path = url.split('/').next().unwrap_or_default();
    if let Some((userinfo, _)) = before_path.split_once('@')
        && userinfo.contains(':')
    {
        return password_in_url();
    }
    Ok(true)
}

pub(super) fn validate_git_key(key: &str) -> Result<(), ConfigError> {
    let lower = key.to_ascii_lowercase();
    if !key.contains('.') || key.starts_with('.') || key.ends_with('.') {
        return invalid(format!(
            "git.config key `{key}` must look like `section.name`"
        ));
    }
    if lower.starts_with("remote.") {
        return invalid(format!(
            "git.config key `{key}` is not allowed: remote settings live in [push]"
        ));
    }
    if lower == "core.bare" || lower == "core.worktree" {
        return invalid(format!(
            "git.config key `{key}` is not allowed: it would break the server"
        ));
    }
    if lower.starts_with("include.") || lower.starts_with("includeif.") {
        return invalid(format!(
            "git.config key `{key}` is not allowed: an included file would bring in settings from outside this config"
        ));
    }
    Ok(())
}
