# clawmux

clawmux keeps Claude Code sessions running in tmux for as long as you want them. Each session is a tmux session with one Claude Code conversation, Remote Control on, under a small supervisor that starts Claude again whenever it exits. Only `clawmux stop` ends a session. After a reboot, `clawmux resume all` starts every session that was running, each in the same conversation.

It is for machines where agents work for hours with nobody at the keyboard: a home server, a dev box you reach over SSH, or your phone through Remote Control.

clawmux is not made by Anthropic. It runs the `claude` command you already have installed and reads the files Claude Code writes.

## Install

```sh
cargo install clawmux
```

clawmux runs on Linux, including WSL2 on Windows, and should work on macOS; native Windows is not supported. It needs `tmux` and `claude` on `PATH`. Nix users can run `nix run github:tomalaci/clawmux`, or use the flake's `packages.<system>.default`.

## Sessions

```sh
clawmux create api -g shop ~/src/api   # start Claude in ~/src/api as session "api", group "shop"
clawmux list                       # every session by group: state, activity, account
clawmux list -g shop               # only group "shop"
clawmux attach api                 # watch or type; detach with Ctrl-b d
clawmux pick                       # choose one with the arrow keys
clawmux stop api                   # stop it; the conversation is kept
clawmux resume api                 # continue the same conversation
clawmux resume all                 # after a reboot: every session that was running
clawmux restart all --notify       # restart every running session and tell each one
clawmux restart -g shop            # restart the running sessions of group "shop"
clawmux archive api                # stop it and hide it from list and restart all
```

`list` shows each session's state: `running`, `stopped` (with `stop` or `archive`), or `down` (not running, but not stopped either, as after a reboot or a killed tmux server). `resume all` starts the `down` sessions, the root last, and `resume -g shop` starts one group's. A stopped session stays stopped until you resume it by name.

Detach from a session with tmux's own Ctrl-b d. Ctrl-D at an empty Claude prompt exits Claude, which the supervisor then starts again. clawmux marks its tmux sessions with the option `@clawmux`, so a line in `~/.config/tmux/tmux.conf` can make Ctrl-D detach in clawmux sessions only, and reach the program everywhere else:

```tmux
bind-key -n C-d if-shell -F '#{@clawmux}' 'detach-client' 'send-keys C-d'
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

Claude Code keeps per-project memory in `<config dir>/projects/<project>/memory/`. `clawmux memory export` writes it as one JSON file, and `clawmux memory import` applies such a file on another machine or account. Moving the file and encrypting it are up to you.

```sh
clawmux memory list                          # projects with memory on this machine
clawmux memory export -o memory.json         # or to standard output
clawmux memory import memory.json            # on the other machine, or from standard input
```

The bundle is plain text and holds everything your agents remembered. Encrypt it before it leaves the machine, for example with [age](https://age-encryption.org):

```sh
clawmux memory export | age -r age1pq1... > memory.age
age -d -i ~/.config/age/key.txt memory.age | clawmux memory import
```

Any tool can carry the encrypted file: commit it to a private git repository, put it in a Syncthing folder, or copy it with scp.

Each file in the bundle is keyed by account name, project and path. Projects under your home directory are written with `~`, so they match on machines with different home directories. Accounts match by their name in `config.toml`.

Each machine remembers what every file held when it last exported or imported it. Import uses that record:

- A file that is new here, or unchanged here since then, is replaced by the bundle's version.
- A file you changed here is kept. The bundle's version is saved under `~/.local/state/clawmux/memory/conflicts/`. `--force` replaces your version instead and saves it there.
- A file you deleted here stays deleted, unless the bundle has a newer edit of it or you pass `--force`.
- `--prune` also deletes local files that the bundle no longer has, if you haven't changed them since. It only looks at the accounts and projects the bundle was exported with.

`--account` and `--project` limit `list`, `export` and `import`. `import --dry-run` shows what would change. Import refuses paths that would leave the memory directories. Export skips hidden files, editor backups (`*~`), Syncthing conflict copies, and files that are not UTF-8 text.

## Files

| Path | What |
|---|---|
| `~/.config/clawmux/config.toml` | Settings (`CLAWMUX_CONFIG` overrides) |
| `~/.local/state/clawmux/sessions/` | One record per session: name, directory, account, conversation ID (`CLAWMUX_STATE` overrides the state directory) |
| `~/.local/state/clawmux/logs/` | Supervisor and restart logs |
| `~/.local/state/clawmux/memory/` | What each memory file held at the last export or import, and the versions import set aside |

## License

MIT. See [LICENSE](LICENSE).
