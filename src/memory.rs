//! Claude's project memory (`<config dir>/projects/<project>/memory/`)
//! exported to one file and imported on another machine or account.
//!
//! The bundle is JSON: each file keyed `<account>/<project>/<file>`, where
//! `<project>` is Claude's directory name for the project with the home
//! directory written as `~`, so the same project matches on machines with
//! different home directories. clawmux neither encrypts nor transports it:
//! pipe it through age, gpg or sops, and carry it with git, Syncthing or scp.
//!
//! Each machine remembers what every file held when it last exported or
//! imported it (in the state directory). Import uses that to tell a file
//! nobody touched here, which it may replace, from a local edit, which it
//! keeps unless forced; the version not kept goes to `memory/conflicts/`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::claude;
use crate::config::{Config, NAME, expand, home, state_dir};

const FORMAT: u32 = 1;

pub type Files = BTreeMap<String, String>;

#[derive(Serialize, Deserialize)]
struct Bundle {
    format: u32,
    /// The scope it was exported with (empty: everything), so `import
    /// --prune` only deletes what the bundle could have held.
    #[serde(default)]
    accounts: Vec<String>,
    #[serde(default)]
    projects: Vec<String>,
    files: Files,
}

/// Which entries a command works on.
pub struct Scope {
    pub accounts: Vec<String>,
    /// Claude project keys, already in `~` form.
    pub projects: Vec<String>,
}

impl Scope {
    pub fn new(config: &Config, accounts: &[String], projects: &[String]) -> Result<Scope> {
        for account in accounts {
            config.account_dir(account)?;
        }
        let projects = projects
            .iter()
            .map(|p| {
                let path = fs::canonicalize(expand(p))
                    .with_context(|| format!("no such directory: {p}"))?;
                Ok(portable_project(&claude::project_key(&path)))
            })
            .collect::<Result<_>>()?;
        Ok(Scope {
            accounts: accounts.to_vec(),
            projects,
        })
    }

    fn contains(&self, key: &str) -> bool {
        let mut parts = key.splitn(3, '/');
        let (Some(account), Some(project)) = (parts.next(), parts.next()) else {
            return false;
        };
        (self.accounts.is_empty() || self.accounts.iter().any(|a| a == account))
            && (self.projects.is_empty() || self.projects.iter().any(|p| p == project))
    }
}

/// A project key with the home directory written as `~`.
fn portable_project(key: &str) -> String {
    let home_key = claude::project_key(&home());
    match key.strip_prefix(&home_key) {
        Some(rest) if rest.is_empty() || rest.starts_with('-') => format!("~{rest}"),
        _ => key.to_string(),
    }
}

fn local_project(key: &str) -> String {
    match key.strip_prefix('~') {
        Some(rest) => format!("{}{rest}", claude::project_key(&home())),
        None => key.to_string(),
    }
}

fn local_path(config: &Config, key: &str) -> Result<PathBuf> {
    let mut parts = key.splitn(3, '/');
    let (Some(account), Some(project), Some(file)) = (parts.next(), parts.next(), parts.next())
    else {
        bail!("malformed memory key {key:?}");
    };
    if file
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
        || project.contains("..")
    {
        bail!("refusing unsafe memory path {key:?}");
    }
    let dir = config.account_dir(account)?;
    Ok(claude::projects_dir(&dir)
        .join(local_project(project))
        .join("memory")
        .join(file))
}

fn skipped(name: &str) -> bool {
    name.starts_with('.') || name.contains(".sync-conflict-") || name.ends_with('~')
}

fn walk(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if skipped(&name) {
            continue;
        }
        let path = entry.path();
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if path.is_dir() {
            walk(&path, &rel, out);
        } else if path.is_file() {
            out.push((rel, path));
        }
    }
}

