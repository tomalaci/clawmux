//! Session lifecycle: create, stop, resume, restart, archive, and the
//! supervisor that runs inside each tmux session.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::{Local, TimeZone};
use serde_json::{Map, Value, json};

use crate::claude;
use crate::config::{Config, NAME};
use crate::record::{self, ALL, Record};
use crate::tmux;

pub fn warn(message: &str) {
    eprintln!("{NAME}: warning: {message}");
}

pub fn now_iso() -> String {
    Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

fn stamp(epoch: i64) -> String {
    Local
        .timestamp_opt(epoch, 0)
        .single()
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

pub fn ago(epoch: i64) -> String {
    let seconds = Local::now().timestamp() - epoch;
    for (unit, size) in [("d", 86400), ("h", 3600), ("m", 60)] {
        if seconds >= size {
            return format!("{}{unit} ago", seconds / size);
        }
    }
    "just now".into()
}

fn duration(seconds: u64) -> String {
    let (days, rest) = (seconds / 86400, seconds % 86400);
    let (hours, minutes) = (rest / 3600, rest % 3600 / 60);
    if days > 0 {
        format!("{days}d {hours}h {minutes}m")
    } else {
        format!("{hours}h {minutes}m")
    }
}

fn self_exe() -> Result<PathBuf> {
    std::env::current_exe().context("finding clawmux's own executable")
}

/// Start the session's tmux session, running the supervisor.
fn start(config: &Config, record: &Record) -> Result<()> {
    if !Path::new(&record.workdir).is_dir() {
        bail!("working directory is gone: {}", record.workdir);
    }
    config.account_dir(&record.account)?;
    let exe = self_exe()?;
    // The tmux server may predate this call and still hold Claude's variables.
    let held = tmux::tmux_quiet(&["show-environment", "-g"]).unwrap_or_default();
    let mut command: Vec<String> = vec!["env".into()];
    for line in held.lines() {
        let key = line.split('=').next().unwrap_or("");
        if tmux::inherited(key) {
            command.push(format!("--unset={key}"));
        }
    }
    command.extend([
        exe.to_string_lossy().into_owned(),
        "run".into(),
        record.name.clone(),
    ]);
    let mut args = vec![
        "new-session",
        "-d",
        "-s",
        &record.name,
        "-c",
        &record.workdir,
        "--",
    ];
    args.extend(command.iter().map(String::as_str));
    tmux::tmux(&args)?;
    let marked = tmux::tmux(&[
        "set-option",
        "-t",
        &tmux::pane(&record.name),
        tmux::MARK_OPTION,
        "1",
    ])
    .and_then(|_| {
        tmux::tmux(&[
            "set-option",
            "-t",
            &tmux::pane(&record.name),
            "status-right",
            " detach: Ctrl-b d ",
        ])
    });
    if let Err(e) = marked {
        tmux::tmux_quiet(&["kill-session", "-t", &tmux::session(&record.name)]);
        return Err(e);
    }
    // A command that fails at once ends the tmux session: report it.
    sleep(Duration::from_millis(1500));
    if !tmux::has(&record.name) {
        bail!(
            "{} exited right after starting: {}",
            record.name,
            command.join(" ")
        );
    }
    let screen = tmux::capture(&record.name)
        .unwrap_or_default()
        .to_lowercase();
    if screen.contains("trust") && screen.contains("folder") {
        warn(&format!(
            "Claude asks whether to trust {}; answer it once with `{NAME} attach {}` \
             (Remote Control waits until then)",
            record.workdir, record.name
        ));
    }
    record.mark_stopped(false)
}

/// End the tmux session: tmux hangs up on the supervisor and Claude, which
/// keeps its conversation on disk as it goes.
fn stop(record: &Record) -> Result<()> {
    tmux::tmux_quiet(&["kill-session", "-t", &tmux::session(&record.name)]);
    for _ in 0..25 {
        if !tmux::has(&record.name) {
            return Ok(());
        }
        sleep(Duration::from_millis(200));
    }
    bail!("{} did not stop", record.name)
}

/// What `create` was asked for.
pub struct NewSession<'a> {
    pub name: &'a str,
    pub group: &'a str,
    pub root: bool,
    pub workdir: Option<&'a str>,
    /// An existing conversation to take over.
    pub adopt: Option<&'a str>,
    pub account: Option<&'a str>,
    pub force_account: bool,
}

pub fn create(config: &Config, new: NewSession) -> Result<()> {
    let NewSession {
        name,
        group,
        root,
        workdir,
        adopt,
        account,
        force_account,
    } = new;
    record::valid_name(name)?;
    record::valid_group(group)?;
    if Record::exists(name) {
        bail!("a session named {name:?} already exists");
    }
    if Record::archived_exists(name) {
        bail!("an archived session is named {name:?} (`{NAME} unarchive {name}`)");
    }
    if tmux::has(name) {
        bail!("a tmux session named {name:?} already exists");
    }
    let account = config.account_for(group, account, force_account)?;
    let config_dir = config.account_dir(&account)?;
    if let Some(hint) = claude::login_hint(&account, &config_dir) {
        warn(&hint);
    }
    let (session_id, workdir) = match adopt {
        Some(id) => {
            let (id, dir) = adopt_conversation(id, workdir, &config_dir)?;
            (id, Some(dir))
        }
        None => (
            uuid::Uuid::new_v4().to_string(),
            workdir.map(str::to_string),
        ),
    };
    let used: Vec<String> = claude::names_in_use(name, &config_dir)
        .into_iter()
        .filter(|(_, id)| *id != session_id)
        .map(|(label, _)| label)
        .collect();
    if !used.is_empty() {
        bail!("Claude already uses the name {name:?}: {}", used.join(", "));
    }
    let directory = match workdir {
        Some(dir) => crate::config::expand(&dir),
        None => std::env::current_dir()?,
    };
    let directory = fs::canonicalize(&directory)
        .with_context(|| format!("not a directory: {}", directory.display()))?;
    if !directory.is_dir() {
        bail!("not a directory: {}", directory.display());
    }
    let record = Record {
        name: name.into(),
        group: group.into(),
        workdir: directory.to_string_lossy().into_owned(),
        created: now_iso(),
        session_id,
        account,
        stopped: false,
    };
    // Saved first: the session's supervisor reads it.
    record.save()?;
    if let Err(e) = start(config, &record) {
        let _ = fs::remove_file(record.path());
        return Err(e);
    }
    println!("created {name} in {}", directory.display());
    if root {
        cmd_promote(name)?;
    }
    println!("  attach: {NAME} attach {name}   (detach: Ctrl-b d)");
    Ok(())
}

/// Check an existing conversation can be taken over; its ID and directory.
fn adopt_conversation(
    id: &str,
    workdir: Option<&str>,
    config_dir: &Path,
) -> Result<(String, String)> {
    let id = uuid::Uuid::parse_str(id)
        .map_err(|_| anyhow::anyhow!("not a session ID (a UUID): {id:?}"))?
        .to_string();
    let Some(transcript) = claude::transcript(config_dir, &id) else {
        bail!(
            "no Claude conversation {id} under {}",
            claude::projects_dir(config_dir).display()
        );
    };
    for agent in claude::agents(config_dir) {
        let same = agent.get("sessionId").and_then(Value::as_str) == Some(id.as_str());
        if same && agent.get("state").and_then(Value::as_str) != Some("done") {
            let agent_id = agent.get("id").and_then(Value::as_str).unwrap_or("?");
            bail!(
                "{id} is still running as background session {agent_id}; stop it first: claude stop {agent_id}"
            );
        }
    }
    for record in Record::all(false)?.into_iter().chain(Record::all(true)?) {
        if record.session_id == id {
            bail!("{id} already belongs to session {:?}", record.name);
        }
    }
    let recorded = claude::transcript_cwd(&transcript);
    match (workdir, recorded) {
        (None, Some(dir)) => Ok((id, dir)),
        (None, None) => bail!("cannot tell where {id} ran; pass the workdir"),
        (Some(dir), recorded) => {
            if let Some(recorded) = recorded {
                let given = fs::canonicalize(crate::config::expand(dir)).unwrap_or_default();
                if given != Path::new(&recorded) {
                    warn(&format!(
                        "{id} ran in {recorded}; Claude may not find it from {dir}"
                    ));
                }
            }
            Ok((id, dir.to_string()))
        }
    }
}

pub fn cmd_stop(name: &str) -> Result<()> {
    let record = Record::load(name)?;
    record.mark_stopped(true)?;
    if !tmux::has(name) {
        warn(&format!("{name} is already stopped"));
        return Ok(());
    }
    stop(&record)?;
    println!("stopped {name}");
    Ok(())
}

/// Start one stopped session, or every session that is down but was not
/// stopped on purpose (`all`, or a group's): after a reboot, the ones that
/// were running.
pub fn cmd_resume(config: &Config, name: Option<&str>, group: Option<&str>) -> Result<()> {
    if let Some(name) = name
        && name != ALL
    {
        let record = Record::load(name)?;
        if tmux::has(name) {
            warn(&format!("{name} is already running"));
            return Ok(());
        }
        start(config, &record)?;
        println!("resumed {name}");
        return Ok(());
    }
    let live = tmux::sessions();
    let root = record::root();
    let mut records: Vec<Record> = Record::all(false)?
        .into_iter()
        .filter(|r| group.is_none_or(|g| r.group == g))
        .filter(|r| !r.stopped && !live.contains(&r.name))
        .collect();
    // The root after the others, as with `restart all`.
    records.sort_by_key(|r| Some(&r.name) == root.as_ref());
    if records.is_empty() {
        println!(
            "nothing to resume (sessions stopped with `{NAME} stop` stay stopped: `{NAME} resume <name>`)"
        );
        return Ok(());
    }
    let mut failed = 0;
    for record in &records {
        match start(config, record) {
            Ok(()) => println!("resumed {}", record.name),
            Err(e) => {
                failed += 1;
                warn(&format!("{}: {e:#}", record.name));
            }
        }
    }
    if failed > 0 {
        bail!("{failed} of {} session(s) did not resume", records.len());
    }
    Ok(())
}

pub fn cmd_archive(name: &str) -> Result<()> {
    let record = Record::load(name)?;
    let was_root = record::root().as_deref() == Some(name);
    if tmux::has(name) {
        stop(&record)?;
    }
    record.mark_stopped(true)?;
    record.archive()?;
    println!("archived {name} (bring it back with `{NAME} unarchive {name}`)");
    if was_root {
        record::set_root(None)?;
        warn(&format!(
            "{name} was the root session; there is none now (`{NAME} promote <name>`)"
        ));
    }
    Ok(())
}

pub fn cmd_unarchive(name: &str) -> Result<()> {
    Record::unarchive(name)?;
    println!("unarchived {name} (start it with `{NAME} resume {name}`)");
    Ok(())
}

/// What `restart --notify` types into a restarted session.
/// Tell the root session about trouble in another one. Best effort: the
/// supervisor carries on whether or not the root is there to hear it.
fn alert_root(from: &str, text: &str) {
    let Some(root) = record::root() else { return };
    if root == from || !tmux::has(&root) {
        return;
    }
    let message = format!("[{NAME}] {text}");
    match tmux::paste(&root, &message, true) {
        Ok(()) => println!("{NAME}: told the root session, {root}."),
        Err(e) => println!("{NAME}: could not tell the root session {root}: {e:#}"),
    }
}

/// Print the root session.
pub fn cmd_root() -> Result<()> {
    match record::root() {
        Some(root) => println!("{root}"),
        None => println!("no root session (`{NAME} promote <name>`)"),
    }
    Ok(())
}

/// Make a session the root, replacing the current one: there is only ever one.
pub fn cmd_promote(name: &str) -> Result<()> {
    Record::load(name)?;
    let previous = record::root();
    if previous.as_deref() == Some(name) {
        println!("{name} is already the root session");
        return Ok(());
    }
    record::set_root(Some(name))?;
    match previous {
        Some(p) => println!("{name} is the root session ({p} no longer is)"),
        None => println!("{name} is the root session"),
    }
    Ok(())
}

/// Stop a session being the root, leaving none.
pub fn cmd_demote(name: &str) -> Result<()> {
    Record::load(name)?;
    match record::root() {
        Some(root) if root == name => {
            record::set_root(None)?;
            println!("{name} is no longer the root session; there is none now");
            Ok(())
        }
        Some(root) => bail!("{name} is not the root session ({root} is)"),
        None => bail!("{name} is not the root session (there is none)"),
    }
}

fn notify_text() -> String {
    format!(
        "[{NAME}] This session was just restarted (`{NAME} restart --notify`, {}). \
         Continue where you left off if a task was in progress; \
         otherwise acknowledge in one line and wait.",
        Local::now().format("%Y-%m-%d %H:%M %Z")
    )
}

/// Claude's input prompt, shown once it is ready for a message.
const READY_MARK: char = '\u{276f}';

/// Wait until the screen shows Claude's prompt and stays unchanged.
pub fn wait_ready(name: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let mut last = String::new();
    while Instant::now() < deadline {
        sleep(Duration::from_millis(1500));
        if !tmux::has(name) {
            return false;
        }
        let screen = tmux::screen(name);
        let prompt = screen
            .lines()
            .any(|l| l.trim_start().starts_with(READY_MARK));
        // A trust question marks its choice with the same arrow.
        if prompt && !screen.to_lowercase().contains("trust") && screen == last {
            return true;
        }
        last = screen;
    }
    false
}

fn running_names(group: Option<&str>) -> Result<Vec<String>> {
    let live = tmux::sessions();
    Ok(Record::all(false)?
        .into_iter()
        .filter(|r| group.is_none_or(|g| r.group == g))
        .map(|r| r.name)
        .filter(|n| live.contains(n))
        .collect())
}

/// Restart in a detached worker, so the caller's own session can be among
/// them. The worker runs in its own process session with no terminal, so
/// ending the caller's tmux session does not end it. The caller follows the
/// worker's log until it finishes, or until the caller itself is ended.
/// Restart one session, every running one (`all`), or the running ones of a group.
pub fn cmd_restart(name: Option<&str>, group: Option<&str>, notify: bool) -> Result<()> {
    let mut names = match (name, group) {
        (Some(name), None) if name != ALL => {
            Record::load(name)?;
            vec![name.to_string()]
        }
        (_, group) => {
            let names = running_names(group)?;
            if names.is_empty() {
                match group {
                    Some(g) => warn(&format!("no sessions of group {g:?} are running")),
                    None => warn("no sessions are running"),
                }
                return Ok(());
            }
            names
        }
    };
    let caller = tmux::caller_session();
    // The root after the others, so it can check on them; the caller's own
    // session last of all, as restarting it ends this process.
    let root = record::root();
    names.sort_by_key(|n| (Some(n) == caller.as_ref(), Some(n) == root.as_ref()));
    fs::create_dir_all(record::logs_dir())?;
    let log = record::logs_dir().join(format!(
        "restart-{}-{}.log",
        Local::now().format("%Y%m%d-%H%M%S"),
        std::process::id()
    ));
    let output = fs::File::create(&log)?;
    let mut command = Command::new(self_exe()?);
    tmux::clean_env(&mut command);
    command.arg("restart-worker");
    if notify {
        command.arg("--notify");
    }
    command
        .args(&names)
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output);
    // SAFETY: setsid is async-signal-safe and only detaches the child.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut worker = command.spawn()?;
    if let Some(caller) = &caller
        && names.contains(caller)
    {
        println!("{caller} restarts last; the log is {}", log.display());
    }
    let mut shown = 0;
    let status = loop {
        let status = worker.try_wait()?;
        let mut text = String::new();
        if let Ok(mut f) = fs::File::open(&log) {
            let _ = f.read_to_string(&mut text);
        }
        if text.len() > shown {
            print!("{}", &text[shown..]);
            std::io::stdout().flush()?;
            shown = text.len();
        }
        if let Some(status) = status {
            break status;
        }
        sleep(Duration::from_millis(300));
    };
    let _ = fs::remove_file(&log);
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

pub fn cmd_restart_worker(config: &Config, names: &[String], notify: bool) -> Result<()> {
    let mut failed = false;
    let mut restarted = vec![];
    for name in names {
        let result = Record::load(name).and_then(|record| {
            if tmux::has(name) {
                stop(&record)?;
            }
            start(config, &record)
        });
        match result {
            Ok(()) => {
                println!("restarted {name}");
                restarted.push(name);
            }
            Err(e) => {
                println!("{NAME}: error: {name}: {e:#}");
                failed = true;
            }
        }
    }
    // After all restarts, so the sessions start up side by side.
    if notify {
        for name in restarted {
            if !wait_ready(name, Duration::from_secs(120)) {
                println!("{NAME}: error: notifying {name}: not ready within 2 minutes");
                failed = true;
                continue;
            }
            match tmux::paste(name, &notify_text(), true) {
                Ok(()) => println!("notified {name}"),
                Err(e) => {
                    println!("{NAME}: error: notifying {name}: {e:#}");
                    failed = true;
                }
            }
        }
    }
    if failed {
        std::process::exit(1);
    }
    Ok(())
}

/// The supervisor inside the tmux pane: run Claude, start it again when it
/// exits, so quitting Claude never ends the session; `stop` does.
pub fn cmd_run(config: &Config, name: &str) -> Result<()> {
    let record = Record::load(name)?;
    let config_dir = config.account_dir(&record.account)?;
    // Ctrl-C belongs to Claude; the supervisor never dies of it.
    // SAFETY: ignoring SIGINT in this process only.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
    }
    let path = record::run_path(name);
    fs::create_dir_all(path.parent().unwrap())?;
    let mut runtime = Map::new();
    runtime.insert("supervisorPid".into(), json!(std::process::id()));
    runtime.insert("supervisorStarted".into(), json!(now_iso()));
    let mut starts = 0u64;
    let mut quick_exits = 0;
    loop {
        let argv = claude::command(&record, &config_dir);
        starts += 1;
        runtime.insert("starts".into(), json!(starts));
        runtime.insert("programStarted".into(), json!(now_iso()));
        runtime.insert("command".into(), json!(argv));
        fs::write(&path, serde_json::to_string_pretty(&runtime)? + "\n")?;
        let began = Instant::now();
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]);
        claude::command_env(&mut command, &config_dir);
        // SAFETY: restoring the default SIGINT disposition in the child.
        unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                Ok(())
            });
        }
        let status = match command.status() {
            Ok(s) => s.code().unwrap_or(-1),
            Err(e) => {
                println!("{NAME}: cannot start claude: {e}");
                127
            }
        };
        runtime.insert(
            "lastExit".into(),
            json!({"status": status, "at": now_iso()}),
        );
        fs::write(&path, serde_json::to_string_pretty(&runtime)? + "\n")?;
        quick_exits = if began.elapsed() < Duration::from_secs(15) {
            quick_exits + 1
        } else {
            0
        };
        println!(
            "\n{NAME}: claude exited (status {status}); the session stays up. \
             Detach with Ctrl-b d; stop it with `{NAME} stop {name}`."
        );
        if quick_exits >= 3 {
            println!("{NAME}: it exited right after starting 3 times in a row.");
            alert_root(
                name,
                &format!(
                    "Session {name} (group {}) exited right after starting 3 times in a row \
                     (last status {status}) and waits for someone to press Enter in it. \
                     Its screen: `{NAME} tail {name}`.",
                    record.group
                ),
            );
            print!("Press Enter to start it again... ");
            std::io::stdout().flush()?;
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            quick_exits = 0;
        } else {
            println!("{NAME}: starting it again in 3 seconds...");
            sleep(Duration::from_secs(3));
        }
    }
}

