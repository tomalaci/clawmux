//! Session records: one JSON file per session under the state directory.
//!
//! `sessions/<name>.json` holds what a session is (its working directory,
//! Claude account and fixed Claude session ID), so a stopped session still
//! exists and `resume` continues the same conversation. Archived ones move to
//! `sessions/archive/`. The supervisor keeps runtime facts in `run/<name>.json`.

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::{NAME, state_dir};

/// `restart all` restarts every running session, so no session may be named so.
pub const ALL: &str = "all";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Record {
    pub name: String,
    /// What the session belongs to (a project, an organization); every
    /// session has one, and `list`, `restart` and `pick` work by it.
    pub group: String,
    pub workdir: String,
    pub created: String,
    pub session_id: String,
    pub account: String,
    /// Stopped on purpose (`stop`, `archive`), so `resume all` leaves it
    /// alone; a session that went down any other way (a reboot) has it unset.
    #[serde(default)]
    pub stopped: bool,
}

impl Record {
    /// `running`, `stopped` (on purpose) or `down` (`resume all` starts it).
    pub fn state(&self, running: bool) -> &'static str {
        match (running, self.stopped) {
            (true, _) => "running",
            (false, true) => "stopped",
            (false, false) => "down",
        }
    }

    /// Record whether it was stopped on purpose.
    pub fn mark_stopped(&self, stopped: bool) -> Result<()> {
        if self.stopped == stopped {
            return Ok(());
        }
        let mut record = self.clone();
        record.stopped = stopped;
        record.save()
    }
}

pub fn sessions_dir() -> PathBuf {
    state_dir().join("sessions")
}

pub fn archive_dir() -> PathBuf {
    sessions_dir().join("archive")
}

pub fn run_path(name: &str) -> PathBuf {
    state_dir().join("run").join(format!("{name}.json"))
}

pub fn logs_dir() -> PathBuf {
    state_dir().join("logs")
}

pub fn valid_name(name: &str) -> Result<()> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        bail!("name must match [A-Za-z0-9_-]+: {name:?}");
    }
    if name == ALL {
        bail!("{ALL:?} is reserved (`{NAME} restart {ALL}`)");
    }
    Ok(())
}

pub fn valid_group(group: &str) -> Result<()> {
    if group.is_empty()
        || !group
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        bail!("group must match [A-Za-z0-9_-]+: {group:?}");
    }
    if group == ALL {
        bail!("{ALL:?} cannot be a group name");
    }
    Ok(())
}

/// The file naming the root session: the one session that hears about the
/// others' trouble and that `restart all` restarts after them.
fn root_path() -> PathBuf {
    state_dir().join("root")
}

/// The root session, if one is set and still exists (not archived).
pub fn root() -> Option<String> {
    let name = fs::read_to_string(root_path()).ok()?.trim().to_string();
    Record::exists(&name).then_some(name)
}

/// Make `name` the root session, or clear it with `None`.
pub fn set_root(name: Option<&str>) -> Result<()> {
    match name {
        Some(name) => {
            fs::create_dir_all(state_dir())?;
            fs::write(root_path(), format!("{name}\n"))?;
        }
        None => {
            let _ = fs::remove_file(root_path());
        }
    }
    Ok(())
}

impl Record {
    pub fn path(&self) -> PathBuf {
        sessions_dir().join(format!("{}.json", self.name))
    }

    pub fn save(&self) -> Result<()> {
        let path = self.path();
        fs::create_dir_all(path.parent().unwrap())?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_string_pretty(self)? + "\n")?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub fn load(name: &str) -> Result<Record> {
        let path = sessions_dir().join(format!("{name}.json"));
        if !path.is_file() {
            bail!("no session named {name:?} (see `{NAME} list`)");
        }
        let text = fs::read_to_string(&path)?;
        serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))
    }

    pub fn exists(name: &str) -> bool {
        sessions_dir().join(format!("{name}.json")).exists()
    }

    pub fn archived_exists(name: &str) -> bool {
        archive_dir().join(format!("{name}.json")).exists()
    }

    pub fn all(archived: bool) -> Result<Vec<Record>> {
        let dir = if archived {
            archive_dir()
        } else {
            sessions_dir()
        };
        let Ok(entries) = fs::read_dir(&dir) else {
            return Ok(vec![]);
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        paths.sort();
        paths
            .iter()
            .map(|p| {
                let text = fs::read_to_string(p)?;
                serde_json::from_str(&text).with_context(|| format!("reading {}", p.display()))
            })
            .collect()
    }

    pub fn archive(&self) -> Result<()> {
        let target = archive_dir().join(format!("{}.json", self.name));
        if target.exists() {
            bail!("an archived session is already named {:?}", self.name);
        }
        fs::create_dir_all(archive_dir())?;
        fs::rename(self.path(), target)?;
        Ok(())
    }

    pub fn unarchive(name: &str) -> Result<()> {
        let source = archive_dir().join(format!("{name}.json"));
        if !source.is_file() {
            bail!("no archived session named {name:?} (see `{NAME} list --archived`)");
        }
        let target = sessions_dir().join(format!("{name}.json"));
        if target.exists() {
            bail!("a session named {name:?} already exists");
        }
        fs::rename(source, target)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(valid_name("web-api_2").is_ok());
        assert!(valid_name("all").is_err());
        assert!(valid_name("a b").is_err());
        assert!(valid_name("").is_err());
        assert!(valid_name("x/y").is_err());
    }
}
