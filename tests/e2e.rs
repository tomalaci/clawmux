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

impl Drop for Env {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-L", &self.socket, "kill-server"])
            .env("TMUX_TMPDIR", &self.root)
            .output();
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

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn memory_round_trip_between_two_machines() {
    if !have("git") {
        eprintln!("skipped: needs git");
        return;
    }
    let env = Env::new("memory");
    let remote = env.root.join("remote.git");
    git(
        &env.root,
        &[
            "init",
            "--quiet",
            "--bare",
            "-b",
            "main",
            remote.to_str().unwrap(),
        ],
    );

    // Two machines with their own homes, sharing one key and one remote.
    let machine = |name: &str| {
        let home = env.root.join(name);
        let project = home.join("src/project");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(home.join(".config/clawmux")).unwrap();
        let clone = home.join("memory");
        git(
            &env.root,
            &[
                "clone",
                "--quiet",
                remote.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        git(&clone, &["checkout", "--quiet", "-B", "main"]);
        fs::write(
            home.join(".config/clawmux/config.toml"),
            format!(
                "[accounts]\nme = \"~/.claude\"\n[memory]\nrepo = \"{}\"\n",
                clone.display()
            ),
        )
        .unwrap();
        let key: String = home
            .join("src/project")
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
    env.ok_in(&home_a, &["memory", "keygen"]);
    fs::copy(
        home_a.join(".config/clawmux/age.key"),
        home_b.join(".config/clawmux/age.key"),
    )
    .unwrap();

    fs::write(mem_a.join("MEMORY.md"), "- [Prefs](prefs.md)\n").unwrap();
    fs::write(mem_a.join("prefs.md"), "short answers\n").unwrap();
    assert!(
        env.ok_in(&home_a, &["memory", "list"])
            .contains("~-src-project")
    );

    // A remote that is not GitHub cannot be checked: refused without the flag.
    let refused = env.run_in(&home_a, &["memory", "export"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("cannot check"));
    let out = env.ok_in(&home_a, &["memory", "export", "--allow-unverified-remote"]);
    assert!(out.contains("pushed"), "{out}");

    // Nothing readable reaches the repository.
    let bundle = fs::read(home_a.join("memory/memory.age")).unwrap();
    assert!(!bundle.windows(5).any(|w| w == b"short"));
    assert!(!bundle.windows(7).any(|w| w == b"project"));

    // Machine B imports, under its own home directory.
    env.ok_in(&home_b, &["memory", "import"]);
    assert_eq!(
        fs::read_to_string(mem_b.join("prefs.md")).unwrap(),
        "short answers\n"
    );

    // B edits one file, A another: sync merges both.
    fs::write(mem_b.join("prefs.md"), "short answers, no emoji\n").unwrap();
    env.ok_in(&home_b, &["memory", "sync", "--allow-unverified-remote"]);
    fs::write(
        mem_a.join("MEMORY.md"),
        "- [Prefs](prefs.md)\n- [New](new.md)\n",
    )
    .unwrap();
    fs::write(mem_a.join("new.md"), "new fact\n").unwrap();
    env.ok_in(&home_a, &["memory", "sync", "--allow-unverified-remote"]);
    assert_eq!(
        fs::read_to_string(mem_a.join("prefs.md")).unwrap(),
        "short answers, no emoji\n"
    );
    env.ok_in(&home_b, &["memory", "sync", "--allow-unverified-remote"]);
    assert_eq!(
        fs::read_to_string(mem_b.join("new.md")).unwrap(),
        "new fact\n"
    );

    // Deleting on one side deletes on the other.
    fs::remove_file(mem_b.join("new.md")).unwrap();
    env.ok_in(&home_b, &["memory", "sync", "--allow-unverified-remote"]);
    env.ok_in(&home_a, &["memory", "sync", "--allow-unverified-remote"]);
    assert!(!mem_a.join("new.md").exists());

    // Both edit the same file: local wins, the other is kept aside.
    fs::write(mem_a.join("prefs.md"), "from a\n").unwrap();
    env.ok_in(&home_a, &["memory", "sync", "--allow-unverified-remote"]);
    fs::write(mem_b.join("prefs.md"), "from b\n").unwrap();
    let out = env.ok_in(&home_b, &["memory", "sync", "--allow-unverified-remote"]);
    assert!(out.contains("conflict"), "{out}");
    assert_eq!(
        fs::read_to_string(mem_b.join("prefs.md")).unwrap(),
        "from b\n"
    );

    // Import does not overwrite a local edit unless forced.
    fs::write(mem_a.join("prefs.md"), "edited on a\n").unwrap();
    let out = env.ok_in(&home_a, &["memory", "import"]);
    assert!(out.contains("kept local"), "{out}");
    assert_eq!(
        fs::read_to_string(mem_a.join("prefs.md")).unwrap(),
        "edited on a\n"
    );
    env.ok_in(&home_a, &["memory", "import", "--force"]);
    assert_eq!(
        fs::read_to_string(mem_a.join("prefs.md")).unwrap(),
        "from b\n"
    );

    // --dry-run changes nothing.
    fs::write(mem_a.join("prefs.md"), "dry\n").unwrap();
    let out = env.ok_in(&home_a, &["memory", "sync", "--dry-run"]);
    assert!(out.contains("dry run"), "{out}");
}