/// The supervised Claude process under the pane's process tree.
fn program_pid(pane_pid: u32) -> Option<u32> {
    let out = Command::new("ps")
        .args(["-eo", "pid=,ppid=,comm="])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let rows: Vec<(u32, u32, String)> = text
        .lines()
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            Some((
                parts.next()?.parse().ok()?,
                parts.next()?.parse().ok()?,
                parts.collect::<Vec<_>>().join(" "),
            ))
        })
        .collect();
    let mut queue = vec![pane_pid];
    while let Some(parent) = queue.pop() {
        for (pid, ppid, comm) in &rows {
            if *ppid == parent {
                if comm.contains("claude") {
                    return Some(*pid);
                }
                queue.push(*pid);
            }
        }
    }
    None
}

pub fn describe(config: &Config, name: &str) -> Result<Map<String, Value>> {
    let record = Record::load(name)?;
    let running = tmux::has(name);
    let config_dir = config.account_dir(&record.account)?;
    let mut facts = Map::new();
    facts.insert("name".into(), json!(name));
    facts.insert("state".into(), json!(record.state(running)));
    facts.insert("workdir".into(), json!(record.workdir));
    facts.insert("registered".into(), json!(record.created));
    facts.insert("group".into(), json!(record.group));
    facts.insert(
        "root".into(),
        json!(record::root().as_deref() == Some(name)),
    );
    facts.insert("account".into(), json!(record.account));
    facts.insert("configDir".into(), json!(config_dir));
    facts.insert("sessionId".into(), json!(record.session_id));
    if let Some(t) = claude::transcript(&config_dir, &record.session_id) {
        let size = fs::metadata(&t).map(|m| m.len()).unwrap_or(0);
        facts.insert("transcript".into(), json!(t));
        facts.insert(
            "transcriptSize".into(),
            json!(format!("{:.1} MB", size as f64 / 1e6)),
        );
    }
    let installed = claude::installed_version();
    if let Some(v) = &installed {
        facts.insert("installedVersion".into(), json!(v));
    }
    if let Ok(text) = fs::read_to_string(record::run_path(name))
        && let Ok(value) = serde_json::from_str::<Value>(&text)
    {
        facts.insert("supervisor".into(), value);
    }
    if !running {
        return Ok(facts);
    }
    let info = tmux::info(name)?;
    facts.insert("tmuxStarted".into(), json!(stamp(info.created)));
    facts.insert(
        "lastActivity".into(),
        json!(format!("{} ({})", stamp(info.activity), ago(info.activity))),
    );
    facts.insert("attachedClients".into(), json!(info.attached));
    let Some(pid) = program_pid(info.pid) else {
        facts.insert("process".into(), json!("not running (restarting?)"));
        return Ok(facts);
    };
    let proc = PathBuf::from("/proc").join(pid.to_string());
    facts.insert("pid".into(), json!(pid));
    if let Some(elapsed) = Command::new("ps")
        .args(["-o", "etimes=", "-p", &pid.to_string()])
        .output()
        .ok()
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .parse::<u64>()
                .ok()
        })
    {
        facts.insert("uptime".into(), json!(duration(elapsed)));
    }
    if let Ok(cwd) = fs::read_link(proc.join("cwd")) {
        facts.insert("cwd".into(), json!(cwd));
    }
    if let Ok(cmdline) = fs::read_to_string(proc.join("cmdline")) {
        facts.insert(
            "command".into(),
            json!(cmdline.trim_end_matches('\0').replace('\0', " ")),
        );
    }
    if let Ok(exe) = fs::read_link(proc.join("exe")) {
        let exe = exe.to_string_lossy().into_owned();
        let version = claude::version_of(&exe);
        facts.insert("executable".into(), json!(exe));
        if let Some(v) = &version {
            facts.insert("version".into(), json!(v));
        }
        facts.insert(
            "upToDate".into(),
            json!(installed.is_none() || version.is_none() || installed == version),
        );
    }
    // Claude's own record of the process (not a documented format).
    let live = config_dir.join("sessions").join(format!("{pid}.json"));
    let session: Value = fs::read_to_string(live)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null);
    if let Some(status) = session.get("status").and_then(Value::as_str) {
        facts.insert("activity".into(), json!(status));
    }
    if let Some(bridge) = session.get("bridgeSessionId").and_then(Value::as_str) {
        facts.insert(
            "remoteControl".into(),
            json!(format!("https://claude.ai/code/{bridge}")),
        );
    } else if let Some(link) = last_link(&tmux::capture(name).unwrap_or_default()) {
        facts.insert("remoteControl".into(), json!(link));
    }
    Ok(facts)
}

