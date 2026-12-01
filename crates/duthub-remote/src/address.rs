//! `ssh://[user@]host[:port][/path]` address parser and validator.

use std::fmt;

use thiserror::Error;

/// Default SSH TCP port.
pub const DEFAULT_SSH_PORT: u16 = 22;

/// Parsed SSH remote daemon target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshAddress {
    pub user: Option<String>,
    pub host: String,
    pub port: u16,
    pub remote_path: Option<String>,
}

/// Errors returned while parsing an SSH address.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum AddressError {
    #[error("SSH address must start with 'ssh://'")]
    MissingScheme,
    #[error("SSH address is missing a host name")]
    MissingHost,
    #[error("invalid SSH port '{0}'")]
    InvalidPort(String),
    #[error("SSH address contains illegal whitespace or control characters")]
    IllegalChars,
}

impl SshAddress {
    /// Parse `ssh://[user@]host[:port][/path]`.
    pub fn parse(raw: &str) -> Result<Self, AddressError> {
        let trimmed = raw.trim();
        if trimmed
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
        {
            return Err(AddressError::IllegalChars);
        }
        let rest = trimmed
            .strip_prefix("ssh://")
            .ok_or(AddressError::MissingScheme)?;

        let (authority, remote_path) = match rest.find('/') {
            Some(idx) => {
                let path = &rest[idx..];
                let opt = (!path.is_empty() && path != "/").then(|| path.to_owned());
                (&rest[..idx], opt)
            }
            None => (rest, None),
        };

        let (user, host_port) = match authority.rsplit_once('@') {
            Some((u, hp)) => {
                let user = (!u.is_empty()).then(|| u.to_owned());
                (user, hp)
            }
            None => (None, authority),
        };

        let (host, port) = if let Some(after_open) = host_port.strip_prefix('[') {
            let close = after_open.find(']').ok_or(AddressError::MissingHost)?;
            let h = &after_open[..close];
            let tail = &after_open[close + 1..];
            let p = if let Some(port_str) = tail.strip_prefix(':') {
                parse_port(port_str)?
            } else if tail.is_empty() {
                DEFAULT_SSH_PORT
            } else {
                return Err(AddressError::InvalidPort(tail.to_owned()));
            };
            (h.to_owned(), p)
        } else if let Some((h, port_str)) = host_port.rsplit_once(':') {
            (h.to_owned(), parse_port(port_str)?)
        } else {
            (host_port.to_owned(), DEFAULT_SSH_PORT)
        };

        if host.is_empty() {
            return Err(AddressError::MissingHost);
        }

        Ok(Self {
            user,
            host,
            port,
            remote_path,
        })
    }

    /// Canonical OpenSSH `known_hosts` host identifier (`host` or `[host]:port`).
    #[must_use]
    pub fn known_hosts_id(&self) -> String {
        let lower = self.host.to_ascii_lowercase();
        if self.port == DEFAULT_SSH_PORT {
            lower
        } else {
            format!("[{lower}]:{}", self.port)
        }
    }

    /// Resolve effective SSH username (explicit user, else local OS user fallback).
    #[must_use]
    pub fn effective_user(&self) -> String {
        if let Some(user) = self.user.as_deref().filter(|u| !u.is_empty()) {
            return user.to_owned();
        }
        for key in ["USER", "USERNAME"] {
            if let Ok(val) = std::env::var(key) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_owned();
                }
            }
        }
        "root".to_owned()
    }
}

impl fmt::Display for SshAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ssh://")?;
        if let Some(user) = &self.user {
            write!(f, "{user}@")?;
        }
        if self.host.contains(':') {
            write!(f, "[{}]", self.host)?;
        } else {
            f.write_str(&self.host)?;
        }
        if self.port != DEFAULT_SSH_PORT {
            write!(f, ":{}", self.port)?;
        }
        if let Some(path) = &self.remote_path {
            f.write_str(path)?;
        }
        Ok(())
    }
}

fn parse_port(raw: &str) -> Result<u16, AddressError> {
    let port: u16 = raw
        .parse()
        .map_err(|_| AddressError::InvalidPort(raw.to_owned()))?;
    if port == 0 {
        return Err(AddressError::InvalidPort(raw.to_owned()));
    }
    Ok(port)
}
