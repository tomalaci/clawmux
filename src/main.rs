//! clawmux: long-lived Claude Code sessions in tmux.

mod claude;
mod config;
mod memory;
mod messages;
mod pick;
mod record;
mod session;
mod tmux;

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand};

use config::{Config, NAME};

/// Long-lived Claude Code sessions in tmux.
///
/// Each session is a tmux session running Claude Code with Remote Control on,
/// under a supervisor that starts Claude again whenever it exits, so only
/// `clawmux stop` ends it. Sessions keep a fixed conversation: after a reboot,
/// `resume` continues where they left off.
#[derive(Parser)]
#[command(name = NAME, version, about, long_about)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create and start a session
    Create {
        name: String,
        /// The group it belongs to, such as a project or an organization
        #[arg(short, long)]
        group: String,
        /// Make it the root session (see `clawmux root`)
        #[arg(long)]
        root: bool,
        /// Working directory (default: the current one; with --resume, where
        /// that conversation ran)
        workdir: Option<String>,
        /// Take over an existing Claude conversation by its session ID
        #[arg(long, value_name = "SESSION_ID")]
        resume: Option<String>,
        /// Claude account to run under (default: the group's, see `clawmux config`)
        #[arg(long)]
        account: Option<String>,
        /// Use --account even where the group names another
        #[arg(long, requires = "account")]
        force_account: bool,
    },
    /// Stop a running session (kept for `resume`)
    Stop { name: String },
    /// Start a stopped session again
    Resume { name: String },
    /// Stop and start a session, or `all` running ones; runs detached, so a
    /// session can restart itself
    Restart {
        /// A session, or `all`
        #[arg(required_unless_present = "group", conflicts_with = "group")]
        name: Option<String>,
        /// Restart the running sessions of this group
        #[arg(short, long)]
        group: Option<String>,
        /// Tell each restarted session at its prompt that it was restarted
        #[arg(long)]
        notify: bool,
    },
    /// Show a session's state
    Status { name: String },
    /// Show a session's stored and live details (version, uptime, links)
    Describe {
        name: String,
        #[arg(long)]
        json: bool,
    },
    /// List sessions
    #[command(visible_alias = "ls")]
    List {
        /// List archived sessions instead
        #[arg(long)]
        archived: bool,
        /// Only this group's sessions
        #[arg(short, long)]
        group: Option<String>,
        /// Only this account's sessions
        #[arg(short, long)]
        account: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show the root session: the one that hears when another session keeps
    /// crashing, and that `restart all` restarts after the others
    Root,
    /// Make a session the root (the current root, if any, stops being it)
    Promote { name: String },
    /// Stop a session being the root, leaving none
    Demote { name: String },
    /// Move a session to another group
    SetGroup {
        name: String,
        group: String,
        /// Move it even into a group that names another account
        #[arg(long)]
        force_account: bool,
    },
    /// Attach this terminal to a session (detach: Ctrl-b d)
    Attach { name: String },
    /// Choose a session interactively and attach
    Pick {
        /// Only this group's sessions
        #[arg(short, long)]
        group: Option<String>,
    },
    /// Type a message into a session's prompt, labelled "[clawmux send]"
    Send {
        name: String,
        /// The message (default: read from stdin)
        text: Vec<String>,
        /// Who is sending it, shown in the label: "[clawmux send: NAME]"
        /// (default: the clawmux session this runs in, if any)
        #[arg(long, value_name = "NAME")]
        from: Option<String>,
        /// Type it without pressing Enter
        #[arg(long)]
        no_enter: bool,
        /// Wait until the session shows its prompt first
        #[arg(long)]
        wait: bool,
    },
    /// Print the last messages of a session's conversation
    Messages {
        name: String,
        /// How many
        #[arg(short = 'n', long, default_value_t = 10)]
        count: usize,
        /// Keep printing new messages as they arrive
        #[arg(short, long)]
        follow: bool,
        /// One JSON object per message
        #[arg(long)]
        json: bool,
    },
    /// Print the last lines of a session's screen
    Tail {
        name: String,
        /// How many lines
        #[arg(short = 'n', long, default_value_t = 20)]
        lines: usize,
    },
    /// Stop a session and hide it from `list` and `restart all`
    Archive { name: String },
    /// Bring an archived session back (stopped)
    Unarchive { name: String },
    /// Carry Claude's project memory through an encrypted git repository
    #[command(subcommand)]
    Memory(MemoryCmd),
    /// Show the configuration file's path and the accounts in use
    Config,
    /// Internal: the supervisor each tmux session runs
    #[command(hide = true)]
    Run { name: String },
    /// Internal: the detached process `restart` starts
    #[command(hide = true)]
    RestartWorker {
        #[arg(long)]
        notify: bool,
        names: Vec<String>,
    },
}