fn last_link(screen: &str) -> Option<String> {
    let marker = "https://claude.ai/code/session_";
    let start = screen.rfind(marker)?;
    let link: String = screen[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || "/:._-".contains(*c))
        .collect();
    Some(link)
}

pub fn cmd_describe(config: &Config, name: &str, as_json: bool) -> Result<()> {
    let mut facts = describe(config, name)?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&facts)?);
        return Ok(());
    }
    if let Some(supervisor) = facts.remove("supervisor") {
        if let Some(v) = supervisor.get("supervisorStarted") {
            facts.insert("supervisor started".into(), v.clone());
        }
        if let Some(v) = supervisor.get("starts") {
            facts.insert("program starts".into(), v.clone());
        }
        if let Some(last) = supervisor.get("lastExit") {
            facts.insert(
                "last exit".into(),
                json!(format!(
                    "status {} at {}",
                    last["status"],
                    last["at"].as_str().unwrap_or("")
                )),
            );
        }
    }
    if let Some(up) = facts.get("upToDate").and_then(Value::as_bool) {
        let text = if up {
            "yes".to_string()
        } else {
            format!(
                "no: {} is installed; restart to use it",
                facts
                    .get("installedVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
            )
        };
        facts.insert("upToDate".into(), json!(text));
    }
    print_table(&facts);
    Ok(())
}

