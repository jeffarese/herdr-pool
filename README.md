# herdr-pool

[![CI](https://github.com/jeffarese/herdr-pool/actions/workflows/ci.yml/badge.svg)](https://github.com/jeffarese/herdr-pool/actions/workflows/ci.yml)

Start a coding task on your laptop. With sharing enabled, herdr-pool finds
a computer where you're signed in to your agent. The agent stays there while
a trusted helper can run ordinary checks against the latest edits. The helper
needs no agent account. [herdr-core](https://github.com/herdrdev/herdr-core)
(`hc`) keeps the terminals alive and carries messages between them.

```sh
hp run codex "Check the parser"
```

`hp` is the short name of `herdr-pool`. Both work everywhere.

For a specific toolchain, check [host capabilities and device reservations](docs/capabilities.md)
before launching a job. See [agent logins](docs/sharing.md#agent-readiness)
for native and Agent Prism (AGP) hosts.

```sh
hp capabilities --require android-sdk=35,jdk=17 --json
hp test --require ios-sdk --shards 1 -- 'xcrun --sdk iphoneos --show-sdk-version'
hp test --require android --shards 3 -- './android-tests {shard} {total}'  # phones first, then emulators
```

The [three-computer test](docs/three-core-test.md) exercises both layouts
with stand-ins. [Live trials](docs/live-handoff.md#verification-status)
also depend on whether the agent's shell can reach hc.

## One login, two ways to start

[Install](#install) the same herdr-pool build on the laptop and any remote
agent host. Connect trusted computers with `hp init`. For an
existing pool, `hp init --share` lets you pick roles. Choose only
agents already signed in on the host.

**Before sharing**, review [what the computers keep](#what-your-machines-keep).
Helpers can retain history, uncommitted and untracked files, dependencies
and build output. Keep secrets out of snapshots, setup, templates, commands
and output. Agent logins and profiles stay on the host.

| Where you're signed in | What to choose | Script after connecting with hc |
| --- | --- | --- |
| Laptop | Host Codex here. Lend compute on `mini`. | `hp init --share --host local=codex --helper mini --yes` |
| Desktop | Host Codex on `studio`. Lend compute on `mini`. The laptop just sends work. | `hp init --share --host studio=codex --helper mini --yes` |

For Claude Code, use `claude` in place of `codex`. To host both on the
desktop, use `--host studio=codex,claude`. In a script, omit `--yes` to
preview the plan (exit 2 for pending changes). A new host also accepts
direct pool commands, dependency installs and local checks. Repeating
setup respects saved pauses, compute opt-outs and limits.

Use compatible hc versions and Git on each computer. Match the OS,
CPU architecture and project tools on the host and helper. Their login
PATHs need the check tools. The host also needs `herdr-pool` and the
helper needs [Python 3](docs/sharing.md#setup-from-the-laptop).

The host needs **its own hc link to the helper**. If only the laptop can
reach `mini`, run `hc machine add --name mini user@mini` on `studio`
with the correct SSH target before sharing. Run `hp doctor --refresh`
from the laptop to check sign-in and links.

### Run and follow a task

From a Git repository on the laptop, start a task as usual. Here
`--name` just gives the job a stable name for collection.

```sh
hp run --name parser-codex codex "Check the parser"
hp panel
```

When the agent runs an approved check like `pytest -q`, it can use `mini`
without a second pool command. Select the host in the panel to see the
agent, the check and their individual addresses. Press **Enter** for
details, **e** to [pause new starts or adjust limits](#where-work-goes), **r**
to refresh and **q** to quit.

![Synthetic panel at 80 columns. The laptop sends work, studio runs parser-codex at studio/t4, and its check occupies the only job slot on mini at mini/t7.](docs/media/panel.png)

*The [synthetic demo](docs/demo/README.md#one-login-panel) uses a Codex
stand-in. Both simulated logins are on `studio`. The check process
independently confirmed it ran on `mini`.*

For scripts use `hp panel --once` or `hp panel --json`.

Use `hp ls --all` to check actual placement and past results.
In the agent shell, `hp doctor --checks` shows which tools find
the job wrapper first. Private Bash and zsh startup files handle common
PATH additions such as `~/.cargo/bin` without editing profiles. Aliases,
functions and a shell that replaces PATH can still keep checks local.
The [shell tests](docs/three-core-test.md#limits-observed-on-macos)
verify execution on the helper and the host's choice of tool for fallback.

### Collect the work

Use the agent's **ADDRESS** from `hp ls --all` to watch or steer
it. In the example above, `hc attach studio/t4` opens the agent terminal.
`Ctrl+\` detaches and leaves it running. Back on the laptop, use the job
name to collect its work.

```sh
hp wait parser-codex --tail 20
hp diff parser-codex --stat
hp pull parser-codex
hp rm parser-codex
```

`pull` creates the branch `pool/parser-codex` and leaves your checkout
alone unless you pass `--apply`. Use `rm` after collecting what you need.
Inside hc, the task footer tells the agent how to report to its parent.
You can use `hc wait --children any` there. See [working with hc](#working-with-hc).

### What comes back from a check

- Output streams back to the agent. If the starting snapshot still matches,
  source changes return to the **agent's tree** even on failure. A later
  `hp pull` brings them to the laptop.
- To keep Make on the agent host, set `local_commands = ["make"]` in
  `.herdr-pool.shared.toml`. Use `local_only = true` for all checks.
- Recognized builds need declared outputs to use a helper. For example,
  `outputs = ["dist/index.js"]` lets a newly built ignored file return to
  the agent. `hp pull` skips ignored files. Read one with
  `hp cat parser-codex dist/index.js` before `rm`.
- If newer edits prevent collection, `hp results` lists held
  changes. `hp results <operation>` saves a private patch for
  [recovery](docs/sharing.md#returning-check-results) without applying it
  or repeating the check. For a lost reply, inspect the terminal before
  retrying.

## From your terminal

You type `claude` in a repository, and the laptop is busy. `hp go` starts it where
the pool has room instead, as if it ran here:

```zsh
# ~/.zshrc: a function, so Herdr's launcher and your aliases get it too
claude() { hp go -- claude "$@"; local s=$?; [ $s = 3 ] || return $s; command claude "$@"; }
```

- It works in a tree holding your work tree as it is now, uncommitted changes included,
  and with Claude Code it knows what your sessions learned about the project.
- It shows in the same place, through `hc attach` (`ctrl+\` detaches and leaves it
  running); in Herdr, the pane also shows the agent's own terminal.
- When it ends, its work lands in your work tree as if it had worked here: its commits
  fast-forward your branch and its uncommitted changes become yours. Where yours changed
  in the way, nothing is merged behind your back: its work stays on branch
  `pool/<job>`. What it learned joins the project's memory and its tree is given back.

`hp go` exits 3 at once and prints nothing when it should start here: not at a
terminal (scripts and pipes), inside an agent, outside a Git repository, a print,
resume, continue, help, version or other subcommand run, options that name files of
this computer, `go = false` for all or one repository, or this machine has the most
room. `hp go --why` says which. `agp` and `codex` work the same way.

## Install

For [native Windows x64](#native-windows-x64), use the PowerShell installer in this checkout.

```sh
brew install jeffarese/tap/herdr-pool
hp init          # connect machines and choose roles
```

`brew upgrade herdr-pool` updates it; then `hp skill install` refreshes the
agent skill (`hp doctor` says when it is out of date). Apple silicon
Macs and Linux get a prebuilt binary; Intel Macs build from source (Homebrew
fetches Rust for that).

Without Homebrew (Linux, WSL, any Mac), the release binary, x86_64 or arm64.
The script checks its SHA-256, installs `~/.local/bin/herdr-pool` and the
skill, and offers to run `init`:

```sh
curl -fsSL https://raw.githubusercontent.com/jeffarese/herdr-pool/main/scripts/install.sh | sh
```

The Linux builds are static, so they run on any distribution.

From source instead (Rust 1.85 or later): `sh scripts/install.sh` from a
checkout builds with Cargo and does the same. Run either again to update;
`HERDR_POOL_INSTALL_DIR` installs somewhere else. If you used one of them and
now switch to Homebrew, delete `~/.local/bin/herdr-pool` so the old copy
doesn't shadow the new one.

`init` walks you through it, asking before it changes anything:

1. **hc here.** If this machine lacks it, `init` offers its official installer.
2. **Your other machines.** It lists the hosts in your ssh config and your
   Tailscale peers. It looks only at the ones ssh already knows (their host key is in
   `known_hosts`), without a prompt and read-only, to show each one's chip, cores,
   memory and hc. You pick which ones join.
3. **Getting in.** The pool reconnects without you, so ssh must log in on its own. For
   a machine that wants a login, `init` offers to install your ssh key there
   (`ssh-copy-id`) or to try another user name. For one ssh hasn't seen yet, it
   lets you check its host key once.
4. **hc there.** It asks before copying hc to machines that lack it (or have
   one too old to work with this one).
5. **Choose roles.** You can keep native launches or pick signed-in agent
   hosts and trusted helpers before templates are copied. The sharing plan
   shows what can travel and asks you to confirm.
6. **Check the pool.** Run `hp doctor` to see each agent's login,
   direct helper connections and any fixes. Compute-only helpers need hc,
   Git and the tools for their work. [Agent checks](docs/sharing.md#running-a-check)
   also use Python 3 on the helper. Only agent hosts need agent logins.

One machine at a time: `hp add` (pick from what was found),
`hp add user@host`, or `hp add --via '<command>' --name N` for
machines you reach some other way (`fly ssh console -a app --pty=false -C`).
For a new helper, use `add --defer user@host` to connect first and choose
roles later. Without a terminal, `add` asks nothing and needs `--yes` to
install hc. Neither `add --yes` nor `init --yes` enables sharing on its own.

Already connected? Run `hp init --share` on your laptop. See
[sharing setup](docs/sharing.md#setup-from-the-laptop) for the scripted
equivalent, direct connection checks and how to opt out.

**Claude Code's folder trust.** Claude Code asks before it works in a folder it
hasn't seen, and an agent in a new pool tree would sit at that question. It keys
that trust by the tree's repository, which for pool trees is the mirror the pool keeps
on each machine. So when you `run` Claude Code, herdr-pool records the trust
Claude Code's own message suggests (`projects[<mirror>].hasTrustDialogAccepted`
in `~/.claude.json` there). It does this once per repository and machine, and again
after a run where Claude Code didn't take its task, and only where Claude Code is set
up already. Python 3 on the agent host checks for concurrent edits and replaces
the file there. Only a status word comes back. With `trust = false`, missing
Python 3 or a symlinked config, answer the question with `hc attach <address>`.
`run agp` works the same way with the Claude account AGP would pick there.

**Your instructions and skills.** An agent on another computer works by the files
that computer has. List yours in `~/.config/herdr-pool/config.toml`, and agent hosts
follow them:

```toml
[defaults]
mirror = ["~/.claude/CLAUDE.md", "~/.codex/AGENTS.md", "~/.claude/skills/review"]
```

Before an agent starts on a host, and on `hp refresh`, the same paths there are
brought up to date. This computer's copy wins. A different file there is kept in
`~/.local/state/herdr-pool/mirror-saved`, and a host that links the path to its own
dotfiles keeps its link. A file you take off the list is removed from the host, unless
it was edited there or was there before. Links are read through, folders whole (4 MB in
total). If the list has a login or a file with a key in it, nothing is sent and the run
says which one. With AGP, the accounts that share `~/.claude` and `~/.codex` there see
the files. Windows hosts don't take part yet.

**What your sessions learned.** Claude Code keeps what it learns about a project
(its memory: `MEMORY.md` and the notes it links) in `~/.claude/projects/<repository>/memory`,
keyed by the repository's folder. A pool tree is another folder, often on another
computer, so its agent would start without it, and what it learned would stay there.
When you `run` Claude Code or `agp` in a tree, the host's copy for that repository is
brought up to date with yours first, and `pull` and `rm` bring back what the agent
wrote. Every merge happens here, one at a time per repository, against the last copy
both sides agreed on: a note changed on one side wins; changed on both, `MEMORY.md`
keeps the lines of both and another note keeps yours, with the other side's copy saved
beside it (`name.from-<machine>-<hash>.md`). A note deleted there is kept here in
`~/.local/state/herdr-pool/memory`. A note that looks like it holds a key stays here.
`--project DIR` shares the memory of another checkout of the same work (Colony passes
the person's checkout for its seats' clones). `memory = false`, for all or one
repository, keeps it home.

**Codex's folder trust.** Codex asks too, and a trusted folder's settings can run
code without a model request. When you `run codex` or `run agp codex` in a pool tree, herdr-pool passes
that one tree as trusted for that run (`-c 'projects={"<tree>"={trust_level="trusted"}}'`).
Codex's config doesn't change. Its Git folder is the pool's mirror, outside the tree,
so herdr-pool also lets a workspace-write sandbox write there (`sandbox_workspace_write.writable_roots`),
or Codex couldn't commit; a run that sets `writable_roots` itself keeps its own.
`trust = false` turns this off too. An hc template that
starts Codex can't take the flag, so answer it with `hc attach <address>`.

## A session

This earlier synthetic session shows native placement and sharded tests.
It uses a scripted agent on two different computers with sharing off.

<p align="center">
  <img src="docs/media/demo.gif" width="960" alt="A terminal session. hp status shows three machines with very different room: this laptop at 38% CPU, an idle studio and a busy mini. Two Claude Code agents start, one on studio and one on the laptop. hc attach shows one of them at work on studio. A test suite runs as six shards over studio and the laptop and passes in 5 seconds. hp wait sees both agents finish, diff shows what one changed, and pull --apply brings it into the work tree.">
</p>
<p align="center"><sub>
  64 seconds, unedited (<a href="docs/media/demo.mp4">MP4</a>). The machines, their hardware and load, the
  repository and the agents are synthetic. Three hc cores on one Mac report made-up specs and a script
  stands in for Claude Code. herdr-pool, hc, the snapshots, work trees, test shards and the change brought
  back are real. <a href="docs/demo">How it was recorded.</a>
</sub></p>

**See the pool.** `status` shows each machine's chip, cores and memory, how busy
its CPU and memory are, and how many pool agents and jobs it runs against its caps.
Here the laptop you type on is at 38%, the studio is nearly idle and tagged `big`,
and a small mini is busy with somebody's dev servers:

![hp status: local, this laptop, an M3 Pro with 12 cores and 36 GB at 38% CPU; studio, an M2 Ultra with 24 cores and 192 GB, tagged big, at 6%; mini, an M4 with 10 cores and 16 GB, at 81%](docs/media/status.png)

**Hand out work.** `run` takes a snapshot of your work tree with your uncommitted
changes, sends the machine only what it lacks of it (480 bytes here), gives the job
a work tree of its own there with its dependencies installed, and starts the agent
on its task. It ends with what to do next:

![hp run --name retries claude "Add retries to the webhook client": the snapshot, sent to studio, a work tree there, dependencies already installed, Claude Code told to trust the trees, and a card with the commands to watch it, wait for it and bring its work back](docs/media/run.png)

The first agent went to the idle studio. The second, started the same way, went to
the laptop: studio already ran one, and the mini is busy.

**Follow it.** `ls` lists jobs on every machine, and its ADDRESS column is what hc
takes. `hc attach studio/retries` (a job's name works as well as its address) puts
your terminal on the agent's, on the other machine; `ctrl+\` comes back and leaves
it running:

![hp ls: prices working on local at address t3, retries working on studio at studio/t6](docs/media/ls.png)

![The agent's screen through hc attach: it has read the webhook client and its tests, said what it will change, and is editing src/webhooks.ts](docs/media/attach.png)

**Test while they work.** `test` splits a suite into shards over the machines with
room, on a snapshot of what you have now, so you can go on editing. A live board
follows the shards; then you get a line per shard, and the end of the output of any
that failed:

![The live board: six shards, four on studio and two on local, two of them done](docs/media/test-live.png)

![Six of six shards passed in 5 seconds, against about 12 for the suite in one go](docs/media/test.png)

Studio took four shards, as many as its `max_jobs` allows, and the laptop two. The
mini, at 81% CPU, would have been next.

**Bring the work back.** `wait` returns when the agents are done, `diff` shows what
one changed, and `pull --apply` brings its work back as branch `pool/retries` and
applies it to your work tree, beside your own uncommitted change:

![hp wait sees both agents done; diff --stat shows two files; pull --apply brings them back as pool/retries and applies them; git status shows them modified beside README.md](docs/media/pull.png)

`hp rm retries` then ends the job and gives its tree back. With the skill
installed, Claude Code does the same on its own: it starts jobs with `run`, waits
for them and pulls their work ([For agents](#for-agents)).

## Where work goes

A shared pool admits agents and compute separately. `panel` shows live
and pending starts against each cap. For example, `2+1/4` means two
running, one starting and one slot free. The stricter [limits](docs/sharing.md#limits)
on the caller and destination apply.

- **Agents** need an approved host, room under `max_agents` (default 8)
  and enough free memory (`min_free_pct`, default 10%). Idle pool agents
  count toward the cap. Manual agents count while working. Codex and Claude need a
  confirmed login. If it expires, sign in again on the host with
  `codex login` or `claude auth login` and run `hp doctor --refresh`.
- **Compute** uses `max_jobs` (default 2) for commands, checks, installs and
  test lanes. The memory floor also applies. One-minute load per logical CPU
  above `max_load_per_core` (default 1.0) stops new compute. A busy laptop
  can still host an agent in a ready tree. A first install needs a job
  slot on that host.
- **Checks** can fall back to an eligible host if no helper is ready. If
  both are full, the pool reports that the check never ran. If the sandbox
  prevents starting hc, the approved command can run once in the same
  sandbox outside pool limits. If hc starts but the pool cannot be read,
  the check stops. Follow the direct command only after a confirmed
  non-start and normal approval. Never repeat an uncertain launch.
  See [which checks qualify](docs/sharing.md#running-a-check).

In `hp panel` select a computer, press **e**, then **Space** on
**Pause new work**, **s** to review and **Enter** to save. Current work
continues. Repeat to resume. The [editor](docs/sharing.md#edit-one-computer)
also sets roles, trusted helpers and limits for everyone using that computer.

To return to native placement, use `hp init --unshare --yes`.
This clears participation across the pool. Add `--on studio,mini` to
select specific peers. Existing work, hc links and repository copies remain.
Use pause to stop new starts. Explicit maintenance through `each` still
runs directly on the selected computers.

## What happens on `run`

1. **Place.** Rank eligible computers by load, free memory and occupied
   slots. Agent placement gives more weight to occupancy, compute to CPU.
   Higher `weight` favors a machine. `--needs big` requires a tag and
   `--on studio` pins a target. Both respect shared roles and limits.
   Each shared start reserves a slot before shipping.
2. **Snapshot.** Your work tree as it is now (uncommitted and untracked files
   included, ignored ones left out) becomes a commit, built in a scratch index.
   Your index and files are never touched.
3. **Ship.** Each machine keeps a bare mirror of the repository. A plain HTTPS
   or SSH origin can seed it. Local paths and URLs with embedded credentials
   use a bundle instead. Only the objects it lacks travel, as a git bundle over
   hc's connection: usually a few kilobytes. On this machine the mirror is a
   hardlinked clone so the Git objects can be shared.
4. **Lease a tree.** Each job gets its own git worktree, leased through a
   compare-and-swap document in that machine's hc core, so two runs never get
   the same one. The next job resets a reused tree to its own snapshot but
   keeps ignored files (`node_modules`, `target/`). Dependencies are installed
   again when the lockfile or configured setup inputs change.
5. **Start.** hc labels the job terminal with its name, tree and base.
   The pool uses the machine's login PATH. For shared agents with a tree
   and approved helpers it adds private, job-scoped commands for supported
   tools already installed on the host. A [background worker](docs/sharing.md#preparing-a-helper)
   can prepare one helper while the agent works.
6. **Tell the agent.** A short task footer names the machine and gives
   the `hc send <address>` command for reaching the parent, including
   across computers. Use `--raw` to omit the footer.

`pull` packs the tree's commits and uncommitted changes into one bundle, brings
it back as branch `pool/<job>`, and with `--apply` applies the changes to your
work tree.

### What your machines keep

Only send work to computers you trust with the repository, its history and
your uncommitted files. A snapshot can include untracked files. Setup scripts
and templates are also code and text you choose to share. Keep credentials
out of all three. The pool filters common credential formats, but it cannot
recognize every secret in arbitrary code, prose or command output.

Compute-only machines receive no agent templates. On agent hosts, `refresh`
copies simple Markdown templates for selected programs. Keep templates with
embedded environment assignments, profile selectors or private settings on
the host. Dependency installation runs with the destination's home and
executable path. The pool records a success checksum and discards installer
output, which can include registry credentials.

A machine that ran a job keeps a copy of the repository under its pool root
(`~/.herdr-pool` unless `root` says otherwise). The mirror holds its history:
every branch of `origin` where that machine can fetch from it, otherwise the full
history behind the snapshots it was sent. The work trees hold a checkout with dependencies and
build output. `rm` and `gc` give trees back but keep them warm, `gc --purge`
deletes the free ones, and the mirror stays until you delete it:

```sh
hp repos                          # what each machine keeps: size, trees, jobs, origin
hp repos rm                       # this repository's copies, on every machine
hp repos rm org/api --on studio   # a named one, on some machines
hp repos rm --all                 # every repository's, and the pool's folder with them
```

A copy stays where a job still runs in it, or where a job left work you haven't
pulled (`--force` drops that work); a machine that is out of reach keeps its copy
until you run it again. Claude Code keeps its own records of agents that worked
there: their session logs (`~/.claude/projects/<tree>`) stay unless you add
`--agent-logs`, and its entry for the repository in `~/.claude.json` stays.

## Commands

| | |
|---|---|
| `panel [--once]` | [See live work](docs/sharing.md#live-pool-panel) and press `e` to [edit roles, pause new work or set limits](docs/sharing.md#edit-one-computer) |
| `status` | Machine roles, CPU, free memory, live and reserved slots, and current work |
| `capabilities [--tui]` | [Compare computers](docs/capabilities.md), browse their tools and devices, or filter with `--require` |
| `run <prog> [task]` | Start an agent, template or command where there is room (`--on`, `--needs`, `--require`, `--count N`, `--here`, `--wait-slot`) |
| `exec -- <cmd> [args...]` | [Run a check](docs/sharing.md#running-a-check) from a shared agent tree with the current edits and working directory |
| `results [operation]` | [Recover a check](docs/sharing.md#returning-check-results) that couldn't return its changes safely |
| `ls` | Jobs, trees and addresses, with [activity under each shared agent](docs/sharing.md#following-a-job) |
| `wait [job...]` | Until they stop working (`--any`, `--tail N`). Inside hc, `hc wait --children` does this |
| `diff <job>` / `cat <job> <path>` | Its changes so far, or a file from its tree |
| `pull <job>` | Its work as branch `pool/<job>`; `--apply` puts it in your work tree |
| `rm <job...>` | End it and give its tree back. Refuses while it has unpulled work (`--force`) |
| `phone -- <cmd>` | Run a command here on a [free Android phone](docs/capabilities.md#a-phone-for-a-script-that-already-runs), or tell it to use an emulator |
| `test [-- cmd]` | Split a suite across eligible machines with `--require` and collect [named artifacts](docs/capabilities.md#save-a-report-or-screenshot) per shard |
| `each -- <cmd>` | A shell command on every machine at once |
| `gc` | Give back trees of finished jobs and remove finished terminals (`--purge` deletes free trees) |
| `repos [rm [repo]]` | What each machine keeps of your repositories; `rm` deletes it (`--all`, `--on`, `--agent-logs`) |
| `init` | Connect machines, set up shared roles with `--share` or restore native launches with `--unshare` |
| `add [target]` | Add a machine by ssh or `--via '<command>' --name N`. Use `--defer` to choose roles later |
| `doctor [--fix]` | Check hc, Git, agent logins, direct helper connections and disk. Offer fixes with `--fix` |
| `refresh` | Read each login PATH again and copy eligible hc templates to agent hosts |
| `skill [install]` | The agent skill: print it, or install it in every `~/.claude*/skills` and, for Codex, `~/.agents/skills` |

Use `hp help sharing` for a walkthrough and `<command> --help`
for flags. `run`, `panel`, `status`, `ls` and `wait` support `--json`. Use
`ls --all` to include earlier checks. `run --raw` omits the task footer,
`--clean` starts from HEAD and `--no-setup` skips installs on both hops.
`--here` and `--cwd DIR` run without a pool tree or automatic check routing.
`--wait-slot=60` gives job placement up to a minute to find room.

## Working with hc

herdr-pool decides where a job runs and moves its code; hc is how you see and talk
to it. Every job is an hc terminal, and the ADDRESS column of `ls` (`t3`, or
`studio/t3` on another machine) is what `hc` takes. herdr-pool has no attach of
its own.

```sh
hp run --name fix-the-flaky claude "Fix the flaky test"
hc attach t3                                 # watch or take over; ctrl+\ detaches
hc send t3 "now add a test for it"           # a prompt, without attaching
hp pull fix-the-flaky                # its work, as branch pool/fix-the-flaky
hp rm fix-the-flaky                  # end it and give its tree back
```

| | herdr-pool (job names) | hc (addresses) |
|---|---|---|
| Start | `run`: picks the machine, snapshots your repo into a tree | `hc run [--on M]`: a terminal where you say, no tree |
| Watch | `ls`, `diff`, `cat` | `hc attach`, `hc read`, bare `hc` to pick one |
| Talk | | `hc send`, `hc keys t3 esc`, `hc interrupt` |
| Wait | `wait <job>` | `hc wait <t>` (`--output X`, `--children`) |
| End | `rm`: the terminal and its tree | `hc kill`: only the program; the tree stays taken |

End pool jobs with `rm`, not `hc kill`, so the tree goes back. A job started outside
a git repository has no tree (`-` in `ls`): it is a plain hc terminal, and `pull`
has nothing to bring back.

## Without herdr: Rex, tmux, any terminal

herdr-pool doesn't need herdr, the app. Everything it does goes through hc
(herdr-core), a program of its own with no window: it keeps terminals alive on
each machine and reaches the other machines over ssh. `init` installs it where it's
missing, or:

```sh
curl -fsSL https://releases.herdr.dev/core/install.sh | sh
```

So any terminal works: Rex, Ghostty, iTerm2, the one in your editor, tmux, or an
ssh session. Jobs don't belong to the terminal that started them; they keep running
when it closes, and any terminal can look in with hc.

**In Rex.** Run herdr-pool in a block like any command, and give a job a block of
its own when you want to watch it:

```sh
rex split -- hc attach studio/retries                   # the agent on studio, beside you
rex run --split=below --ratio 35 -- hp test     # a test run in a block underneath
hp run --keep --on studio --name dev -- npm run dev
rex run -- hc attach studio/dev                         # that server, in a window of its own
```

`ctrl+\` detaches and leaves the job running; bare `hc` lists every terminal to pick
one.

**tmux and the rest.** Whatever opens a terminal will do:
`tmux split-window 'hc attach studio/retries'`, a new tab, or `hc attach` right
where you are.

**Agents outside hc.** Claude Code in a Rex block, or anywhere outside an hc
terminal, uses the pool through the skill all the same. hc can only type an
agent's report into an hc terminal, so it waits with `hp wait <job>
--tail 20` instead of `hc wait --children`, and the footer on the job's task asks
that agent to end with a short summary.

## For agents

[The shipped skill](skills/herdr-pool/SKILL.md) covers placement, checks
and collecting work. `hp --skill` prints it. Automatic check
routing works independently of the skill.

- **Short output.** Captured `run` prints a summary per job. `test` prints a line per shard and
  only the tail of failures. Colour, live progress and questions appear only
  when a person is at a terminal. Captured output, which is what agents see, stays plain
  and stable (`HERDR_POOL_PLAIN=1` forces plain; `NO_COLOR` drops colour).
- **No polling.** In hc, agents receive reports and can wait with
  `hc wait --children any`. Outside hc use `hp wait <job> --tail 20`.
- **Clear failures.** A full pool, a busy tree, unpulled work or a template that
  never got its task each comes back as one line that says what to do next.

## Use cases

- **Fan out.** Several agents on independent pieces, each in its own tree, then
  `pull --apply` the ones you keep. Your machine stays free for you.
- **Best of N.** `run --count 3 claude "..."` starts three attempts, on three machines
  when there is room. Compare them with `diff` and keep one.
- **Review swarm.** A `reviewer` template on N files at once:
  `run reviewer "Review src/a.ts"` for each file.
- **Tests while you keep editing.** `test` runs a snapshot, so you can go on
  changing files. Split across machines, a 10-minute suite takes a fraction of
  that.
- **OS or arch matrix.** `test --each -- cargo test` runs the whole suite on every
  machine, for example your Macs, a Linux box and a WSL on a Windows PC.
- **Offload a heavy build.** `run --needs big -- cargo build --release`, then
  `cat <job> target/release/x > x` for an artifact.
- **Long-running servers.** `run --keep --on studio -- npm run dev` keeps it up on
  another machine, and `hc wait studio/t3 --output ready` waits until it's ready.
- **Overnight queues.** `--wait-slot=3600` waits for room instead of failing, so a
  script can start more jobs than fit at once.
- **Fleet chores.** `each -- 'df -h ~'` runs directly on every machine.
  Use `each --on studio -- claude update` for an agent host.

## Config

`~/.config/herdr-pool/config.toml` is optional. Run `hp help config`
for the available fields.

```toml
[defaults]
max_agents = 8      # agents a machine takes at once
max_jobs = 2        # commands, checks, installs and test lanes
min_free_pct = 10   # minimum free memory percentage for shared work
max_load_per_core = 1.0

[machine.studio]
max_jobs = 4
tags = ["big"]
weight = 1.5        # favour it

[repo."acme/web"]
setup = "npm ci --prefer-offline"
test = "npx vitest run --shard={shard}/{total}"
```

Every machine `hc` knows is in the pool. To leave one out, give its section
`ignore = true`: no list shows it and nothing runs there, not even with `--on`.
`hc` keeps the connection. Under `[machine.local]` it leaves out this computer,
which can still start work on the others. With `disabled = true` a machine stays
in the lists and only `--on` picks it.

To keep a personal Android phone out of device work, add its serial to
[`ignore_phones`](docs/capabilities.md#leave-a-phone-out) under `[defaults]`.

A repository can carry its own `.herdr-pool.toml` with `setup`, `setup_when`
and `test`. Without one, setup comes from the lockfile (npm, pnpm, yarn or bun).
Use a separate [`.herdr-pool.shared.toml`](docs/sharing.md#repository-rules)
for local checks, required inputs and exact build outputs.

## Limits

- A single process runs on one computer. An agent and its checks can run
  on different computers. Test shards can also run independently.
- Submodule contents don't travel in snapshots; their pinned commits do.
- A compute-only helper needs no agent login, template or Git author identity.
  Configure a Git identity where you commit. Check [what the pool retains](#what-your-machines-keep).
- `init` looks at your machines with `ssh -o BatchMode=yes`, which stops ssh's own
  questions but not an ssh agent's: with 1Password, Secretive or a security key you
  may be asked to approve (or touch) once for each machine it looks at.
- Trust is hc's: anyone who can reach your hc socket can run commands on every
  machine you added. Sessions are not a security boundary.

## Native Windows x64

Use native herdr-core, Git for Windows in its default directory, Rust
with the MSVC C++ build tools, and a checkout of this branch. Run in
PowerShell as the Windows user who runs hc.

```powershell
.\scripts\install-windows.ps1
hp capabilities --on local
```

The installer builds `herdr-pool.exe` under `$HOME\.local\bin`. `hp.exe` is a copy of it. Keep that
folder on the user's PATH. Use `-Update` to replace an earlier build.
A checksummed, private [embedded Python](https://www.python.org/downloads/release/python-31411/)
under `$HOME\.local\share\herdr-pool` handles inventory, account status
and artifact checks. It stays off PATH. The runner uses Git Bash for the
snapshot protocol, setup scripts and shell test lines. Windows processes
receive native paths and run under the account on the destination.

Connect the PC in hc first. Use this build on both sides. For a peer
named `desktop`, these commands check the connection, ship the current
repository, run a test and bring changes back.

```sh
hp capabilities --on desktop --require os=windows
hp run --on desktop --name platform node -p process.platform
hp wait platform
hp pull platform
hp test --on desktop --shards 1 -- 'git status --short'
```

To host agents, install the native clients on the PC and sign in there.
For Agent Prism, add each local profile with `agp add ID` or
`agp add --codex ID` and follow the printed login command. Run `agp setup`
for existing logins. Check `agp status` before opting in to the
[agent roles](docs/sharing.md). Login data stays on the PC. Claude can
ask for approval the first time a Windows worktree opens.

Windows supports direct jobs, test shards, file collection and agent
launches. Checks run on the Windows agent's machine. Automatic forwarding
of individual checks (`exec`, wrappers and `results`) needs a Unix agent
host. Use `run` or `test` for explicit placement on Windows.

## Linux and WSL

macOS and Linux support x86_64 and arm64. `status` shows each one's system, chip,
cores and memory either way; on Linux the pool reads load and memory from
`/proc`. When git is missing, `doctor` gives the install command for the
machine's system.

**WSL 2 on a Windows PC** is Linux to the pool; `status` and `init` call it
`WSL`. Run hc, Git and the tools for each role inside WSL. Install and
sign in to agents there only if WSL hosts them.

- **ssh is WSL's own.** The pool reads `~/.ssh/config` and `known_hosts` in
  WSL, not the ones in your Windows user folder: copy your config and keys
  over (or create new keys and let `init` install them).
- **Tailscale.** If Tailscale runs on Windows, `init` asks the Windows
  client (`tailscale.exe`) for your devices, and WSL reaches them through
  Windows. Tailscale inside WSL works too.
- **Code stays in the Linux file system.** Work in `~/src/...`, not
  `/mnt/c/...`: snapshots, work trees and installs are much faster there.
- **A WSL as another machine.** To give a Windows PC's WSL jobs, other
  machines need ssh into WSL itself. Run `sshd` in WSL and reach it through
  Tailscale in WSL or WSL's mirrored networking, then `hp add` it
  like any Linux box. A [native Windows](#native-windows-x64) worker is a
  separate target.

## Development

The [three-core workflow test](docs/three-core-test.md) covers shared
placement and the live panel with stand-in agents. Use
`sh tests/integration.sh --fixture` after a release build to run it without hc.

```sh
cargo test                                       # unit tests, real git included
cargo build --release && sh tests/integration.sh  # end to end with real hc
HPIT_REMOTE=you@other-mac sh tests/integration.sh # ... with a real second machine
cargo build --release && sh docs/demo/record.sh   # the video and stills above, again
cargo clippy --all-targets -- -D warnings         # lints, as CI runs them
```

CI ([.github/workflows/ci.yml](.github/workflows/ci.yml)) runs clippy on
macOS and Linux, the unit tests on Linux x86_64 and arm64, macOS and WSL 2,
the integration suite with a real hc on Linux and in WSL, a build with the
oldest supported Rust (1.85), and both ways of `scripts/install.sh`.

[`docs/demo`](docs/demo) holds the synthetic pool behind the video and says how to
record it again or look around in it.

To release, run `sh scripts/release.sh X.Y.Z` from a clean `main`. It bumps the
version, tags it and publishes the GitHub release. Then it updates the formula in
[jeffarese/homebrew-tap](https://github.com/jeffarese/homebrew-tap), waits for the
tap's CI to build the bottles and publishes them, so `brew upgrade` picks the
release up. The tag also starts the
[Release workflow](.github/workflows/release.yml), which adds static binaries
for macOS (arm64, x86_64) and Linux (x86_64, arm64), their `SHA256SUMS` and
build provenance to the GitHub release, for the `curl … | sh` install.

The integration test runs a scratch hc session plus two more on the same host,
standing in for other machines. With `HPIT_REMOTE`, machine `b` is that host
over ssh instead, running a scratch core whose files all stay in one folder
under `/tmp` there. It never touches your own sessions, config, templates or
Claude Code config on either machine (its cores get a scratch
`CLAUDE_CONFIG_DIR`), and it stops every core it started.