#[derive(Args)]
struct Selection {
    /// The memory repository (a local git clone; default: memory.repo)
    #[arg(long)]
    repo: Option<String>,
    /// Only this account (repeatable)
    #[arg(long)]
    account: Vec<String>,
    /// Only this project directory (repeatable)
    #[arg(long)]
    project: Vec<String>,
    /// Show what would change, change nothing
    #[arg(long)]
    dry_run: bool,
}

#[derive(Subcommand)]
enum MemoryCmd {
    /// List the projects with memory on this machine
    List {
        #[arg(long)]
        account: Vec<String>,
        #[arg(long)]
        project: Vec<String>,
    },
    /// Create a post-quantum age key for the memory repository
    Keygen {
        /// Replace an existing key
        #[arg(long)]
        force: bool,
    },
    /// Copy local memory into the repository (encrypted), commit and push
    Export {
        #[command(flatten)]
        selection: Selection,
        /// Also remove entries deleted here from the repository
        #[arg(long)]
        prune: bool,
        /// Commit but do not push
        #[arg(long)]
        no_push: bool,
        /// Push to a remote whose privacy cannot be checked (non-GitHub)
        #[arg(long)]
        allow_unverified_remote: bool,
    },
    /// Copy memory from the repository to this machine
    Import {
        #[command(flatten)]
        selection: Selection,
        /// Overwrite local files changed since the last sync
        #[arg(long)]
        force: bool,
        /// Also delete local files the repository no longer has
        #[arg(long)]
        prune: bool,
    },
    /// Merge both ways: pull, merge three ways, commit, push
    Sync {
        #[command(flatten)]
        selection: Selection,
        /// Commit but do not push
        #[arg(long)]
        no_push: bool,
        /// Push to a remote whose privacy cannot be checked (non-GitHub)
        #[arg(long)]
        allow_unverified_remote: bool,
    },
}

fn needs_tmux() -> Result<()> {
    if claude::which("tmux").is_none() {
        bail!("tmux is not installed");
    }
    Ok(())
}

