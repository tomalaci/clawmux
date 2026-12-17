//! Claude's project memory (`<config dir>/projects/<project>/memory/`) carried
//! between machines and accounts through a git repository, on demand.
//!
//! Everything goes into one file, `memory.age`, encrypted with age to the
//! configured recipients (age or SSH public keys), so the repository shows
//! neither contents nor project or account names. Each entry is keyed
//! `<account>/<project>/<file>`, where `<project>` is Claude's directory name
//! for the project with the home directory written as `~`, so the same
//! project matches on machines with different home directories.
//!
//! `sync` merges three ways: it remembers what each key held at the last
//! sync (in the state directory), so it can tell which side changed a file or
//! deleted it. When both changed a file differently, the local copy wins and
//! the other is saved under the state directory's `memory/conflicts/`.
//!
//! Before any push, the remote must be shown to be private: for GitHub, the
//! API without credentials must answer "not found" and, where `gh` can see the
//! repository, report it private. Other hosts need `allow_unverified_remote`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::claude;
use crate::config::{Config, NAME, expand, home, state_dir};

const BUNDLE: &str = "memory.age";
const NOTE: &str = "README.md";
const FORMAT: u32 = 1;

pub type Files = BTreeMap<String, String>;

#[derive(Serialize, Deserialize)]
struct Bundle {
    format: u32,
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

fn hash(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

// Encryption.

fn read_key_lines(entry: &str) -> Result<Vec<String>> {
    match entry.strip_prefix('@') {
        Some(path) => {
            let text = fs::read_to_string(expand(path))
                .with_context(|| format!("reading recipients file {path}"))?;
            Ok(text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(str::to_string)
                .collect())
        }
        None => Ok(vec![entry.trim().to_string()]),
    }
}

/// The key `memory keygen` writes, used when nothing else is configured.
pub fn default_key_path() -> PathBuf {
    crate::config::config_path().with_file_name("age.key")
}

/// Create a post-quantum age key for the memory repository.
pub fn cmd_keygen(force: bool) -> Result<()> {
    use age::secrecy::ExposeSecret;
    let path = default_key_path();
    if path.exists() && !force {
        bail!(
            "{} already exists (--force replaces it, and the memory encrypted to it stays unreadable without it)",
            path.display()
        );
    }
    let identity = age::pq::Identity::generate();
    fs::create_dir_all(path.parent().unwrap())?;
    let mut options = fs::OpenOptions::new();
    use std::os::unix::fs::OpenOptionsExt;
    options.write(true).create(true).truncate(true).mode(0o600);
    let mut file = options.open(&path)?;
    writeln!(
        file,
        "# {NAME} memory key, created {}",
        chrono::Local::now().format("%Y-%m-%d")
    )?;
    writeln!(file, "# public key: {}", identity.to_public())?;
    writeln!(file, "{}", identity.to_string().expose_secret())?;
    println!(
        "wrote {} (keep a copy somewhere safe: without it the memory cannot be decrypted)",
        path.display()
    );
    println!("public key (add it to memory.recipients on every machine):");
    println!("{}", identity.to_public());
    Ok(())
}

fn recipients(config: &Config) -> Result<Vec<Box<dyn age::Recipient + Send>>> {
    let mut entries = config.memory.recipients.clone();
    if entries.is_empty() {
        let key = default_key_path();
        if key.is_file() {
            let text = fs::read_to_string(&key)?;
            let identity = text
                .lines()
                .find(|l| l.starts_with("AGE-SECRET-KEY-PQ-"))
                .ok_or_else(|| anyhow!("{} holds no post-quantum age key", key.display()))?;
            let identity = age::pq::Identity::from_str(identity.trim())
                .map_err(|e| anyhow!("{}: {e}", key.display()))?;
            entries.push(identity.to_public().to_string());
        } else {
            bail!(
                "no memory recipients: run `{NAME} memory keygen`, or set memory.recipients in {}",
                crate::config::config_path().display()
            );
        }
    }
    let mut out: Vec<Box<dyn age::Recipient + Send>> = vec![];
    let mut classic = false;
    for entry in entries {
        for line in read_key_lines(&entry)? {
            if line.starts_with("age1pq1") {
                let r = age::pq::Recipient::from_str(&line)
                    .map_err(|e| anyhow!("bad post-quantum age recipient: {e}"))?;
                out.push(Box::new(r));
                continue;
            }
            classic = true;
            if line.starts_with("age1") {
                #[allow(deprecated)]
                let r = age::x25519::Recipient::from_str(&line)
                    .map_err(|e| anyhow!("bad age recipient: {e}"))?;
                out.push(Box::new(r));
            } else {
                #[allow(deprecated)]
                let r = age::ssh::Recipient::from_str(&line).map_err(|e| {
                    anyhow!(
                        "bad SSH recipient {:?}: {e:?}",
                        line.split_whitespace()
                            .take(2)
                            .collect::<Vec<_>>()
                            .join(" ")
                    )
                })?;
                out.push(Box::new(r));
            }
        }
    }
    if classic {
        eprintln!(
            "{NAME}: warning: SSH and classic age keys are not safe against future quantum computers; \
             `{NAME} memory keygen` makes a post-quantum key"
        );
    }
    Ok(out)
}

fn identity_paths(config: &Config) -> Vec<PathBuf> {
    let paths: Vec<PathBuf> = config.memory.identities.iter().map(|p| expand(p)).collect();
    if !paths.is_empty() {
        return paths;
    }
    [default_key_path(), home().join(".ssh/id_ed25519")]
        .into_iter()
        .filter(|p| p.is_file())
        .collect()
}

/// What kinds of key an age file is encrypted to, read from its header
/// (`-> <type> ...` lines). age does not record which keys they are.
fn describe_recipients(ciphertext: &[u8]) -> String {
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    let header = ciphertext
        .split(|&b| b == b'\n')
        .take_while(|line| !line.starts_with(b"---"));
    for line in header {
        if let Some(rest) = line.strip_prefix(b"-> ")
            && let Some(kind) = rest.split(|&b| b == b' ').next()
            // age adds random decoy stanzas so parsers tolerate unknown ones.
            && !kind.ends_with(b"-grease")
        {
            let kind = match kind {
                b"mlkem768x25519" => "post-quantum age key",
                b"X25519" => "classic age key",
                b"ssh-ed25519" => "SSH ed25519 key",
                b"ssh-rsa" => "SSH RSA key",
                b"scrypt" => "passphrase",
                other => &String::from_utf8_lossy(other),
            };
            *kinds.entry(kind.to_string()).or_default() += 1;
        }
    }
    if kinds.is_empty() {
        return "keys of an unknown kind".into();
    }
    kinds
        .iter()
        .map(|(kind, n)| format!("{n} {kind}{}", if *n == 1 { "" } else { "s" }))
        .collect::<Vec<_>>()
        .join(" and ")
}

fn identities(config: &Config) -> Result<Vec<Box<dyn age::Identity + Send + Sync>>> {
    let paths = identity_paths(config);
    if paths.is_empty() {
        bail!(
            "no memory identities: set memory.identities in {}",
            crate::config::config_path().display()
        );
    }
    let mut out = vec![];
    for path in paths {
        let file = age::IdentityFile::from_file(path.to_string_lossy().into_owned())
            .with_context(|| format!("reading identity {}", path.display()))?;
        out.extend(
            file.into_identities()
                .map_err(|e| anyhow!("identity {}: {e}", path.display()))?,
        );
    }
    Ok(out)
}

pub fn encrypt(config: &Config, plaintext: &[u8]) -> Result<Vec<u8>> {
    let recipients = recipients(config)?;
    let encryptor = age::Encryptor::with_recipients(
        recipients.iter().map(|r| r.as_ref() as &dyn age::Recipient),
    )
    .map_err(|e| {
        anyhow!("{e} (post-quantum and classic keys cannot be mixed in memory.recipients)")
    })?;
    let mut out = vec![];
    let mut writer = encryptor.wrap_output(&mut out)?;
    writer.write_all(plaintext)?;
    writer.finish()?;
    Ok(out)
}

pub fn decrypt(config: &Config, ciphertext: &[u8]) -> Result<Vec<u8>> {
    let identities = identities(config)?;
    let decryptor = age::Decryptor::new(ciphertext)?;
    let mut reader =
        match decryptor.decrypt(identities.iter().map(|i| i.as_ref() as &dyn age::Identity)) {
            Ok(reader) => reader,
            Err(age::DecryptError::NoMatchingKeys) => bail!(
                "none of your keys can open {BUNDLE}: it is encrypted to {}, and clawmux tried {}. \
             Use the key the other machines use (memory.identities), or have one of them add \
             your public key to memory.recipients and export again",
                describe_recipients(ciphertext),
                identity_paths(config)
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Err(e) => bail!("cannot decrypt {BUNDLE}: {e}"),
        };
    let mut out = vec![];
    reader.read_to_end(&mut out)?;
    Ok(out)
}

// The repository.

fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn git_ok(repo: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub fn repo_path(config: &Config, given: Option<&str>) -> Result<PathBuf> {
    let Some(path) = given
        .map(str::to_string)
        .or_else(|| config.memory.repo.clone())
    else {
        bail!(
            "no memory repository: pass --repo or set memory.repo in {}",
            crate::config::config_path().display()
        );
    };
    let path = expand(&path);
    if !git_ok(&path, &["rev-parse", "--git-dir"]) {
        bail!(
            "{} is not a git repository (clone your private memory repository there)",
            path.display()
        );
    }
    Ok(fs::canonicalize(path)?)
}

fn has_upstream(repo: &Path) -> bool {
    git_ok(repo, &["rev-parse", "--abbrev-ref", "@{upstream}"])
}

fn pull(repo: &Path) -> Result<()> {
    // A clone made while the remote was empty tracks nothing yet: track the
    // remote's branch of the same name once it exists.
    if !has_upstream(repo) && git_ok(repo, &["remote", "get-url", "origin"]) {
        git(repo, &["fetch", "--quiet", "origin"])?;
        let branch = git(repo, &["symbolic-ref", "--short", "HEAD"])?;
        let tracked = format!("origin/{branch}");
        if git_ok(repo, &["rev-parse", "--verify", "--quiet", &tracked]) {
            git(repo, &["pull", "--ff-only", "--quiet", "origin", &branch])?;
            git(
                repo,
                &["branch", "--quiet", &format!("--set-upstream-to={tracked}")],
            )?;
        }
    }
    if has_upstream(repo) {
        git(repo, &["pull", "--ff-only", "--quiet"]).context(
            "the memory repository has diverged from its remote; resolve it with git first",
        )?;
    }
    Ok(())
}

fn read_bundle(config: &Config, repo: &Path) -> Result<Files> {
    let path = repo.join(BUNDLE);
    if !path.exists() {
        return Ok(Files::new());
    }
    let plain = decrypt(config, &fs::read(&path)?)?;
    let bundle: Bundle = serde_json::from_slice(&plain).context("reading the decrypted memory")?;
    if bundle.format > FORMAT {
        bail!(
            "{BUNDLE} has format {} from a newer {NAME}; upgrade first",
            bundle.format
        );
    }
    Ok(bundle.files)
}

fn write_bundle(config: &Config, repo: &Path, files: &Files) -> Result<()> {
    let plain = serde_json::to_vec(&Bundle {
        format: FORMAT,
        files: files.clone(),
    })?;
    let tmp = repo.join(format!(".{BUNDLE}.tmp"));
    fs::write(&tmp, encrypt(config, &plain)?)?;
    fs::rename(tmp, repo.join(BUNDLE))?;
    let note = repo.join(NOTE);
    if !note.exists() {
        fs::write(
            note,
            format!(
                "# Claude memory\n\nWritten by `{NAME} memory`. `{BUNDLE}` is age-encrypted; \
                 keep this repository private anyway.\n"
            ),
        )?;
    }
    Ok(())
}

/// Commit if anything changed; whether it did.
fn commit(repo: &Path, action: &str) -> Result<bool> {
    git(repo, &["add", "--", BUNDLE, NOTE])?;
    if git_ok(repo, &["diff", "--cached", "--quiet"]) {
        return Ok(false);
    }
    git(
        repo,
        &[
            "commit",
            "--quiet",
            "-m",
            &format!("{NAME} memory {action}"),
        ],
    )?;
    Ok(true)
}

/// GitHub's owner and repository in a remote URL.
pub fn github_repo(url: &str) -> Option<(String, String)> {
    let rest = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))
        .or_else(|| url.strip_prefix("https://github.com/"))
        .or_else(|| url.strip_prefix("http://github.com/"))?;
    let rest = rest.trim_end_matches('/').trim_end_matches(".git");
    let (owner, repo) = rest.split_once('/')?;
    (!owner.is_empty() && !repo.is_empty() && !repo.contains('/'))
        .then(|| (owner.into(), repo.into()))
}

#[derive(Debug, PartialEq)]
pub enum Check {
    Private,
    Public,
    Unknown(String),
}

/// What GitHub says about a repository to someone without credentials.
fn anonymous_check(owner: &str, repo: &str) -> Check {
    let url = format!("https://api.github.com/repos/{owner}/{repo}");
    let output = Command::new("curl")
        .args([
            "-s",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "-H",
            "User-Agent: clawmux",
            &url,
        ])
        .env_remove("GITHUB_TOKEN")
        .output();
    match output.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()) {
        Ok(code) if code == "404" => Check::Private,
        Ok(code) if code == "200" => Check::Public,
        Ok(code) => Check::Unknown(format!("anonymous GitHub API answered {code}")),
        Err(e) => Check::Unknown(format!("curl: {e}")),
    }
}

/// What `gh` (with its login) says about a repository.
fn gh_check(owner: &str, repo: &str) -> Check {
    let output = Command::new("gh")
        .args(["api", &format!("repos/{owner}/{repo}"), "--jq", ".private"])
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(o) if o.status.success() => match String::from_utf8_lossy(&o.stdout).trim() {
            "true" => Check::Private,
            "false" => Check::Public,
            other => Check::Unknown(format!("gh answered {other:?}")),
        },
        Ok(o) => Check::Unknown(format!("gh: {}", String::from_utf8_lossy(&o.stderr).trim())),
        Err(e) => Check::Unknown(format!("gh: {e}")),
    }
}

