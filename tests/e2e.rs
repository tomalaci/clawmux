//! End-to-end tests: the real binary, a private tmux server, a fake `claude`
//! (tests/fixtures/claude) and a throwaway home directory.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread::sleep;
use std::time::{Duration, Instant};

struct Env {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    socket: String,
}

impl Env {
    fn new(tag: &str) -> Env {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let home = root.join("home");
        fs::create_dir_all(home.join(".config/clawmux")).unwrap();
        fs::create_dir_all(home.join(".claude")).unwrap();
        // A login, so `create` does not warn about it.
        fs::write(home.join(".claude/.credentials.json"), "{}").unwrap();
        let socket = format!("clawmux-test-{tag}-{}", std::process::id());
        Env {
            _dir: dir,
            root,
            home,
            socket,
        }
    }

    fn command(&self, home: &Path) -> Command {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let path = format!(
            "{}:{}",
            fixtures.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut command = Command::new(env!("CARGO_BIN_EXE_clawmux"));
        command
            .env_clear()
            .env("HOME", home)
            .env("PATH", path)
            .env("TERM", "xterm-256color")
            .env("CLAWMUX_TMUX_SOCKET", &self.socket)
            .env("TMUX_TMPDIR", &self.root)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid");
        command
    }

    fn run_in(&self, home: &Path, args: &[&str]) -> Output {
        self.command(home).args(args).output().unwrap()
    }

    fn ok_in(&self, home: &Path, args: &[&str]) -> String {
        let out = self.run_in(home, args);
        assert!(
            out.status.success(),
            "clawmux {args:?} failed:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn ok(&self, args: &[&str]) -> String {
        self.ok_in(&self.home.clone(), args)
    }

    fn fails(&self, args: &[&str]) -> String {
        let out = self.run_in(&self.home, args);
        assert!(!out.status.success(), "clawmux {args:?} should fail");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    fn wait_for(&self, args: &[&str], needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let out = self.run_in(&self.home, args);
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            if text.contains(needle) {
                return text;
            }
            assert!(
                Instant::now() < deadline,
                "no {needle:?} in `clawmux {args:?}`:\n{text}"
            );
            sleep(Duration::from_millis(300));
        }
    }
}

impl Env {
    /// What a reboot does to the sessions.
    fn kill_tmux(&self) {
        let _ = Command::new("tmux")
            .args(["-L", &self.socket, "kill-server"])
            .env("TMUX_TMPDIR", &self.root)
            .output();
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        self.kill_tmux();
    }
}

fn have(program: &str) -> bool {
    Command::new(program).arg("-V").output().is_ok()
        || Command::new(program).arg("--version").output().is_ok()
}

#[test]
fn session_lifecycle_send_and_messages() {
    if !have("tmux") || !have("python3") {
        eprintln!("skipped: needs tmux and python3");
        return;
    }
    let env = Env::new("life");
    let work = env.root.join("work");
    fs::create_dir_all(&work).unwrap();
    let work = work.to_string_lossy().into_owned();

    let out = env.ok(&["create", "alpha", "--group", "test", &work]);
    assert!(out.contains("created alpha"), "{out}");
    assert!(
        env.fails(&["create", "alpha", "--group", "test", &work])
            .contains("already exists")
    );
    assert!(
        env.fails(&["create", "all", "--group", "test", &work])
            .contains("reserved")
    );
    assert!(env.fails(&["create", "nogroup", &work]).contains("--group"));
    assert!(
        env.fails(&["create", "badgroup", "--group", "a b", &work])
            .contains("group must")
    );
    env.wait_for(&["list"], "running");

    // send labels every message; --from names the sender.
    assert!(
        env.ok(&["send", "alpha", "hello", "there"])
            .contains("[clawmux send]")
    );
    let text = env.wait_for(
        &["messages", "alpha", "-n", "5"],
        "echo: [clawmux send] hello there",
    );
    assert!(text.contains("── user"), "{text}");
    env.ok(&["send", "alpha", "--from", "tester", "second"]);
    env.wait_for(
        &["messages", "alpha", "-n", "1"],
        "echo: [clawmux send: tester] second",
    );
    assert!(
        env.fails(&["send", "alpha", "--from", "x] [owner", "sneaky"])
            .contains("--from")
    );

    // -n limits, --json gives one object per line.
    let json = env.ok(&["messages", "alpha", "-n", "2", "--json"]);
    let lines: Vec<serde_json::Value> = json
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1]["from"], "claude");