/// Memory files on this machine, in scope.
pub fn local_files(config: &Config, scope: &Scope) -> Result<Files> {
    let mut files = Files::new();
    for (account, dir) in config.accounts() {
        let Ok(projects) = fs::read_dir(claude::projects_dir(&dir)) else {
            continue;
        };
        for project in projects.flatten() {
            let memory = project.path().join("memory");
            if !memory.is_dir() {
                continue;
            }
            let project_key = portable_project(&project.file_name().to_string_lossy());
            let mut found = vec![];
            walk(&memory, "", &mut found);
            for (rel, path) in found {
                let key = format!("{account}/{project_key}/{rel}");
                if !scope.contains(&key) {
                    continue;
                }
                match fs::read_to_string(&path) {
                    Ok(text) => {
                        files.insert(key, text);
                    }
                    Err(_) => eprintln!(
                        "{NAME}: warning: skipping {} (not UTF-8 text)",
                        path.display()
                    ),
                }
            }
        }
    }
    Ok(files)
}

/// A fingerprint of a file's text (64-bit FNV-1a), to notice changes; not
/// a defence against anyone crafting collisions.
fn hash(text: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in text.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

// What each file held at this machine's last export or import.

fn base_path() -> PathBuf {
    state_dir().join("memory/base.json")
}

fn load_base() -> BTreeMap<String, String> {
    fs::read_to_string(base_path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_base(base: &BTreeMap<String, String>) -> Result<()> {
    let path = base_path();
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, serde_json::to_string_pretty(base)?)?;
    Ok(())
}

/// Write local memory in scope to `output`, or to standard output.
pub fn cmd_export(config: &Config, scope: &Scope, output: Option<&str>) -> Result<()> {
    if output.is_none() && std::io::stdout().is_terminal() {
        bail!(
            "standard output is a terminal: pass -o FILE, or pipe it on \
             (for example `{NAME} memory export | age -r <recipient> > memory.age`)"
        );
    }
    let files = local_files(config, scope)?;
    let mut json = serde_json::to_vec_pretty(&Bundle {
        format: FORMAT,
        accounts: scope.accounts.clone(),
        projects: scope.projects.clone(),
        files: files.clone(),
    })?;
    json.push(b'\n');
    match output {
        Some(path) => {
            let path = expand(path);
            let tmp = path.with_file_name(format!(
                ".{}.tmp",
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            ));
            let mut options = fs::OpenOptions::new();
            use std::os::unix::fs::OpenOptionsExt;
            options.write(true).create(true).truncate(true).mode(0o600);
            options
                .open(&tmp)
                .and_then(|mut f| f.write_all(&json))
                .with_context(|| format!("writing {}", tmp.display()))?;
            fs::rename(&tmp, &path)?;
        }
        None => std::io::stdout().write_all(&json)?,
    }
    let mut base = load_base();
    for (key, text) in &files {
        base.insert(key.clone(), hash(text));
    }
    save_base(&base)?;
    eprintln!("exported {} file(s)", files.len());
    Ok(())
}

/// What import does with one file.
#[derive(Debug, PartialEq)]
pub enum Step {
    /// Already the same here.
    Same,
    /// New here, or unchanged here since the last export or import.
    Write,
    /// Changed here: kept, the bundle's version saved aside.
    KeepLocal,
    /// Changed here, replaced anyway (--force); the local version saved aside.
    Overwrite,
    /// Deleted here since the last export or import: left deleted.
    KeepDeleted,
    /// Gone from the bundle and unchanged here (--prune).
    Delete,
    /// Gone from the bundle but changed here: kept.
    KeepEdited,
    /// Gone from the bundle, changed here, deleted anyway (--prune --force);
    /// the local version saved aside.
    DeleteEdited,
}

pub fn plan(
    local: Option<&String>,
    incoming: Option<&String>,
    base: Option<&String>,
    force: bool,
) -> Step {
    let untouched = local.map(|t| hash(t)).as_ref() == base;
    match (local, incoming) {
        (Some(l), Some(i)) if l == i => Step::Same,
        (None, Some(i)) if !force && base.is_some() && base != Some(&hash(i)) => Step::Write,
        (None, Some(_)) if !force && base.is_some() => Step::KeepDeleted,
        (_, Some(_)) if untouched || local.is_none() => Step::Write,
        (_, Some(_)) if force => Step::Overwrite,
        (_, Some(_)) => Step::KeepLocal,
        (Some(_), None) if untouched => Step::Delete,
        (Some(_), None) if force => Step::DeleteEdited,
        (Some(_), None) => Step::KeepEdited,
        (None, None) => Step::Same,
    }
}

pub struct ImportOptions {
    pub dry_run: bool,
    pub force: bool,
    pub prune: bool,
}

fn read_input(input: Option<&str>) -> Result<Vec<u8>> {
    let mut data = vec![];
    match input {
        None | Some("-") => {
            if std::io::stdin().is_terminal() {
                bail!("give a bundle file, or pipe one in (`... | {NAME} memory import`)");
            }
            std::io::stdin().read_to_end(&mut data)?;
        }
        Some(path) => {
            data = fs::read(expand(path)).with_context(|| format!("reading {path}"))?;
        }
    }
    Ok(data)
}

fn parse_bundle(data: &[u8]) -> Result<Bundle> {
    if data.starts_with(b"age-encryption.org/") || data.starts_with(b"-----BEGIN AGE") {
        bail!(
            "this is an age-encrypted file: decrypt it first, \
             for example `age -d -i <key file> memory.age | {NAME} memory import`"
        );
    }
    let bundle: Bundle = serde_json::from_slice(data).context("not a clawmux memory bundle")?;
    if bundle.format > FORMAT {
        bail!(
            "the bundle has format {} from a newer {NAME}; upgrade first",
            bundle.format
        );
    }
    Ok(bundle)
}

/// Apply a bundle to this machine's memory.
pub fn cmd_import(
    config: &Config,
    scope: &Scope,
    input: Option<&str>,
    options: &ImportOptions,
) -> Result<()> {
    let bundle = parse_bundle(&read_input(input)?)?;
    let covered = Scope {
        accounts: bundle.accounts.clone(),
        projects: bundle.projects.clone(),
    };
    let local = local_files(config, scope)?;
    let mut base = load_base();
    let mut keys: Vec<&String> = bundle.files.keys().filter(|k| scope.contains(k)).collect();
    if options.prune {
        keys.extend(
            local
                .keys()
                .filter(|k| covered.contains(k) && !bundle.files.contains_key(*k)),
        );
    }
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let aside = |key: &str, text: &str| -> Result<PathBuf> {
        let path = state_dir().join("memory/conflicts").join(&stamp).join(key);
        if !options.dry_run {
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(&path, text)?;
        }
        Ok(path)
    };
    let (mut changed, mut kept) = (0, 0);
    for key in keys {
        let (l, i) = (local.get(key), bundle.files.get(key));
        let path = local_path(config, key)?;
        let step = plan(l, i, base.get(key), options.force);
        match step {
            Step::Same => {
                if let Some(text) = l {
                    base.insert(key.clone(), hash(text));
                }
                continue;
            }
            Step::Write | Step::Overwrite => {
                let text = i.unwrap();
                if step == Step::Overwrite {
                    let saved = aside(key, l.unwrap())?;
                    println!("replaced local {key} (your version: {})", saved.display());
                } else {
                    println!("wrote {key}");
                }
                changed += 1;
                if !options.dry_run {
                    fs::create_dir_all(path.parent().unwrap())?;
                    fs::write(&path, text)?;
                    base.insert(key.clone(), hash(text));
                }
            }
            Step::KeepLocal => {
                kept += 1;
                let saved = aside(key, i.unwrap())?;
                println!(
                    "kept local {key}: changed here since the last export or import \
                     (the bundle's version: {}; --force replaces it)",
                    saved.display()
                );
            }
            Step::KeepDeleted => {
                kept += 1;
                println!(
                    "kept {key} deleted: deleted here since the last export or import (--force restores it)"
                );
            }
            Step::Delete | Step::DeleteEdited => {
                if step == Step::DeleteEdited {
                    let saved = aside(key, l.unwrap())?;
                    println!("deleted local {key} (your version: {})", saved.display());
                } else {
                    println!("deleted {key}");
                }
                changed += 1;
                if !options.dry_run {
                    let _ = fs::remove_file(&path);
                    base.remove(key);
                }
            }
            Step::KeepEdited => {
                kept += 1;
                println!(
                    "kept local {key}: not in the bundle, but changed here (--force deletes it)"
                );
            }
        }
    }
    if options.dry_run {
        println!("dry run: nothing changed");
        return Ok(());
    }
    save_base(&base)?;
    println!("import: {changed} change(s), {kept} kept local");
    Ok(())
}

/// Projects with memory on this machine.
pub fn cmd_list(config: &Config, scope: &Scope) -> Result<()> {
    let files = local_files(config, scope)?;
    let mut counts: BTreeMap<(String, String), usize> = BTreeMap::new();
    for key in files.keys() {
        let mut parts = key.splitn(3, '/');
        let account = parts.next().unwrap_or_default().to_string();
        let project = parts.next().unwrap_or_default().to_string();
        *counts.entry((account, project)).or_default() += 1;
    }
    if counts.is_empty() {
        println!("no project memory found");
    }
    for ((account, project), n) in counts {
        println!(
            "{account:<12} {project}  ({n} file{})",
            if n == 1 { "" } else { "s" }
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_plan() {
        let (a, b, c) = ("a".to_string(), "b".to_string(), "c".to_string());
        let ha = hash(&a);
        // Same text: nothing to do.
        assert_eq!(plan(Some(&a), Some(&a), None, false), Step::Same);
        // New here.
        assert_eq!(plan(None, Some(&a), None, false), Step::Write);
        // Untouched here since the last export or import.
        assert_eq!(plan(Some(&a), Some(&b), Some(&ha), false), Step::Write);
        // Edited here: kept unless forced.
        assert_eq!(plan(Some(&c), Some(&b), Some(&ha), false), Step::KeepLocal);
        assert_eq!(plan(Some(&c), Some(&b), Some(&ha), true), Step::Overwrite);
        // Never seen before and different: a local edit as far as we know.
        assert_eq!(plan(Some(&c), Some(&b), None, false), Step::KeepLocal);
        // Deleted here, and the bundle still has the old text: stays deleted.
        assert_eq!(plan(None, Some(&a), Some(&ha), false), Step::KeepDeleted);
        assert_eq!(plan(None, Some(&a), Some(&ha), true), Step::Write);
        // Deleted here, but edited elsewhere: the edit comes back.
        assert_eq!(plan(None, Some(&b), Some(&ha), false), Step::Write);
        // Gone from the bundle (--prune).
        assert_eq!(plan(Some(&a), None, Some(&ha), false), Step::Delete);
        assert_eq!(plan(Some(&c), None, Some(&ha), false), Step::KeepEdited);
        assert_eq!(plan(Some(&c), None, Some(&ha), true), Step::DeleteEdited);
    }

    #[test]
    fn refuses_encrypted_input_with_a_hint() {
        let err = parse_bundle(b"age-encryption.org/v1\n-> X25519 abc\n")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("decrypt it first"), "{err}");
        assert!(parse_bundle(b"{\"format\": 1, \"files\": {}}").is_ok());
        assert!(parse_bundle(b"{\"format\": 99, \"files\": {}}").is_err());
    }

    #[test]
    fn project_keys_are_portable() {
        let home_key = claude::project_key(&home());
        assert_eq!(portable_project(&format!("{home_key}-src-x")), "~-src-x");
        assert_eq!(local_project("~-src-x"), format!("{home_key}-src-x"));
        assert_eq!(portable_project("-opt-thing"), "-opt-thing");
        // A sibling directory that merely starts with the same characters.
        assert_eq!(
            portable_project(&format!("{home_key}x-y")),
            format!("{home_key}x-y")
        );
    }

    #[test]
    fn rejects_unsafe_paths() {
        let mut config = Config::default();
        config.accounts.insert("a".into(), "/tmp/x".into());
        assert!(local_path(&config, "a/~-p/../../etc/passwd").is_err());
        assert!(local_path(&config, "a/~-p/notes.md").is_ok());
    }
}