/// Decide from both checks: any sign of public refuses, and at least one
/// check must confirm private.
pub fn judge(anonymous: &Check, authenticated: &Check) -> Result<()> {
    if *anonymous == Check::Public || *authenticated == Check::Public {
        bail!(
            "the memory repository is PUBLIC on GitHub; refusing to push (make it private first)"
        );
    }
    if *anonymous == Check::Private || *authenticated == Check::Private {
        return Ok(());
    }
    bail!(
        "cannot confirm the memory repository is private ({anonymous:?}; {authenticated:?}); refusing to push"
    )
}

pub fn verify_private(config: &Config, url: &str, allow_unverified: bool) -> Result<()> {
    match github_repo(url) {
        Some((owner, repo)) => judge(&anonymous_check(&owner, &repo), &gh_check(&owner, &repo)),
        None if allow_unverified || config.memory.allow_unverified_remote => Ok(()),
        None => bail!(
            "cannot check that {url} is private (only GitHub remotes can be checked); \
             pass --allow-unverified-remote or set memory.allow_unverified_remote"
        ),
    }
}

/// Whether the branch has commits its remote lacks (all of them without an upstream).
fn ahead(repo: &Path) -> bool {
    if !git_ok(repo, &["rev-parse", "--verify", "--quiet", "HEAD"]) {
        return false;
    }
    if !has_upstream(repo) {
        return true;
    }
    git(repo, &["rev-list", "--count", "@{upstream}..HEAD"]).is_ok_and(|n| n != "0")
}