fn print_table(facts: &Map<String, Value>) {
    let width = facts.keys().map(String::len).max().unwrap_or(0);
    for (label, value) in facts {
        let text = match value {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        println!("{label:<width$}  {text}");
    }
}

/// Move a session, running or not, to another group.
/// A session cannot change account (its conversation lives in that
/// account's directory), so a group bound to another account refuses it
/// unless `force`.
pub fn cmd_set_group(config: &Config, name: &str, group: &str, force: bool) -> Result<()> {
    record::valid_group(group)?;
    let mut record = Record::load(name)?;
    if let Some(bound) = config.group_account(group)
        && bound != record.account
        && !force
    {
        bail!(
            "group {group:?} runs under account {bound:?}, but {name} runs under {:?} \
             (--force-account moves it anyway)",
            record.account
        );
    }
    if record.group == group {
        println!("{name} is already in group {group}");
        return Ok(());
    }
    let old = std::mem::replace(&mut record.group, group.to_string());
    record.save()?;
    println!("moved {name} from group {old} to {group}");
    Ok(())
}

pub fn cmd_status(config: &Config, name: &str) -> Result<()> {
    let facts = describe(config, name)?;
    let keep = [
        "name",
        "group",
        "root",
        "state",
        "workdir",
        "account",
        "sessionId",
        "registered",
        "tmuxStarted",
        "lastActivity",
        "attachedClients",
        "activity",
        "pid",
        "process",
    ];
    let short: Map<String, Value> = facts
        .into_iter()
        .filter(|(k, _)| keep.contains(&k.as_str()))
        .collect();
    print_table(&short);
    Ok(())
}

pub fn cmd_tail(name: &str, lines: usize) -> Result<()> {
    Record::load(name)?;
    if !tmux::has(name) {
        warn(&format!("{name} is stopped: no lines available"));
        return Ok(());
    }
    let text = tmux::capture(name)?;
    let text = text.trim_end();
    if text.is_empty() {
        warn(&format!("{name} has no output yet"));
        return Ok(());
    }
    let all: Vec<&str> = text.lines().collect();
    println!("{}", all[all.len().saturating_sub(lines)..].join("\n"));
    Ok(())
}

pub fn cmd_attach(name: &str) -> Result<()> {
    Record::load(name)?;
    if !tmux::has(name) {
        bail!("{name} is stopped; start it with `{NAME} resume {name}`");
    }
    if std::env::var_os("TMUX").is_some() {
        tmux::tmux(&["switch-client", "-t", &tmux::session(name)])?;
        return Ok(());
    }
    let mut command = tmux::command();
    tmux::clean_env(&mut command);
    let err = command
        .args(["attach-session", "-t", &tmux::session(name)])
        .exec();
    Err(err).context("running tmux attach-session")
}

/// The label every sent message starts with, so the receiving Claude can tell
/// it from what a person typed at the keyboard.
pub fn send_label(sender: Option<&str>) -> Result<String> {
    match sender.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(format!("[{NAME} send]")),
        Some(s) => {
            if s.chars().any(|c| c.is_control() || c == '[' || c == ']') || s.len() > 80 {
                bail!("--from must be a short name without brackets or line breaks: {s:?}");
            }
            Ok(format!("[{NAME} send: {s}]"))
        }
    }
}