    let facts: serde_json::Value =
        serde_json::from_str(&env.ok(&["describe", "alpha", "--json"])).unwrap();
    assert_eq!(facts["state"], "running");
    assert_eq!(facts["group"], "test");
    assert_eq!(facts["workdir"], work.as_str());
    assert!(env.ok(&["tail", "alpha", "-n", "5"]).contains("echo:"));

    // Stop keeps the conversation; resume continues it.
    env.ok(&["stop", "alpha"]);
    assert!(env.ok(&["list"]).contains("stopped"));
    assert!(env.fails(&["send", "alpha", "x"]).contains("stopped"));
    env.ok(&["resume", "alpha"]);
    env.wait_for(&["list"], "running");
    env.ok(&["send", "alpha", "after resume"]);
    let text = env.wait_for(
        &["messages", "alpha", "-n", "10"],
        "echo: [clawmux send] after resume",
    );
    assert!(
        text.contains("hello there"),
        "the conversation continued: {text}"
    );

    // Restart with --notify types the restart notice at the prompt.
    let out = env.ok(&["restart", "alpha", "--notify"]);
    assert!(
        out.contains("restarted alpha") && out.contains("notified alpha"),
        "{out}"
    );
    env.wait_for(
        &["messages", "alpha", "-n", "1"],
        "[clawmux] This session was just restarted",
    );

    // Groups: list filters by them, restart --group takes a group's running sessions.
    assert!(env.ok(&["list", "--group", "test"]).contains("alpha"));
    assert!(
        env.ok(&["list", "--group", "nobody"])
            .contains("no sessions match")
    );
    let out = env.ok(&["restart", "--group", "test"]);
    assert!(out.contains("restarted alpha"), "{out}");
    assert!(
        env.fails(&["restart", "alpha", "--group", "test"])
            .contains("cannot be used")
    );
    assert!(env.fails(&["restart"]).contains("required"));
    env.ok(&["set-group", "alpha", "moved"]);
    let json = env.ok(&["list", "--json"]);
    assert!(json.contains("\"group\": \"moved\""), "{json}");

    // Archive hides it; unarchive brings it back stopped.
    env.ok(&["archive", "alpha"]);
    assert!(!env.ok(&["list"]).contains("alpha"));
    assert!(env.ok(&["list", "--archived"]).contains("alpha"));
    env.ok(&["unarchive", "alpha"]);
    assert!(env.ok(&["list"]).contains("stopped"));

    // After a reboot, `resume all` brings back the sessions that were
    // running, not the ones stopped on purpose.
    env.ok(&["create", "beta", "--group", "test", &work]);
    env.ok(&["create", "gamma", "--group", "other", &work]);
    env.ok(&["stop", "gamma"]);
    env.kill_tmux();
    let list = env.ok(&["list"]);
    assert!(list.contains("down"), "{list}");
    let out = env.ok(&["resume", "all"]);
    assert!(out.contains("resumed beta"), "{out}");
    assert!(!out.contains("alpha") && !out.contains("gamma"), "{out}");
    let facts: serde_json::Value =
        serde_json::from_str(&env.ok(&["describe", "gamma", "--json"])).unwrap();
    assert_eq!(facts["state"], "stopped");
    assert!(env.ok(&["resume", "all"]).contains("nothing to resume"));
    env.kill_tmux();
    let out = env.ok(&["resume", "--group", "other"]);
    assert!(out.contains("nothing to resume"), "{out}");
    let out = env.ok(&["resume", "--group", "test"]);
    assert!(out.contains("resumed beta"), "{out}");
}