fn push(config: &Config, repo: &Path, allow_unverified: bool) -> Result<bool> {
    let remote = if has_upstream(repo) {
        let upstream = git(repo, &["rev-parse", "--abbrev-ref", "@{upstream}"])?;
        upstream.split('/').next().unwrap_or("origin").to_string()
    } else if git_ok(repo, &["remote", "get-url", "origin"]) {
        "origin".into()
    } else {
        return Ok(false);
    };
    let url = git(repo, &["remote", "get-url", &remote])?;
    verify_private(config, &url, allow_unverified)?;
    if has_upstream(repo) {
        git(repo, &["push", "--quiet"])?;
    } else {
        git(repo, &["push", "--quiet", "-u", &remote, "HEAD"])?;
    }
    Ok(true)
}

// What was last synced, per repository.

fn base_path(repo: &Path) -> PathBuf {
    let id = hash(&repo.to_string_lossy());
    state_dir()
        .join("memory")
        .join(format!("{}.json", &id[..16]))
}

fn load_base(repo: &Path) -> BTreeMap<String, String> {
    fs::read_to_string(base_path(repo))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_base(repo: &Path, base: &BTreeMap<String, String>) -> Result<()> {
    let path = base_path(repo);
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, serde_json::to_string_pretty(base)?)?;
    Ok(())
}

