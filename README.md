# clawmux

clawmux keeps Claude Code sessions running in tmux for as long as you want them. Each session is a tmux session with one Claude Code conversation, Remote Control on, under a small supervisor that starts Claude again whenever it exits. Only `clawmux stop` ends a session. After a reboot, `clawmux resume` continues the same conversation.

It is for machines where agents work for hours with nobody at the keyboard: a home server, a dev box you reach over SSH, or your phone through Remote Control.

clawmux is not made by Anthropic. It runs the `claude` command you already have installed and reads the files Claude Code writes.

## Install

```sh
cargo install clawmux
```

clawmux needs `tmux` and `claude` on `PATH`. Nix users can run `nix run github:tomalaci/clawmux`, or use the flake's `packages.<system>.default`.

## Sessions

```sh
clawmux create api -g shop ~/src/api   # start Claude in ~/src/api as session "api", group "shop"
clawmux list                       # every session by group: state, activity, account
clawmux list -g shop               # only group "shop"
clawmux attach api                 # watch or type; detach with Ctrl-b d
clawmux pick                       # choose one with the arrow keys
clawmux stop api                   # stop it; the conversation is kept
clawmux resume api                 # continue the same conversation
clawmux restart all --notify       # restart every running session and tell each one
clawmux restart -g shop            # restart the running sessions of group "shop"
clawmux archive api                # stop it and hide it from list and restart all
```

Every session belongs to a group, such as a project or an organization, given with `--group` (`-g`) when you create it. `list`, `pick` and `restart` take `-g` to work on one group, and `set-group api billing` moves a session to another group.

### The root session

One session can be the root: the session that looks after the others. When a session exits right after starting three times in a row, its supervisor stops restarting it and waits for someone to press Enter. With a root session, it also types a `[clawmux]` message at the root's prompt, naming the session and its group. `restart all` restarts the root after the other sessions, so the root can check on them once they are back.

```sh
clawmux create ops -g infra --root ~/src/infra   # create it as the root
clawmux promote ops                # make an existing session the root
clawmux demote ops                 # leave no root
clawmux root                       # which session is the root
```

There is at most one root. Promoting a session takes the role from the current root, and archiving the root leaves none. The root stays in its own group, and `list` marks it `(root)`.

`create --resume <session-id>` takes over a conversation you started elsewhere, in the directory it ran in. `describe api --json` shows what clawmux knows about a session, including the Claude version it runs, whether a newer one is installed, its Remote Control link and its transcript. `status api` shows a shorter form.

`restart` runs detached, so a session can restart itself: clawmux restarts the calling session last, and Claude's own turn ends there. With `--notify`, each restarted session gets a message at its prompt saying it was restarted, so its agent takes a turn and carries on.

## Messages

```sh
clawmux send api "run the tests again"
echo "long text" | clawmux send api
clawmux messages api -n 20          # the last 20 messages of the conversation
clawmux messages api -f             # and keep printing new ones
clawmux tail api                    # the last lines of the screen
```

`send` types text at the session's prompt and presses Enter. Every message it sends starts with `[clawmux send]`, so the agent can tell it apart from text a person typed. `--from NAME` names the sender: `[clawmux send: NAME]`. A message sent from inside another clawmux session names that session without `--from`.

`messages` reads the conversation from Claude's transcript. It prints what you and Claude wrote, messages from other Claude sessions and task notifications. It leaves out tool calls, tool results and thinking. `--json` prints one object per message.

## Accounts

Claude Code keeps each login in a config directory, `~/.claude` by default. To run sessions under more than one account, name the directories in `~/.config/clawmux/config.toml`:

```toml
default_account = "personal"

[accounts]
personal = "~/.claude"
work = "~/.claude-work"
```

Then `clawmux create report -g work ~/src/report --account work`.

A group can name the account its sessions run under, so you don't have to pass `--account` each time:

```toml
[groups.work]
account = "work"
```

`create -g work` then uses the `work` account. Passing a different `--account` for that group is refused unless you add `--force-account`, and so is `set-group` into it for a session of another account. A session keeps its account for life, since its conversation is stored under that account. `list --account work` shows one account's sessions. `clawmux config` shows the file's path and the accounts in use.

## Memory

Claude Code keeps per-project memory in `<config dir>/projects/<project>/memory/`. `clawmux memory` carries it between machines and accounts through a git repository you own. Nothing runs in the background: memory moves only when you run a command.

```sh
clawmux memory keygen                    # once: create a key, print its public half
git clone git@github.com:you/claude-memory.git ~/claude-memory   # a private repository
clawmux memory list                      # projects with memory on this machine
clawmux memory export --repo ~/claude-memory
clawmux memory import --repo ~/claude-memory   # on the other machine
clawmux memory sync                      # both ways, with memory.repo set
```

```toml
[memory]
repo = "~/claude-memory"
# Who can decrypt: age public keys (age1...) or SSH public keys, inline or @file.
# Without this, the key from `clawmux memory keygen` is used.
recipients = ["age1pq1..."]
# Private keys that decrypt: age identity files or unencrypted SSH keys.
identities = ["~/.config/clawmux/age.key"]
```

The repository holds one file, `memory.age`, encrypted with [age](https://age-encryption.org). The repository shows no project names, file names or contents. Projects under your home directory match across machines with different home paths.

Before every push, clawmux checks that the remote is private. For a GitHub remote, the GitHub API must answer "not found" to a request without credentials, and must not report the repository public to `gh`. clawmux refuses other hosts unless you pass `--allow-unverified-remote` or set `memory.allow_unverified_remote = true`.

- `export` copies local memory into the repository, then commits and pushes. `--prune` also removes files you deleted locally.
- `import` copies the repository's memory to this machine. It does not overwrite a file you changed since the last sync unless you pass `--force`. `--prune` deletes local files the repository no longer has.
- `sync` pulls, merges both ways, commits and pushes. It remembers what each file held at the last sync, so an edit or deletion on either side carries over. When both sides changed the same file, the local copy wins and the other one is saved under `~/.local/state/clawmux/memory/conflicts/`.

`--account` and `--project` limit any of these to one account or project directory. `--dry-run` shows what would change.

`memory keygen` makes a post-quantum age key. SSH keys and classic age keys work too, but clawmux warns that they are not safe against future quantum computers.

## Files

| Path | What |
|---|---|
| `~/.config/clawmux/config.toml` | Settings (`CLAWMUX_CONFIG` overrides) |
| `~/.config/clawmux/age.key` | The memory key from `memory keygen` |
| `~/.local/state/clawmux/sessions/` | One record per session: name, directory, account, conversation ID (`CLAWMUX_STATE` overrides the state directory) |
| `~/.local/state/clawmux/logs/` | Supervisor and restart logs |

clawmux marks its tmux sessions with the option `@clawmux`, which a tmux config can use, for example to bind a detach key only in those sessions:

```tmux
bind-key -n C-d if-shell -F '#{@clawmux}' 'detach-client' 'send-keys C-d'
```

## License

MIT or Apache-2.0, at your option.