/// `clawmux ... | head`: the reader is gone before the output is written.
#[test]
fn a_closed_pipe_is_not_a_crash() {
    use std::os::unix::process::ExitStatusExt;
    if !have("tmux") || !have("python3") {
        eprintln!("skipped: needs tmux and python3");
        return;
    }
    let env = Env::new("pipe");
    let work = env.root.join("work");
    fs::create_dir_all(&work).unwrap();
    let work = work.to_string_lossy().into_owned();
    env.ok(&["create", "alpha", "-g", "test", &work]);
    env.wait_for(&["list"], "running");

    let into_closed_pipe = |args: &[&str]| {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let out = env
            .command(&env.home)
            .args(args)
            .stdout(writer)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(stderr, "", "clawmux {args:?}");
        out.status
    };

    // Commands that only print end at the closed pipe (SIGPIPE is 13).
    for args in [
        &["list"][..],
        &["describe", "alpha"],
        &["describe", "alpha", "--json"],
        &["config"],
    ] {
        assert_eq!(into_closed_pipe(args).signal(), Some(13), "{args:?}");
    }

    // Commands that change something finish their work.
    assert!(into_closed_pipe(&["restart", "alpha"]).success());
    env.wait_for(&["list"], "running");
    assert!(into_closed_pipe(&["stop", "alpha"]).success());
    assert!(env.ok(&["list"]).contains("stopped"));
}

