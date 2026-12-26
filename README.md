# herdr-pool

[![CI](https://github.com/jeffarese/herdr-pool/actions/workflows/ci.yml/badge.svg)](https://github.com/jeffarese/herdr-pool/actions/workflows/ci.yml)

Your machines as one pool for coding agents and test runs, built on
[herdr-core](https://github.com/herdrdev/herdr-core) (`hc`).

```sh
herdr-pool config                                           # preview placement and edit limits
herdr-pool run claude "Fix the flaky test in src/auth.ts"   # find a signed-in computer with room
herdr-pool exec -- npm run build                            # foreground build on a spare worker
herdr-pool test -- npx vitest run                           # one suite, split across machines
herdr-pool pull fix-the-flaky --apply                       # the agent's work, into your tree
```

Sign in to your agent on one computer. Start a task from your laptop and
herdr-pool finds that computer, sends your code and brings the work back.
The agent can use other computers for dependency installs, builds and tests.
hc runs the terminals, routes replies back to the parent and stores the
reservations. There is no extra service to run.

<p align="center">
  <img src="docs/media/demo.gif" width="960" alt="A terminal session. herdr-pool status shows three machines with very different room: this laptop at 38% CPU, an idle studio and a busy mini. Two Claude Code agents start, one on studio and one on the laptop. hc attach shows one of them at work on studio. A test suite runs as six shards over studio and the laptop and passes in 5 seconds. herdr-pool wait sees both agents finish, diff shows what one changed, and pull --apply brings it into the work tree.">
</p>
<p align="center"><sub>
  64 seconds, unedited (<a href="docs/media/demo.mp4">MP4</a>). The machines, their hardware and load, the
  repository and the agents are synthetic: three hc cores on one Mac reporting made-up specs, and a script
  standing in for Claude Code. herdr-pool, hc, the snapshots, work trees, test shards and the change brought
  back are real. <a href="docs/demo">How it was recorded.</a>
</sub></p>

## Install

```sh
brew install jeffarese/tap/herdr-pool
herdr-pool init          # sets the pool up and installs the agent skill
```

**Upgrading a shared pool?** Finish or recover existing jobs first. Before
using worker offload, update herdr-pool wherever people or agents start
or clean up shared jobs. Older clients can lose track of results in transit.
Build-only workers need no herdr-pool install.

If an older client lost ownership details, inspect an intact checkout with
`herdr-pool diff JOB --stat` and `herdr-pool cat JOB PATH`. If a worker
reports cleanup still in progress, retry once it finishes. If cleanup was
interrupted, first confirm it has stopped on that worker. Only then remove
the exact empty directory named in the message. Never use a wildcard.

Run `brew upgrade herdr-pool`, then `herdr-pool skill install` to refresh
the agent skill. `herdr-pool doctor` reports stale copies. Apple silicon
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
5. **Ready to work.** It reads the login PATH, copies your hc templates and
   checks Git, agent logins, worker routes and disk. Keep secrets out of
   templates. It offers to set Git identity for agents and update old hc versions.
6. **The skill.** It installs or updates the agent skill for Claude Code.

One machine at a time: `herdr-pool add` (pick from what was found),
`herdr-pool add user@host`, or `herdr-pool add --via '<command>' --name N` for
machines you reach some other way (`fly ssh console -a app --pty=false -C`).
Without a terminal (scripts, agents), `add` behaves like
`hc machine add --install` and asks nothing. `herdr-pool doctor` checks
everything later; `doctor --fix` puts right what it can, asking first (without a
terminal it changes only what `--yes` allows).

**Claude Code's folder trust.** Claude Code asks before it works in a folder it
hasn't seen, and an agent in a new pool tree would sit at that question. It keys
that trust by the tree's repository, which for pool trees is the mirror the pool keeps
on each machine. So when you `run` Claude Code, herdr-pool records the trust
Claude Code's own message suggests (`projects[<mirror>].hasTrustDialogAccepted`
in `~/.claude.json` there). It does this once per repository and machine, and again
after a run where Claude Code didn't take its task, and only where Claude Code is set
up already. Update herdr-pool on that computer for the local trust helper.
It can also use an installed Python 3 in isolated mode. If the check fails,
attach to the named terminal and review the prompt there.
`trust = false` in the config leaves the question for you to answer with
`hc attach`.

## One sign-in, two ways to work

Install herdr-pool on the laptop where you type and on the computer that
runs your agent. Sign in on the agent computer with `codex login` or
`claude auth login` in its terminal. A headless Codex host can use
`codex login --device-auth` if enabled. Keep credentials on that computer.

| Where the agent runs | On the laptop | On studio |
|---|---|---|
| Laptop | Sign in and run `herdr-pool add mini` | No setup needed |
| Studio | Run `herdr-pool add studio` | Sign in and run `herdr-pool add mini` |

Here `mini` lends compute. It needs hc, Git and your project's tools.
The agent host needs **its own hc link** to mini, even if the laptop
already has one. The laptop can be signed out and have no link to mini.
You can use `herdr-pool init` on each caller to set up those links.

1. Open `herdr-pool config` on the laptop. Check the login, available slots
   and setup location for your CLI. **Build / test** previews a command
   launched from this laptop. The host route shows which worker the selected
   agent computer can reach. The agent's own sandbox may still block it.
   `config --plain` and `config --json` are read-only.
2. From a Git checkout with a commit, run
   `herdr-pool run --name totals codex "Fix checkout totals and test the change"`.
   Use `claude` instead if that's your signed-in agent. No host flag is needed.
3. Follow the work with `herdr-pool wait totals --tail 20`, review
   `herdr-pool diff totals`, then `herdr-pool pull totals --apply` and
   `herdr-pool rm totals`.

If studio shows no worker, run `herdr-pool doctor` and check that
`herdr-pool` is on studio's login PATH. Run `herdr-pool exec --check` in
a checkout **on studio** to see its choice or the reason no worker fits.
`--check --for-agent` previews only the host route without needing a checkout.
Check `hc machine ls` there and add the worker from studio if missing.
After a PATH change, run `herdr-pool doctor --refresh` on the caller.

### Setup, builds and tests

By default, `run` prepares dependencies **beside the agent**. A check from
studio can reach mini even when a command inside Codex or Claude cannot.
With a worker in sight the task footer asks the agent to check access, then
use `herdr-pool exec -- <command>` for dependency tools, builds and tests.
The first such command prepares the worker's own tree. A direct `npm test`
runs beside the agent. The pool installs no shell hooks or command replacements.

**If the agent's sandbox blocks a command**, ask the agent to request
approval for that exact command, for example `herdr-pool exec -- npm test`.
Approve it once if you trust the command and project. You can also run the
test directly in the agent checkout if its dependencies are ready. If a
command may already have started, inspect `herdr-pool ls --all` before
doing anything else. Never assume a lost reply means it did not run.

**To install only on a worker**, first run `herdr-pool exec --check` and
a small command such as `herdr-pool exec -- npm test` **inside that agent**.
Confirm the command actually ran on the worker. If both worked without
an approval prompt, open `herdr-pool config` on the laptop, select
that computer and press Enter. Choose **Codex setup** or **Claude setup**,
set it to **Worker** and press **s**. Ordinary launches now leave setup to
the first `exec` when a worker is available. Dependencies may be absent in
the agent checkout. The preference grants no access. A single approval
never changes it. If the launcher or sandbox changes, keep the current
checkout and collect any edits first. Reset the setup field with **x**
and save. Use `run --setup-on-agent` on your next launch if access is blocked
or editor and type tools need local dependencies. Use `run --setup-on-worker`
for one run after checking access.

The saved choice applies to a plain invocation such as `run codex "Fix totals"`
on the selected computer. Templates, explicit executable paths, noninteractive
commands (`codex exec` or `claude -p`), extra agent options and local profile
overrides (`CODEX_HOME` or `CLAUDE_CONFIG_DIR`) keep setup beside the agent.
The setting is in the caller's user
config, for example `worker_setup_agents = ["codex"]` under `[machine.studio]`.
It is independent of API billing and cannot be set by a repository.

**Access to hc can let the agent start programs outside its sandbox here
and on linked computers with the connected accounts' permissions.** Writable
folders do not limit those programs. In Codex, `sandbox_workspace_write.network_access`
also controls general network access and `sandbox_workspace_write.writable_roots`
controls additional write locations. The pool changes neither. An agent
command needs access to hc, its checkout, temporary storage, and the actual
Git mirror, including objects and refs under the configured pool `root`
(usually `~/.herdr-pool`). It also needs the caller's result lock beside
the state file, normally `~/.local/state/herdr-pool/state.json`. Check
`HERDR_POOL_STATE` or `XDG_STATE_HOME` if you use a custom state location.
Use that same location to recover a pending result after a restart.
Run `herdr-pool exec --check` in the actual checkout to diagnose access.

- With no suitable worker, a failed check, `--raw` or no usable task footer,
  setup runs beside the agent as usual. `run --no-setup` skips automatic
  setup for that tree and its agent's `exec` calls. Ordinary command jobs
  and sharded tests keep their own setup.
- Each `exec` picks again, preferring a worker with matching OS and CPU
  architecture and a free job slot. If none fits or the copy fails before
  launch, it can run on the agent computer when allowed and under its cap.
  Deferred dependencies are installed there once if needed. A command that
  may have started is never replayed automatically.

Use foreground commands that need no login, input or interactive terminal.
`exec` sends the current checkout, including untracked files, and runs from
the same relative directory. Keep secrets out of the snapshot, setup and
command arguments. The worker receives no agent login. Output, exit status
and file changes come back, even on a test failure. Changes arrive unstaged.
Ignored dependencies and build outputs stay on the worker. If both sides
changed a file, your version stays and `exec` prints a recovery branch and
the commands to inspect it and restore individual files.

## A session

What the video shows, a step at a time, from inside a repository.

**See the pool.** `status` shows each machine's chip, cores and memory, how busy
its CPU and memory are, and how many pool agents and jobs it runs against its caps.
Here the laptop you type on is at 38%, the studio is nearly idle and tagged `big`,
and a small mini is busy with somebody's dev servers:

![herdr-pool status: local, this laptop, an M3 Pro with 12 cores and 36 GB at 38% CPU; studio, an M2 Ultra with 24 cores and 192 GB, tagged big, at 6%; mini, an M4 with 10 cores and 16 GB, at 81%](docs/media/status.png)

**Hand out work.** `run` takes a snapshot of your work tree with your uncommitted
changes, sends the machine only what it lacks of it (480 bytes here), gives the job
a work tree of its own there and starts the agent. This example shows setup
on the agent computer.

![herdr-pool run --name retries claude "Add retries to the webhook client": the snapshot, sent to studio, a work tree there, dependencies already installed, Claude Code told to trust the trees, and a card with the commands to watch it, wait for it and bring its work back](docs/media/run.png)

The first agent went to the idle studio. The second, started the same way, went to
the laptop: studio already ran one, and the mini is busy.

**Follow it.** `ls` lists jobs on every machine, and its ADDRESS column is what hc
takes. `hc attach studio/retries` (a job's name works as well as its address) puts
your terminal on the agent's, on the other machine; `ctrl+\` comes back and leaves
it running:

![herdr-pool ls: prices working on local at address t3, retries working on studio at studio/t6](docs/media/ls.png)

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

![herdr-pool wait sees both agents done; diff --stat shows two files; pull --apply brings them back as pool/retries and applies them; git status shows them modified beside README.md](docs/media/pull.png)

`herdr-pool rm retries` then ends the job and gives its tree back. With the skill
installed, Claude Code does the same on its own: it starts jobs with `run`, waits
for them and pulls their work ([For agents](#for-agents)).

### Where work goes

The scheduler checks the requested CLI on each candidate. For Codex and
Claude it prefers verified subscription logins, then verified logins of
unknown billing method. An unverified login is a last resort. A known API
or provider login can incur usage charges. Automatic placement can use it
when the same CLI uses that billing class here, or you explicitly allow that
CLI on that destination. A one-time `--on` pin can also select it.

Among suitable machines with room, load and limits matter.

- **Agents** mostly wait on a model, so what counts most is how many the machine
  already runs against its `max_agents`, then its CPU and memory.
- **Commands and test shards** use the CPU, so its load counts most, then how
  many it runs against `max_jobs`, then memory.
- A busy laptop gets less work. `weight` can favour or spare a machine.
  `--needs big` requires the tag. `--on` and `--here` stay pinned, including
  on manual-only computers. Tags, reachability, login checks and caps still
  apply. Use `--wait-slot` to wait for a busy slot.

## What happens on `run`

1. **Place.** Reserve a slot before copying. The pool counts other launches
   in progress and active agents you started by hand. `max_agents` limits
   agents and `max_jobs` limits commands and test shards.
2. **Snapshot.** Your work tree as it is now (uncommitted and untracked files
   included, ignored ones left out) becomes a commit, built in a scratch index.
   Your index and files are never touched.
3. **Ship.** Each machine keeps a bare mirror of the repository. The first
   copy can use `origin` unless its URL contains private options or embedded
   access details. A build worker gets a bundle without the agent's origin.
   Only the objects it lacks travel, as a git bundle over
   hc's connection: usually a few kilobytes. On this machine the mirror is a
   hardlinked clone and nothing is copied.
4. **Lease a tree.** Each job gets its own git worktree, leased through a
   compare-and-swap document in that machine's hc core, so two runs never get
   the same one. Trees are reused: the next job resets to its own snapshot but
   keeps ignored files (`node_modules`, `target/`). Setup runs in the selected
   tree when its command or watched files change, or after a fresh checkout.
5. **Start.** An hc terminal in that tree, labelled with the job's name, tree
   and base, so hc itself is the registry. The PATH is the machine's login-shell
   PATH. A core started over ssh gets a bare PATH where Homebrew, node and the
   agents are missing.
6. **Tell the agent.** Agents get a short footer on their task: where they are,
   and the exact `hc send <address>` that reaches their parent. On another
   machine that address is not `$HC_TERMINAL_ID`; herdr-pool works out the right one.

`pull` packs the tree's commits and uncommitted changes into one bundle, brings
it back as branch `pool/<job>`, and with `--apply` applies the changes to your
work tree.

**If a start was never confirmed**, use Ctrl-C at the original launcher if
it is still preparing. Check `herdr-pool ls --all` before retrying. A matching
finished terminal shows the exit status and you can inspect and pull its
changes. A starting checkout without a confirmed terminal may still need
inspection. Slot expiry can let another job start while the original checkout
and Git pin stay protected, even through `gc --force --purge`. Keep the lease
intact and check the original host when it reconnects.

### What your machines keep

A machine that ran a job keeps a copy of the repository under its pool root
(`~/.herdr-pool` unless `root` says otherwise). The mirror holds its history:
every branch of `origin` where that machine can fetch from it, otherwise the full
history behind the snapshots it was sent. The work trees hold a checkout with dependencies and
build output. `rm` and `gc` give trees back but keep them warm, `gc --purge`
deletes the free ones, and the mirror stays until you delete it:

```sh
herdr-pool repos                          # what each machine keeps: size, trees, jobs, origin
herdr-pool repos rm                       # this repository's copies, on every machine
herdr-pool repos rm org/api --on studio   # a named one, on some machines
herdr-pool repos rm --all                 # every repository's, and the pool's folder with them
```

A copy stays where a job still runs in it, or where a job left work you haven't
pulled (`--force` drops that work); a machine that is out of reach keeps its copy
until you run it again. Claude Code keeps its own records of agents that worked
there: their session logs (`~/.claude/projects/<tree>`) stay unless you add
`--agent-logs`, and its entry for the repository in `~/.claude.json` stays.

## Commands

| | |
|---|---|
| `status` | Machines: state, CPU, free memory, agents and jobs against their caps |
| `config [--plain \| --json]` | Preview placement and worker routes, edit limits and billing preferences |
| `exec -- <cmd>` | Run a foreground command and return output, edits and exit code. Use `exec --check` to preview a worker |
| `run <prog> [task]` | Start an agent, template or command where there is room (`--on`, `--needs`, `--count N`, `--here`, `--wait-slot`) |
| `ls` | Jobs on every machine, with state and tree |
| `wait [job...]` | Until they stop working (`--any`, `--tail N`). Inside hc, `hc wait --children` does this |
| `diff <job>` / `cat <job> <path>` | Its changes so far, or a file from its tree |
| `pull <job>` | Its work as branch `pool/<job>`; `--apply` puts it in your work tree |
| `rm <job...>` | End it and give its tree back. Refuses while it has unpulled work (`--force`) |
| `test [-- cmd]` | One suite split across machines; a line per shard, failures' tails, exit code |
| `each -- <cmd>` | A shell command on every machine at once |
| `gc` | Give back trees of finished jobs and remove finished terminals (`--purge` deletes free trees) |
| `repos [rm [repo]]` | What each machine keeps of your repositories; `rm` deletes it (`--all`, `--on`, `--agent-logs`) |
| `init` | Set the pool up: find your machines, help ssh in, install hc, check them, install the skill |
| `add [target]` | Add a machine: pick from those found, `user@host`, or `--via '<command>' --name N` |
| `doctor [--fix]` | Check hc, git, the agents and disk everywhere; `--fix` puts right what it can |
| `refresh` | Ask machines' login PATH again and copy your hc templates there (was `setup`) |
| `skill [install]` | The agent skill: print it, or install it in every `~/.claude*/skills` |

Every command takes `--help`, and the ones that report take `--json`.

## Working with hc

herdr-pool decides where a job runs and moves its code; hc is how you see and talk
to it. Every job is an hc terminal, and the ADDRESS column of `ls` (`t3`, or
`studio/t3` on another machine) is what `hc` takes. herdr-pool has no attach of
its own.

```sh
herdr-pool run claude "Fix the flaky test"   # prints its address, e.g. t3
hc attach t3                                 # watch or take over; ctrl+\ detaches
hc send t3 "now add a test for it"           # a prompt, without attaching
herdr-pool pull fix-the-flaky                # its work, as branch pool/fix-the-flaky
herdr-pool rm fix-the-flaky                  # end it and give its tree back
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
rex run --split=below --ratio 35 -- herdr-pool test     # a test run in a block underneath
herdr-pool run --keep --on studio --name dev -- npm run dev
rex run -- hc attach studio/dev                         # that server, in a window of its own
```

`ctrl+\` detaches and leaves the job running; bare `hc` lists every terminal to pick
one.

**tmux and the rest.** Whatever opens a terminal will do:
`tmux split-window 'hc attach studio/retries'`, a new tab, or `hc attach` right
where you are.

**Agents outside hc.** Claude Code in a Rex block, or anywhere outside an hc
terminal, uses the pool through the skill all the same. hc can only type an
agent's report into an hc terminal, so it waits with `herdr-pool wait <job>
--tail 20` instead of `hc wait --children`, and the footer on the job's task asks
that agent to end with a short summary.

## For agents

`skills/herdr-pool/SKILL.md` is about 2.4 KB. It loads only
when a task calls for it, and it covers the whole workflow, so an agent doesn't
need hc's manual.
The CLI is written for agents as much as for people:

- **Short output.** `run` prints one line. `test` prints a line per shard and
  only the tail of failures. Colour, live progress and questions appear only
  when a person is at a terminal. Captured output, which is what agents see, stays plain
  and stable (`HERDR_POOL_PLAIN=1` forces plain; `NO_COLOR` drops colour).
- **No polling.** Agents in hc terminals get reports and notes typed in, and
  wait with `hc wait --children`.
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
- **Fleet chores.** `each -- brew upgrade`, `each -- claude update`,
  `each -- 'df -h ~'`.

## Config

Use `herdr-pool config` to preview changes. Select a computer and press Enter
to edit it. Use **d** for defaults, **p** to spare the laptop, **x** to reset
a field, **s** to save, **r** to refresh and **q** to quit. The **Codex API**
and **Claude API** toggles allow possible charges on that computer's existing
login independently. They give no computer access to another's credentials.
The optional file is `~/.config/herdr-pool/config.toml`. Run
`herdr-pool help config` for every field.

```toml
[defaults]
max_agents = 8      # agents a machine takes at once
max_jobs = 2        # commands and test shards at once

[machine.studio]
max_jobs = 4
tags = ["big"]
weight = 1.5        # favour it
# allow_provider_agents = ["codex"]   # opt in to possible Codex API charges
# worker_setup_agents = ["codex"]     # after checking worker access inside Codex

[repo."acme/web"]
setup = "npm ci --prefer-offline"
test = "npx vitest run --shard={shard}/{total}"
```

For `exec` from an agent tree, the **agent computer** looks up the original
repository name (such as `acme/web` or the original folder) in its own user
config. Missing fields come from the checkout's `.herdr-pool.toml`. A
laptop-only override stays on the laptop. Put shared setup in the repository,
or configure it on studio if the agent runs there. Use `setup_when` to list
files that trigger setup. The default uses the lockfile (npm, pnpm, yarn or bun).

## Limits

- One job runs on one machine. herdr-pool splits work that can be split
  (agents, test shards); it doesn't spread one process over several machines.
- Submodule contents don't travel in snapshots; their pinned commits do.
- The computer running an agent needs that CLI and its login. Machines
  making commits need a Git identity. Workers need the project's tools.
- `init` looks at your machines with `ssh -o BatchMode=yes`, which stops ssh's own
  questions but not an ssh agent's: with 1Password, Secretive or a security key you
  may be asked to approve (or touch) once for each machine it looks at.
- Trust is hc's: anyone who can reach your hc socket can run commands on every
  machine you added. Sessions are not a security boundary.

## Linux and WSL

Every machine in the pool, this one included, can be a Mac or a Linux box;
hc runs on both, x86_64 and arm64. `status` shows each one's system, chip,
cores and memory either way; on Linux the pool reads load and memory from
`/proc`. When git is missing, `doctor` gives the install command for the
machine's system.

**WSL 2 on a Windows PC** is Linux to the pool; `status` and `init` call it
`WSL`. Run herdr-pool, hc, git and the agents inside WSL:

- **ssh is WSL's own.** The pool reads `~/.ssh/config` and `known_hosts` in
  WSL, not the ones in your Windows user folder: copy your config and keys
  over (or create new keys and let `init` install them).
- **Tailscale.** If Tailscale runs on Windows, `init` asks the Windows
  client (`tailscale.exe`) for your devices, and WSL reaches them through
  Windows. Tailscale inside WSL works too.
- **Code stays in the Linux file system.** Work in `~/src/...`, not
  `/mnt/c/...`: snapshots, work trees and installs are much faster there.
- **A WSL as another machine.** To give a Windows PC's WSL jobs, other
  machines need ssh into WSL itself, not into Windows: run `sshd` in WSL
  and reach it through Tailscale in WSL or WSL's mirrored networking, then
  `herdr-pool add` it like any Linux box. A Windows device that Tailscale
  lists (OS `windows`) can't join as it is; `init` says so.

## Development

```sh
cargo test                                       # unit tests, real git included
cargo build --locked
python3 -B tests/panel.py                       # mock hc, terminal and JSON
python3 -B tests/panel.py --cores               # disposable hc sessions
python3 -B tests/workflow.py                    # both sign-in routes, fallback and native billing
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