fn memory(config: &Config, command: MemoryCmd) -> Result<()> {
    use memory::{Mode, Options, Scope};
    match command {
        MemoryCmd::Keygen { force } => memory::cmd_keygen(force),
        MemoryCmd::List { account, project } => {
            memory::cmd_list(config, &Scope::new(config, &account, &project)?)
        }
        MemoryCmd::Export {
            selection,
            prune,
            no_push,
            allow_unverified_remote,
        } => {
            let scope = Scope::new(config, &selection.account, &selection.project)?;
            let options = Options {
                dry_run: selection.dry_run,
                push: !no_push,
                prune,
                force: false,
                allow_unverified_remote,
            };
            memory::run(
                config,
                selection.repo.as_deref(),
                &scope,
                Mode::Export,
                &options,
            )
        }
        MemoryCmd::Import {
            selection,
            force,
            prune,
        } => {
            let scope = Scope::new(config, &selection.account, &selection.project)?;
            let options = Options {
                dry_run: selection.dry_run,
                push: false,
                prune,
                force,
                allow_unverified_remote: false,
            };
            memory::run(
                config,
                selection.repo.as_deref(),
                &scope,
                Mode::Import,
                &options,
            )
        }
        MemoryCmd::Sync {
            selection,
            no_push,
            allow_unverified_remote,
        } => {
            let scope = Scope::new(config, &selection.account, &selection.project)?;
            let options = Options {
                dry_run: selection.dry_run,
                push: !no_push,
                prune: false,
                force: false,
                allow_unverified_remote,
            };
            memory::run(
                config,
                selection.repo.as_deref(),
                &scope,
                Mode::Sync,
                &options,
            )
        }
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let config = Config::load()?;
    match cli.command {
        Cmd::Memory(command) => return memory(&config, command),
        Cmd::Config => {
            println!("config file: {}", config::config_path().display());
            println!("state:       {}", config::state_dir().display());
            println!("default account: {}", config.default_account());
            for (name, dir) in config.accounts() {
                println!("  {name:<12} {}", dir.display());
            }
            let bound: Vec<_> = config
                .groups
                .iter()
                .filter_map(|(g, c)| Some((g, c.account.as_deref()?)))
                .collect();
            if !bound.is_empty() {
                println!("groups with their own account:");
                for (group, account) in bound {
                    println!("  {group:<12} {account}");
                }
            }
            return Ok(());
        }
        _ => needs_tmux()?,
    }
    match cli.command {
        Cmd::Create {
            name,
            group,
            root,
            workdir,
            resume,
            account,
            force_account,
        } => session::create(
            &config,
            session::NewSession {
                name: &name,
                group: &group,
                root,
                workdir: workdir.as_deref(),
                adopt: resume.as_deref(),
                account: account.as_deref(),
                force_account,
            },
        ),
        Cmd::Stop { name } => session::cmd_stop(&name),
        Cmd::Resume { name } => session::cmd_resume(&config, &name),
        Cmd::Restart {
            name,
            group,
            notify,
        } => session::cmd_restart(name.as_deref(), group.as_deref(), notify),
        Cmd::RestartWorker { notify, names } => {
            session::cmd_restart_worker(&config, &names, notify)
        }
        Cmd::Status { name } => session::cmd_status(&config, &name),
        Cmd::Describe { name, json } => session::cmd_describe(&config, &name, json),
        Cmd::List {
            archived,
            group,
            account,
            json,
        } => session::cmd_list(archived, group.as_deref(), account.as_deref(), json),
        Cmd::Root => session::cmd_root(),
        Cmd::Promote { name } => session::cmd_promote(&name),
        Cmd::Demote { name } => session::cmd_demote(&name),
        Cmd::SetGroup {
            name,
            group,
            force_account,
        } => session::cmd_set_group(&config, &name, &group, force_account),
        Cmd::Attach { name } => session::cmd_attach(&name),
        Cmd::Pick { group } => pick::cmd_pick(&config, group.as_deref()),
        Cmd::Send {
            name,
            text,
            from,
            no_enter,
            wait,
        } => {
            let text = (!text.is_empty()).then(|| text.join(" "));
            session::cmd_send(&name, text, from, !no_enter, wait)
        }
        Cmd::Messages {
            name,
            count,
            follow,
            json,
        } => messages::cmd_messages(&config, &name, count, follow, json),
        Cmd::Tail { name, lines } => session::cmd_tail(&name, lines.max(1)),
        Cmd::Archive { name } => session::cmd_archive(&name),
        Cmd::Unarchive { name } => session::cmd_unarchive(&name),
        Cmd::Run { name } => session::cmd_run(&config, &name),
        Cmd::Memory(_) | Cmd::Config => unreachable!(),
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{NAME}: error: {error:#}");
        std::process::exit(1);
    }
}