/// Type a message into a session's prompt, labelled as sent by clawmux.
pub fn cmd_send(
    name: &str,
    text: Option<String>,
    from: Option<String>,
    enter: bool,
    wait: bool,
) -> Result<()> {
    Record::load(name)?;
    // Without --from, a message sent from inside another clawmux session names it.
    let from = from.or_else(|| tmux::caller_session().filter(|s| Record::exists(s)));
    let label = send_label(from.as_deref())?;
    if !tmux::has(name) {
        bail!("{name} is stopped; start it with `{NAME} resume {name}`");
    }
    let text = match text {
        Some(t) => t,
        None => {
            let mut buf = String::new();
            std::io::stdin().read_to_string(&mut buf)?;
            buf
        }
    };
    let text = text.trim_end_matches('\n');
    if text.trim().is_empty() {
        bail!("nothing to send");
    }
    if wait && !wait_ready(name, Duration::from_secs(120)) {
        bail!("{name} did not show its prompt within 2 minutes");
    }
    tmux::paste(name, &format!("{label} {text}"), enter)?;
    println!("sent to {name} as {label}");
    Ok(())
}

pub struct Row {
    pub name: String,
    pub group: String,
    pub root: bool,
    pub state: String,
    pub activity: String,
    pub account: String,
    pub workdir: String,
}

