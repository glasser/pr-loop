// User config loaded from ~/.config/pr-loop/config.toml (or
// $XDG_CONFIG_HOME/pr-loop/config.toml).
//
// Intentionally kept small and optional — every field has a default, the
// file doesn't need to exist, and CLI flags override config values.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const DEFAULT_HUB_PORT: u16 = 10099;
pub const DEFAULT_BIND: &str = "127.0.0.1";

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub hub: HubConfig,
    #[serde(default)]
    pub inbox: InboxConfig,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HubConfig {
    pub bind: Option<Vec<String>>,
    pub port: Option<u16>,
    /// Extra names (or addresses) the hub answers to, besides the loopback
    /// names and the `bind` addresses: a request whose `Host` isn't one of
    /// those is refused (see `crate::hub_guard`). Needed when you reach the
    /// hub by a DNS name, or bind a wildcard address. Without a port (the
    /// hub's is assumed), or as `name:port` for exactly that.
    pub allowed_hosts: Option<Vec<String>>,
}

pub const DEFAULT_INBOX_PARTICIPATION_DAYS: u64 = 30;

/// `[inbox]`: the GitHub notifications inbox the hub keeps (src/inbox/).
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InboxConfig {
    /// Whether the hub polls your GitHub notifications at all. Off unless
    /// you turn it on.
    pub enabled: Option<bool>,
    /// Logins of bots that run as ordinary user accounts. Their activity
    /// alone doesn't earn a thread a place in the inbox. (GitHub Apps are
    /// recognized by account type and needn't be listed.)
    pub ignore_bot_logins: Option<Vec<String>>,
    /// Case-insensitive regex. Comments (and comment-only reviews) matching
    /// it count as bot activity even when a person posts them, e.g.
    /// commands addressed to a bot.
    pub bot_comment_pattern: Option<String>,
    /// PRs/issues you reviewed or commented on within this many days are in
    /// the inbox whatever the notification's reason. Default 30.
    pub participation_days: Option<u64>,
    /// Where the cache file goes, instead of
    /// `$XDG_CACHE_HOME/claude-statusline/gh-inbox.json`.
    pub cache_path: Option<String>,
}

impl Config {
    pub fn inbox_enabled(&self) -> bool {
        self.inbox.enabled.unwrap_or(false)
    }
    pub fn inbox_ignore_bot_logins(&self) -> Vec<String> {
        self.inbox.ignore_bot_logins.clone().unwrap_or_default()
    }
    pub fn inbox_participation_days(&self) -> u64 {
        self.inbox.participation_days.unwrap_or(DEFAULT_INBOX_PARTICIPATION_DAYS)
    }
    /// Addresses the hub should bind on (after applying defaults).
    pub fn hub_binds(&self) -> Vec<String> {
        bind_or_default(self.hub.bind.as_ref())
    }
    pub fn hub_allowed_hosts(&self) -> Vec<String> {
        self.hub.allowed_hosts.clone().unwrap_or_default()
    }
    /// Port the hub should bind on (after applying defaults).
    pub fn hub_port(&self) -> u16 {
        self.hub.port.unwrap_or(DEFAULT_HUB_PORT)
    }
}

fn bind_or_default(v: Option<&Vec<String>>) -> Vec<String> {
    match v {
        Some(list) if !list.is_empty() => list.clone(),
        _ => vec![DEFAULT_BIND.to_string()],
    }
}

/// Resolve the path to the config file, honoring XDG_CONFIG_HOME.
pub fn config_path() -> Result<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Ok(PathBuf::from(xdg).join("pr-loop").join("config.toml"));
        }
    }
    let home = std::env::var("HOME").context("HOME not set")?;
    Ok(PathBuf::from(home).join(".config/pr-loop/config.toml"))
}

