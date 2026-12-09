//! Validation and path resolution for SSH connection parameters.

use std::{path::PathBuf, time::Duration};

use conxol_core::MAX_SERVER_ALIVE_INTERVAL_SECONDS;

use crate::HostKeyPolicy;

pub fn host_key_policy(
    known_hosts_path: Option<&str>,
    pinned_fingerprint: Option<&str>,
) -> Result<HostKeyPolicy, String> {
    match (known_hosts_path, pinned_fingerprint) {
        (Some(_), Some(_)) => Err("choose known_hosts or a pinned fingerprint, not both".into()),
        (Some(path), None) => Ok(HostKeyPolicy::KnownHosts(expand_user_path(path))),
        (None, Some(fingerprint)) if fingerprint.trim().is_empty() => {
            Err("pinned fingerprint cannot be empty".into())
        }
        (None, Some(fingerprint)) => Ok(HostKeyPolicy::PinnedFingerprint(fingerprint.to_owned())),
        // Known hosts and fingerprint pins must be supplied explicitly.
        (None, None) => Ok(HostKeyPolicy::RejectUnknown),
    }
}

pub fn connect_timeout(milliseconds: u64) -> Result<Duration, String> {
    if !(100..=60_000).contains(&milliseconds) {
        return Err("connect timeout must be between 100 and 60000 ms".into());
    }
    Ok(Duration::from_millis(milliseconds))
}

pub fn server_alive_interval(seconds: Option<u64>) -> Result<Option<Duration>, String> {
    match seconds {
        None | Some(0) => Ok(None),
        Some(seconds) if seconds <= MAX_SERVER_ALIVE_INTERVAL_SECONDS => {
            Ok(Some(Duration::from_secs(seconds)))
        }
        Some(_) => Err(format!(
            "ServerAliveInterval must be between 1 and {MAX_SERVER_ALIVE_INTERVAL_SECONDS} seconds"
        )),
    }
}

pub fn expand_user_path(path: &str) -> PathBuf {
    if path == "~" {
        return std::env::home_dir().unwrap_or_else(|| PathBuf::from(path));
    }
    if let Some(relative) = path.strip_prefix("~/")
        && let Some(home) = std::env::home_dir()
    {
        return home.join(relative);
    }
    PathBuf::from(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_alive_interval_maps_to_a_bounded_native_duration() {
        assert_eq!(server_alive_interval(None).unwrap(), None);
        assert_eq!(server_alive_interval(Some(0)).unwrap(), None);
        assert_eq!(
            server_alive_interval(Some(30)).unwrap(),
            Some(Duration::from_secs(30))
        );
        assert!(server_alive_interval(Some(MAX_SERVER_ALIVE_INTERVAL_SECONDS + 1)).is_err());
    }
}