#[test]
fn messages_follow_prints_new_ones() {
    if !have("tmux") || !have("python3") {
        eprintln!("skipped: needs tmux and python3");
        return;
    }
    let env = Env::new("follow");
    let work = env.root.join("work");
    fs::create_dir_all(&work).unwrap();
    env.ok(&["create", "beta", "-g", "other", &work.to_string_lossy()]);
    env.wait_for(&["list"], "running");
    env.ok(&["send", "beta", "first"]);
    env.wait_for(&["messages", "beta"], "echo: [clawmux send] first");

    let log = env.root.join("follow.log");
    let mut follower = env
        .command(&env.home)
        .args(["messages", "beta", "-n", "0", "--follow"])
        .stdout(fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    sleep(Duration::from_secs(2));
    env.ok(&["send", "beta", "second"]);
    let deadline = Instant::now() + Duration::from_secs(20);
    let text = loop {
        let text = fs::read_to_string(&log).unwrap_or_default();
        if text.contains("echo: [clawmux send] second") || Instant::now() > deadline {
            break text;
        }
        sleep(Duration::from_millis(300));
    };
    follower.kill().unwrap();
    let _ = follower.wait();
    assert!(text.contains("echo: [clawmux send] second"), "{text}");
    assert!(!text.contains("first"), "-n 0 printed no history: {text}");
}

#[test]
fn root_hears_about_a_crashing_session() {
    if !have("tmux") || !have("python3") {
        eprintln!("skipped: needs tmux and python3");
        return;
    }
    let env = Env::new("root");
    let (calm, broken) = (env.root.join("calm"), env.root.join("broken"));
    fs::create_dir_all(&calm).unwrap();
    fs::create_dir_all(&broken).unwrap();
    assert!(env.ok(&["root"]).contains("no root session"));
    env.ok(&[
        "create",
        "boss",
        "-g",
        "ops",
        "--root",
        &calm.to_string_lossy(),
    ]);
    env.wait_for(&["list"], "running");
    assert_eq!(env.ok(&["root"]).trim(), "boss");
    assert!(env.ok(&["list"]).contains("boss (root)"));
    let facts: serde_json::Value =
        serde_json::from_str(&env.ok(&["describe", "boss", "--json"])).unwrap();
    assert_eq!(facts["root"], true);
    assert!(env.fails(&["promote", "nobody"]).contains("nobody"));
    assert!(env.fails(&["demote", "nobody"]).contains("nobody"));

    // The worker is created healthy, then breaks.
    env.ok(&["create", "worker", "-g", "app", &broken.to_string_lossy()]);
    // Promote moves the role; demote clears it; there is only ever one root.
    assert!(env.ok(&["promote", "worker"]).contains("boss no longer is"));
    assert!(env.fails(&["demote", "boss"]).contains("worker is"));
    env.ok(&["demote", "worker"]);
    assert!(env.ok(&["root"]).contains("no root session"));
    env.ok(&["promote", "boss"]);
    fs::write(broken.join("crash"), "").unwrap();
    env.ok(&["restart", "worker"]);
    let deadline = Instant::now() + Duration::from_secs(40);
    let text = loop {
        let text = env.ok(&["messages", "boss", "-n", "5"]);
        if text.contains("Session worker (group app) exited right after starting 3 times")
            || Instant::now() > deadline
        {
            break text;
        }
        sleep(Duration::from_millis(500));
    };
    assert!(
        text.contains("[clawmux] Session worker (group app)"),
        "{text}"
    );

    // restart all takes the root after the others.
    fs::remove_file(broken.join("crash")).unwrap();
    let out = env.ok(&["restart", "all"]);
    let (w, b) = (out.find("restarted worker"), out.find("restarted boss"));
    assert!(w.is_some() && b.is_some() && w < b, "{out}");

    // Archiving the root leaves none.
    env.ok(&["archive", "boss"]);
    assert!(env.ok(&["root"]).contains("no root session"));
}

#[test]
fn groups_pick_their_account() {
    if !have("tmux") || !have("python3") {
        eprintln!("skipped: needs tmux and python3");
        return;
    }
    let env = Env::new("accounts");
    fs::create_dir_all(env.home.join(".claude-work")).unwrap();
    fs::write(env.home.join(".claude-work/.credentials.json"), "{}").unwrap();
    fs::write(
        env.home.join(".config/clawmux/config.toml"),
        "default_account = \"personal\"\n\
         [accounts]\npersonal = \"~/.claude\"\nwork = \"~/.claude-work\"\n\
         [groups.acme]\naccount = \"work\"\n",
    )
    .unwrap();
    let work = env.root.join("work");
    fs::create_dir_all(&work).unwrap();
    let work = work.to_string_lossy().into_owned();
    assert!(env.ok(&["config"]).contains("acme"));

    // The group's account without --account; another one refused unless forced.
    env.ok(&["create", "job", "-g", "acme", &work]);
    let facts: serde_json::Value =
        serde_json::from_str(&env.ok(&["describe", "job", "--json"])).unwrap();
    assert_eq!(facts["account"], "work");
    assert!(
        env.fails(&[
            "create",
            "odd",
            "-g",
            "acme",
            "--account",
            "personal",
            &work
        ])
        .contains("runs under account \"work\"")
    );
    env.ok(&[
        "create",
        "odd",
        "-g",
        "acme",
        "--account",
        "personal",
        "--force-account",
        &work,
    ]);
    env.ok(&["create", "home", "-g", "mine", &work]);

    // list --account filters.
    let list = env.ok(&["list", "--account", "work"]);
    assert!(list.contains("job") && !list.contains("home"), "{list}");

    // A session cannot join a group bound to another account unless forced.
    assert!(
        env.fails(&["set-group", "home", "acme"])
            .contains("--force-account")
    );
    env.ok(&["set-group", "home", "acme", "--force-account"]);
}

#[test]
fn memory_export_and_import_between_two_machines() {
    let env = Env::new("memory");

    // Two machines with their own homes.
    let machine = |name: &str| {
        let home = env.root.join(name);
        let project = home.join("src/project");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(home.join(".config/clawmux")).unwrap();
        fs::write(
            home.join(".config/clawmux/config.toml"),
            "[accounts]\nme = \"~/.claude\"\n",
        )
        .unwrap();
        let key: String = project
            .to_string_lossy()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let memory = home.join(".claude/projects").join(key).join("memory");
        fs::create_dir_all(&memory).unwrap();
        (home, memory)
    };
    let (home_a, mem_a) = machine("a");
    let (home_b, mem_b) = machine("b");
    let read = |path: &Path| fs::read_to_string(path).unwrap();
    let bundle = |name: &str| env.root.join(name).to_string_lossy().into_owned();
    let export = |home: &Path, name: &str| {
        env.ok_in(home, &["memory", "export", "-o", &bundle(name)]);
    };
    let import = |home: &Path, name: &str, extra: &[&str]| {
        let path = bundle(name);
        let mut args = vec!["memory", "import", path.as_str()];
        args.extend(extra);
        env.ok_in(home, &args)
    };

    fs::write(mem_a.join("MEMORY.md"), "- [Prefs](prefs.md)\n").unwrap();
    fs::write(mem_a.join("prefs.md"), "short answers\n").unwrap();
    fs::write(mem_a.join("new.md"), "new fact\n").unwrap();
    assert!(
        env.ok_in(&home_a, &["memory", "list"])
            .contains("~-src-project")
    );

    // Export to a file (private) and to a pipe: the same plain JSON.
    export(&home_a, "a1.json");
    use std::os::unix::fs::PermissionsExt;
    let meta = fs::metadata(bundle("a1.json")).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    let piped = env.ok_in(&home_a, &["memory", "export"]);
    assert_eq!(piped, read(Path::new(&bundle("a1.json"))));
    assert!(piped.contains("me/~-src-project/prefs.md"), "{piped}");

    // B imports under its own home directory, here from standard input.
    let out = env
        .command(&home_b)
        .args(["memory", "import"])
        .stdin(fs::File::open(bundle("a1.json")).unwrap())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(read(&mem_b.join("prefs.md")), "short answers\n");

    // B edits and exports; A, untouched since its export, takes the edit.
    fs::write(mem_b.join("prefs.md"), "short answers, no emoji\n").unwrap();
    export(&home_b, "b1.json");
    import(&home_a, "b1.json", &[]);
    assert_eq!(read(&mem_a.join("prefs.md")), "short answers, no emoji\n");

    // Both edit: import keeps the local edit and saves the bundle's aside.
    fs::write(mem_b.join("prefs.md"), "from b\n").unwrap();
    export(&home_b, "b2.json");
    fs::write(mem_a.join("prefs.md"), "from a\n").unwrap();
    let out = import(&home_a, "b2.json", &[]);
    assert!(out.contains("kept local"), "{out}");
    assert_eq!(read(&mem_a.join("prefs.md")), "from a\n");
    let conflicts = home_a.join(".local/state/clawmux/memory/conflicts");
    assert!(conflicts.is_dir());

    // --dry-run changes nothing; --force replaces.
    let out = import(&home_a, "b2.json", &["--force", "--dry-run"]);
    assert!(out.contains("dry run"), "{out}");
    assert_eq!(read(&mem_a.join("prefs.md")), "from a\n");
    import(&home_a, "b2.json", &["--force"]);
    assert_eq!(read(&mem_a.join("prefs.md")), "from b\n");

    // A deletes a file: an older bundle does not bring it back.
    fs::remove_file(mem_a.join("new.md")).unwrap();
    let out = import(&home_a, "b2.json", &[]);
    assert!(
        out.contains("kept me/~-src-project/new.md deleted"),
        "{out}"
    );
    assert!(!mem_a.join("new.md").exists());

    // B removes it only with --prune.
    export(&home_a, "a2.json");
    import(&home_b, "a2.json", &[]);
    assert!(mem_b.join("new.md").exists());
    import(&home_b, "a2.json", &["--prune"]);
    assert!(!mem_b.join("new.md").exists());

    // An encrypted bundle gets a hint instead of a parse error.
    fs::write(bundle("x.age"), "age-encryption.org/v1\n").unwrap();
    let out = env.run_in(&home_a, &["memory", "import", &bundle("x.age")]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("decrypt it first"));
}