/// Load the config file. Returns `Config::default()` if the file is missing.
/// Warns on parse errors but still returns defaults so the tool doesn't
/// refuse to start because of a broken config.
pub fn load() -> Config {
    let Ok(path) = config_path() else {
        return Config::default();
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Config::default();
    };
    match toml::from_str::<Config>(&text) {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "Warning: failed to parse {}: {}. Using defaults.",
                path.display(),
                e
            );
            Config::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Config {
        toml::from_str(s).unwrap()
    }

    #[test]
    fn empty_file_is_valid() {
        assert_eq!(parse(""), Config::default());
    }

    #[test]
    fn default_binds() {
        let c = Config::default();
        assert_eq!(c.hub_binds(), vec!["127.0.0.1".to_string()]);
        assert_eq!(c.hub_port(), DEFAULT_HUB_PORT);
    }

    #[test]
    fn parses_hub_section_only() {
        let c = parse(
            r#"[hub]
bind = ["127.0.0.1", "100.64.1.2"]
port = 12345
"#,
        );
        assert_eq!(
            c.hub_binds(),
            vec!["127.0.0.1".to_string(), "100.64.1.2".to_string()]
        );
        assert_eq!(c.hub_port(), 12345);
    }

    #[test]
    fn hub_allowed_hosts() {
        assert!(parse("[hub]\nport = 1\n").hub_allowed_hosts().is_empty());
        let c = parse("[hub]\nallowed_hosts = [\"myhost.example\", \"192.168.1.5\"]\n");
        assert_eq!(c.hub_allowed_hosts(), vec!["myhost.example".to_string(), "192.168.1.5".to_string()]);
    }

    #[test]
    fn partial_hub_section() {
        // just port, no bind — bind should fall back to default
        let c = parse("[hub]\nport = 11111\n");
        assert_eq!(c.hub_port(), 11111);
        assert_eq!(c.hub_binds(), vec!["127.0.0.1".to_string()]);
    }

    #[test]
    fn empty_bind_list_falls_back_to_default() {
        let c = parse(
            r#"[hub]
bind = []
"#,
        );
        assert_eq!(c.hub_binds(), vec!["127.0.0.1".to_string()]);
    }

    #[test]
    fn inbox_defaults_are_off_and_generic() {
        let c = Config::default();
        assert!(!c.inbox_enabled());
        assert!(c.inbox_ignore_bot_logins().is_empty());
        assert_eq!(c.inbox.bot_comment_pattern, None);
        assert_eq!(c.inbox_participation_days(), 30);
        assert_eq!(c.inbox.cache_path, None);
    }

    #[test]
    fn parses_inbox_section() {
        let c = parse(
            r#"[inbox]
enabled = true
ignore_bot_logins = ["some-machine-user"]
bot_comment_pattern = '^\s*robot\b'
participation_days = 14
cache_path = "~/elsewhere/inbox.json"
"#,
        );
        assert!(c.inbox_enabled());
        assert_eq!(c.inbox_ignore_bot_logins(), vec!["some-machine-user".to_string()]);
        assert_eq!(c.inbox.bot_comment_pattern.as_deref(), Some(r"^\s*robot\b"));
        assert_eq!(c.inbox_participation_days(), 14);
        assert_eq!(c.inbox.cache_path.as_deref(), Some("~/elsewhere/inbox.json"));
        // and a hub-only file still parses, inbox off
        assert!(!parse("[hub]\nport = 1\n").inbox_enabled());
    }

    #[test]
    fn unknown_inbox_field_rejected() {
        let r: Result<Config, _> = toml::from_str("[inbox]\nnonsense = 1\n");
        assert!(r.is_err());
    }

    #[test]
    fn unknown_field_rejected() {
        let r: Result<Config, _> = toml::from_str(
            r#"[hub]
nonsense_field = 1
"#,
        );
        assert!(r.is_err());
    }

    #[test]
    #[serial_test::serial(env)]
    fn config_path_prefers_xdg() {
        // #[serial(env)] pins this against every other test mutating HOME /
        // XDG_CONFIG_HOME (here and in cc_status::tests) so they can't race
        // and clobber each other's value mid-test — cargo test runs the
        // whole binary's tests in parallel by default.
        let prev_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        unsafe { std::env::set_var("XDG_CONFIG_HOME", "/tmp/xdg"); }
        let p = config_path().unwrap();
        assert_eq!(p, PathBuf::from("/tmp/xdg/pr-loop/config.toml"));
        // restore
        match prev_xdg {
            Some(v) => unsafe { std::env::set_var("XDG_CONFIG_HOME", v); },
            None => unsafe { std::env::remove_var("XDG_CONFIG_HOME"); },
        }
    }

    #[test]
    #[serial_test::serial(env)]
    fn config_path_falls_back_to_home() {
        let prev_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        let prev_home = std::env::var("HOME").ok();
        unsafe {
            std::env::remove_var("XDG_CONFIG_HOME");
            std::env::set_var("HOME", "/tmp/home");
        }
        let p = config_path().unwrap();
        assert_eq!(p, PathBuf::from("/tmp/home/.config/pr-loop/config.toml"));
        unsafe {
            if let Some(v) = prev_home { std::env::set_var("HOME", v); }
            if let Some(v) = prev_xdg { std::env::set_var("XDG_CONFIG_HOME", v); }
        }
    }
}