/// Sessions ordered by group, then name; only `group`'s when given.
pub fn rows(archived: bool, group: Option<&str>) -> Result<Vec<Row>> {
    let live = if archived {
        Default::default()
    } else {
        tmux::sessions()
    };
    let mut records: Vec<Record> = Record::all(archived)?
        .into_iter()
        .filter(|r| group.is_none_or(|g| r.group == g))
        .collect();
    records.sort_by(|a, b| (&a.group, &a.name).cmp(&(&b.group, &b.name)));
    let root = record::root();
    Ok(records
        .into_iter()
        .map(|r| {
            let (state, activity) = if archived {
                ("archived".to_string(), "-".to_string())
            } else if live.contains(&r.name) {
                let activity = tmux::info(&r.name)
                    .map(|i| ago(i.activity))
                    .unwrap_or_default();
                ("running".to_string(), activity)
            } else {
                (r.state(false).to_string(), "-".to_string())
            };
            Row {
                root: root.as_ref() == Some(&r.name),
                name: r.name,
                group: r.group,
                state,
                activity,
                account: r.account,
                workdir: r.workdir,
            }
        })
        .collect())
}

pub fn format_rows(rows: &[Row]) -> Vec<String> {
    let header = ["GROUP", "NAME", "STATE", "ACTIVITY", "ACCOUNT"];
    let names: Vec<String> = rows
        .iter()
        .map(|r| {
            if r.root {
                format!("{} (root)", r.name)
            } else {
                r.name.clone()
            }
        })
        .collect();
    let cells: Vec<[&str; 5]> = rows
        .iter()
        .zip(&names)
        .map(|(r, name)| {
            [
                r.group.as_str(),
                name.as_str(),
                r.state.as_str(),
                r.activity.as_str(),
                r.account.as_str(),
            ]
        })
        .collect();
    let widths: Vec<usize> = (0..5)
        .map(|i| {
            cells
                .iter()
                .map(|c| c[i].len())
                .chain([header[i].len()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let line = |c: [&str; 5], workdir: &str| {
        let mut s = String::new();
        for (i, cell) in c.iter().enumerate() {
            s.push_str(&format!("{cell:<w$}  ", w = widths[i]));
        }
        s.push_str(workdir);
        s
    };
    let mut out = vec![line(header, "WORKDIR")];
    out.extend(cells.iter().zip(rows).map(|(c, r)| line(*c, &r.workdir)));
    out
}

pub fn cmd_list(
    archived: bool,
    group: Option<&str>,
    account: Option<&str>,
    as_json: bool,
) -> Result<()> {
    let rows: Vec<Row> = rows(archived, group)?
        .into_iter()
        .filter(|r| account.is_none_or(|a| r.account == a))
        .collect();
    if as_json {
        let list: Vec<Value> = rows
            .iter()
            .map(|r| json!({"name": r.name, "group": r.group, "root": r.root, "state": r.state, "activity": r.activity, "account": r.account, "workdir": r.workdir}))
            .collect();
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(());
    }
    if rows.is_empty() {
        if group.is_some() || account.is_some() {
            println!("no sessions match");
        } else if archived {
            println!("no archived sessions");
        } else {
            println!("no sessions (create one with `{NAME} create <name> --group <group>`)");
        }
        return Ok(());
    }
    for line in format_rows(&rows) {
        println!("{line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(duration(59), "0h 0m");
        assert_eq!(duration(3 * 3600 + 120), "3h 2m");
        assert_eq!(duration(2 * 86400 + 3600), "2d 1h 0m");
    }

    #[test]
    fn send_labels() {
        assert_eq!(send_label(None).unwrap(), "[clawmux send]");
        assert_eq!(send_label(Some("  ")).unwrap(), "[clawmux send]");
        assert_eq!(
            send_label(Some("web-api")).unwrap(),
            "[clawmux send: web-api]"
        );
        assert!(send_label(Some("x] [owner")).is_err());
        assert!(send_label(Some("a\nb")).is_err());
    }

    #[test]
    fn links() {
        let screen = "foo https://claude.ai/code/session_01ABC xyz\nbar https://claude.ai/code/session_02DEF\n";
        assert_eq!(
            last_link(screen).as_deref(),
            Some("https://claude.ai/code/session_02DEF")
        );
        assert_eq!(last_link("nothing"), None);
    }
}
