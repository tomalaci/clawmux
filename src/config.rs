//! Configuration (`~/.config/clawmux/config.toml`) and the paths clawmux uses.

use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

pub const NAME: &str = "clawmux";

/// The settings file, all optional.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The account `create` uses when `--account` is not given.
    pub default_account: Option<String>,
    /// Claude accounts by name: each one's config directory
    /// (`CLAUDE_CONFIG_DIR`), holding its login, settings and conversations.
    #[serde(default)]
    pub accounts: BTreeMap<String, String>,
    /// Settings per session group.
    #[serde(default)]
    pub groups: BTreeMap<String, GroupConfig>,
    #[serde(default)]
    pub memory: MemoryConfig,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupConfig {
    /// The account every session of this group runs under.
    pub account: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryConfig {
    /// The git repository (a local clone) that memory goes to and comes from.
    pub repo: Option<String>,
    /// Who can decrypt it: age recipients (`age1...`) or SSH public keys
    /// (`ssh-ed25519 ...`), inline or as `@path` to a file of them.
    #[serde(default)]
    pub recipients: Vec<String>,
    /// Files with the private keys that decrypt it: age identity files or
    /// unencrypted SSH private keys.
    #[serde(default)]
    pub identities: Vec<String>,
    /// Push to remotes whose privacy cannot be checked (anything but GitHub).
    #[serde(default)]
    pub allow_unverified_remote: bool,
}

pub fn home() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// `~` and `~/...` expanded to the home directory.
pub fn expand(path: &str) -> PathBuf {
    if path == "~" {
        home()
    } else if let Some(rest) = path.strip_prefix("~/") {
        home().join(rest)
    } else {
        PathBuf::from(path)
    }
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(fallback))
}

pub fn config_path() -> PathBuf {
    env::var_os("CLAWMUX_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            xdg("XDG_CONFIG_HOME", ".config")
                .join(NAME)
                .join("config.toml")
        })
}

/// Where session records, runtime facts and logs live.
pub fn state_dir() -> PathBuf {
    env::var_os("CLAWMUX_STATE")
        .map(PathBuf::from)
        .unwrap_or_else(|| xdg("XDG_STATE_HOME", ".local/state").join(NAME))
}

impl Config {
    pub fn load() -> Result<Config> {
        let path = config_path();
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("reading {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Accounts by name. Without any configured, one account, `default`: the
    /// config directory Claude itself would use.
    pub fn accounts(&self) -> BTreeMap<String, PathBuf> {
        if self.accounts.is_empty() {
            let dir = env::var_os("CLAUDE_CONFIG_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| home().join(".claude"));
            return BTreeMap::from([("default".to_string(), dir)]);
        }
        self.accounts
            .iter()
            .map(|(name, dir)| (name.clone(), expand(dir)))
            .collect()
    }

    pub fn default_account(&self) -> String {
        if let Some(name) = &self.default_account {
            return name.clone();
        }
        let accounts = self.accounts();
        if accounts.contains_key("default") {
            "default".into()
        } else {
            accounts
                .keys()
                .next()
                .cloned()
                .unwrap_or_else(|| "default".into())
        }
    }

    /// The account a group's sessions run under, if the group names one.
    pub fn group_account(&self, group: &str) -> Option<&str> {
        self.groups.get(group)?.account.as_deref()
    }

    /// The account for a new session of `group`: the group's own, else the
    /// one asked for, else the default. Asking for another account than the
    /// group's is refused unless `force`.
    pub fn account_for(&self, group: &str, asked: Option<&str>, force: bool) -> Result<String> {
        match (self.group_account(group), asked) {
            (Some(bound), Some(asked)) if bound != asked && !force => bail!(
                "group {group:?} runs under account {bound:?}, not {asked:?} \
                 (see {}; --force-account overrides)",
                config_path().display()
            ),
            (_, Some(asked)) => Ok(asked.to_string()),
            (Some(bound), None) => Ok(bound.to_string()),
            (None, None) => Ok(self.default_account()),
        }
    }

    pub fn account_dir(&self, account: &str) -> Result<PathBuf> {
        match self.accounts().remove(account) {
            Some(dir) => Ok(dir),
            None => bail!(
                "no account named {account:?} (configured: {}; see {})",
                self.accounts()
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", "),
                config_path().display()
            ),
        }
    }

    /// Whether this account is the one Claude uses without `CLAUDE_CONFIG_DIR`.
    pub fn is_claude_default_dir(dir: &Path) -> bool {
        dir == home().join(".claude")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_config() {
        let config: Config = toml::from_str(
            r#"
            default_account = "personal"
            [accounts]
            personal = "~/.claude"
            work = "/srv/claude-work"
            [memory]
            repo = "~/src/me/claude-memory"
            recipients = ["ssh-ed25519 AAAA test", "@~/.ssh/laptop.pub"]
            identities = ["~/.ssh/id_ed25519"]
            "#,
        )
        .unwrap();
        assert_eq!(config.default_account(), "personal");
        assert_eq!(config.accounts()["work"], PathBuf::from("/srv/claude-work"));
        assert_eq!(config.accounts()["personal"], home().join(".claude"));
        assert_eq!(config.memory.recipients.len(), 2);
    }

    #[test]
    fn groups_choose_their_account() {
        let config: Config = toml::from_str(
            r#"
            default_account = "personal"
            [accounts]
            personal = "~/.claude"
            work = "~/.claude-work"
            [groups.acme]
            account = "work"
            [groups.misc]
            "#,
        )
        .unwrap();
        assert_eq!(config.account_for("acme", None, false).unwrap(), "work");
        assert_eq!(
            config.account_for("acme", Some("work"), false).unwrap(),
            "work"
        );
        assert!(config.account_for("acme", Some("personal"), false).is_err());
        assert_eq!(
            config.account_for("acme", Some("personal"), true).unwrap(),
            "personal"
        );
        assert_eq!(config.account_for("misc", None, false).unwrap(), "personal");
        assert_eq!(
            config.account_for("other", Some("work"), false).unwrap(),
            "work"
        );
        assert!(toml::from_str::<Config>("[groups.x]\nacount = \"w\"").is_err());
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(toml::from_str::<Config>("acounts = {}").is_err());
    }

    #[test]
    fn empty_config_has_one_default_account() {
        let config = Config::default();
        assert_eq!(config.default_account(), "default");
        assert_eq!(config.accounts().len(), 1);
    }
}