// Merging.

#[derive(Debug, PartialEq)]
pub enum Action {
    WriteLocal(String),
    DeleteLocal,
    WriteRemote(String),
    DeleteRemote,
    /// Both changed: keep local, save the remote text aside.
    Conflict(String),
}

/// The three-way decision for one key. `base` is the hash at the last sync.
pub fn merge(
    local: Option<&String>,
    remote: Option<&String>,
    base: Option<&String>,
) -> Option<Action> {
    let (l, r) = (local.map(|t| hash(t)), remote.map(|t| hash(t)));
    if l == r {
        return None;
    }
    let changed_local = l.as_ref() != base;
    let changed_remote = r.as_ref() != base;
    match (changed_local, changed_remote) {
        (false, _) => Some(match remote {
            Some(text) => Action::WriteLocal(text.clone()),
            None => Action::DeleteLocal,
        }),
        (true, false) => Some(match local {
            Some(text) => Action::WriteRemote(text.clone()),
            None => Action::DeleteRemote,
        }),
        (true, true) => Some(match (local, remote) {
            (Some(_), Some(text)) => Action::Conflict(text.clone()),
            // One side deleted, the other edited: keep the edit.
            (None, Some(text)) => Action::WriteLocal(text.clone()),
            (Some(text), None) => Action::WriteRemote(text.clone()),
            (None, None) => unreachable!("equal hashes return early"),
        }),
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Export,
    Import,
    Sync,
}

pub struct Options {
    pub dry_run: bool,
    pub push: bool,
    pub prune: bool,
    pub force: bool,
    pub allow_unverified_remote: bool,
}

pub fn run(
    config: &Config,
    repo: Option<&str>,
    scope: &Scope,
    mode: Mode,
    options: &Options,
) -> Result<()> {
    let repo = repo_path(config, repo)?;
    if !options.dry_run {
        pull(&repo)?;
    }
    let local = local_files(config, scope)?;
    let mut remote = read_bundle(config, &repo)?;
    let mut base = load_base(&repo);
    let keys: BTreeSet<String> = local
        .keys()
        .chain(remote.keys().filter(|k| scope.contains(k)))
        .chain(base.keys().filter(|k| scope.contains(k)))
        .cloned()
        .collect();
    let mut report: Vec<String> = vec![];
    let mut conflicts = 0;
    let mut remote_changed = false;
    for key in keys {
        let (l, r) = (local.get(&key), remote.get(&key));
        let action = match mode {
            Mode::Sync => merge(l, r, base.get(&key)),
            Mode::Export => match (l, r) {
                (Some(text), _) if l.map(|t| hash(t)) != r.map(|t| hash(t)) => {
                    Some(Action::WriteRemote(text.clone()))
                }
                (None, Some(_)) if options.prune => Some(Action::DeleteRemote),
                _ => None,
            },
            Mode::Import => match (l, r) {
                (_, Some(text)) if l.map(|t| hash(t)) != r.map(|t| hash(t)) => {
                    let untouched = l.map(|t| hash(t)).as_ref() == base.get(&key) || l.is_none();
                    if untouched || options.force {
                        Some(Action::WriteLocal(text.clone()))
                    } else {
                        report.push(format!("kept local {key} (changed here since the last sync; --force overwrites)"));
                        None
                    }
                }
                (Some(text), None) if options.prune => {
                    if base.get(&key) == Some(&hash(text)) || options.force {
                        Some(Action::DeleteLocal)
                    } else {
                        None
                    }
                }
                _ => None,
            },
        };
        let Some(action) = action else {
            // In step: remember it.
            if let (Some(t), Some(u)) = (l, r)
                && hash(t) == hash(u)
                && !options.dry_run
            {
                base.insert(key.clone(), hash(t));
            }
            continue;
        };
        let describe = match &action {
            Action::WriteLocal(_) => format!("← {key}"),
            Action::DeleteLocal => format!("✗ local {key}"),
            Action::WriteRemote(_) => format!("→ {key}"),
            Action::DeleteRemote => format!("✗ remote {key}"),
            Action::Conflict(_) => format!("! conflict {key}: kept local"),
        };
        report.push(describe);
        if options.dry_run {
            continue;
        }
        match action {
            Action::WriteLocal(text) => {
                let path = local_path(config, &key)?;
                fs::create_dir_all(path.parent().unwrap())?;
                fs::write(&path, &text)?;
                base.insert(key, hash(&text));
            }
            Action::DeleteLocal => {
                let path = local_path(config, &key)?;
                let _ = fs::remove_file(&path);
                base.remove(&key);
            }
            Action::WriteRemote(text) => {
                base.insert(key.clone(), hash(&text));
                remote.insert(key, text);
                remote_changed = true;
            }
            Action::DeleteRemote => {
                remote.remove(&key);
                base.remove(&key);
                remote_changed = true;
            }
            Action::Conflict(theirs) => {
                conflicts += 1;
                let aside = state_dir()
                    .join("memory/conflicts")
                    .join(chrono::Local::now().format("%Y%m%d-%H%M%S").to_string())
                    .join(&key);
                fs::create_dir_all(aside.parent().unwrap())?;
                fs::write(&aside, theirs)?;
                report.push(format!("  the other version is in {}", aside.display()));
                let mine = local[&key].clone();
                base.insert(key.clone(), hash(&mine));
                remote.insert(key, mine);
                remote_changed = true;
            }
        }
    }
    for line in &report {
        println!("{line}");
    }
    if options.dry_run {
        println!("dry run: nothing changed");
        return Ok(());
    }
    if remote_changed {
        write_bundle(config, &repo, &remote)?;
    }
    let action = match mode {
        Mode::Export => "export",
        Mode::Import => "import",
        Mode::Sync => "sync",
    };
    let committed = mode != Mode::Import && commit(&repo, action)?;
    save_base(&repo, &base)?;
    // Also pushes what an earlier run committed but could not push.
    let pushed = if mode != Mode::Import && options.push && ahead(&repo) {
        push(config, &repo, options.allow_unverified_remote)?
    } else {
        false
    };
    let changes = report.iter().filter(|l| !l.starts_with("  ")).count();
    println!(
        "{action}: {changes} change(s){}{}{}",
        if conflicts > 0 {
            format!(", {conflicts} conflict(s)")
        } else {
            String::new()
        },
        if committed { ", committed" } else { "" },
        if pushed { ", pushed" } else { "" }
    );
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

    fn s(t: &str) -> String {
        t.to_string()
    }

    #[test]
    fn three_way_merge() {
        let (a, b, c) = (s("a"), s("b"), s("c"));
        let ha = hash(&a);
        // Unchanged on both sides.
        assert_eq!(merge(Some(&a), Some(&a), Some(&ha)), None);
        // Remote edited.
        assert_eq!(
            merge(Some(&a), Some(&b), Some(&ha)),
            Some(Action::WriteLocal(b.clone()))
        );
        // Local edited.
        assert_eq!(
            merge(Some(&b), Some(&a), Some(&ha)),
            Some(Action::WriteRemote(b.clone()))
        );
        // Both edited differently.
        assert_eq!(
            merge(Some(&b), Some(&c), Some(&ha)),
            Some(Action::Conflict(c.clone()))
        );
        // Remote deleted, local untouched.
        assert_eq!(merge(Some(&a), None, Some(&ha)), Some(Action::DeleteLocal));
        // Local deleted, remote untouched.
        assert_eq!(merge(None, Some(&a), Some(&ha)), Some(Action::DeleteRemote));
        // Local deleted, remote edited: keep the edit.
        assert_eq!(
            merge(None, Some(&b), Some(&ha)),
            Some(Action::WriteLocal(b.clone()))
        );
        // New on one side, never synced.
        assert_eq!(
            merge(Some(&a), None, None),
            Some(Action::WriteRemote(a.clone()))
        );
        assert_eq!(
            merge(None, Some(&a), None),
            Some(Action::WriteLocal(a.clone()))
        );
        // New on both sides with different text.
        assert_eq!(merge(Some(&a), Some(&b), None), Some(Action::Conflict(b)));
    }

    #[test]
    fn github_urls() {
        let want = Some((s("me"), s("mem")));
        assert_eq!(github_repo("git@github.com:me/mem.git"), want);
        assert_eq!(github_repo("ssh://git@github.com/me/mem"), want);
        assert_eq!(github_repo("https://github.com/me/mem.git"), want);
        assert_eq!(github_repo("https://gitlab.com/me/mem.git"), None);
        assert_eq!(github_repo("git@github.com:me"), None);
    }

    #[test]
    fn privacy_judgement() {
        let unknown = Check::Unknown("x".into());
        assert!(judge(&Check::Private, &Check::Private).is_ok());
        assert!(judge(&Check::Private, &unknown).is_ok());
        assert!(judge(&unknown, &Check::Private).is_ok());
        assert!(judge(&Check::Public, &Check::Private).is_err());
        assert!(judge(&Check::Private, &Check::Public).is_err());
        assert!(judge(&unknown, &unknown).is_err());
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
    fn encrypts_and_decrypts_with_an_age_key() {
        let dir = tempfile::tempdir().unwrap();
        let key = age::pq::Identity::generate();
        let key_file = dir.path().join("age.key");
        use age::secrecy::ExposeSecret;
        fs::write(&key_file, key.to_string().expose_secret()).unwrap();
        let mut config = Config::default();
        config.memory.recipients = vec![key.to_public().to_string()];
        config.memory.identities = vec![key_file.to_string_lossy().into_owned()];
        let secret = b"remember: the owner prefers short answers";
        let sealed = encrypt(&config, secret).unwrap();
        assert!(!sealed.windows(8).any(|w| w == b"remember"));
        assert_eq!(decrypt(&config, &sealed).unwrap(), secret);

        let other = age::pq::Identity::generate();
        fs::write(&key_file, other.to_string().expose_secret()).unwrap();
        let err = decrypt(&config, &sealed).unwrap_err().to_string();
        assert!(err.contains("encrypted to 1 post-quantum age key"), "{err}");
        assert!(err.contains("age.key"), "{err}");
    }

    #[test]
    fn rejects_unsafe_paths() {
        let mut config = Config::default();
        config.accounts.insert("a".into(), "/tmp/x".into());
        assert!(local_path(&config, "a/~-p/../../etc/passwd").is_err());
        assert!(local_path(&config, "a/~-p/notes.md").is_ok());
    }
}
