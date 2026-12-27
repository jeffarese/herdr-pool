# Participation and job settings

Sharing requires a one-time choice in setup or the panel. Reading a pool
doesn't enroll a computer. A missing policy keeps legacy native launches
available. AGP and exclusive device reservations require explicit sharing.
A saved policy starts with no hosted agents, no compute lending
and no approved helpers. A computer can coordinate work without taking
either role.

* To host agents, select their resolved program names. For a template, use
  the agent it runs. The login stays on that computer.
* To lend compute, enable checks, commands, test lanes and dependency installs.
  An agent host may also lend compute. For delegated checks, the host must
  approve the helper's **core ID** and the helper must accept compute.
* Pause stops new admissions of both kinds. Resume retains the choices.
  Existing work can finish after a pause, a lower limit or an opt-out.

## Setup from the laptop

See [the two layouts](../README.md#one-login-two-ways-to-start) or
`herdr-pool help sharing` for a first run. The [workflow test](three-core-test.md)
used simulated hc with stand-ins. The [live trials](live-handoff.md#verification-status)
describe what has been verified with signed-in agents.

Connect each machine with hc first. For a new computer,
`herdr-pool add --defer user@host` connects it without copying templates
or checking agents. A script must pass `--yes` to allow installing hc.

Run `herdr-pool init --share` at a terminal. Choose the computer already
signed in for each agent, including the laptop if appropriate. Choose
helpers you trust with your repository. Review the roles and direct links
before saving. Each install or connection change needs separate approval
and takes effect immediately, even if you decline to save the roles.

Hosts and helpers may keep Git history, edits, untracked files and builds.
They can execute setup and pool commands. Checks can return output and
declared files. Keep secrets out of the repository, templates, commands
and output. Agent logins and profiles stay on the host. A helper needs
hc, Git and the project's tools on its login PATH. It needs no agent,
template, Git author identity or herdr-pool binary. For automatic checks,
match the host's OS and CPU architecture and install each check tool on
both computers.

**Python on the helper.** Agent checks also need a working `python3` with
the standard library available under `-I -S`. Python 3.9.6 was the oldest
version exercised in the simulated three-computer run. Setup, doctor and
the panel test the isolated interpreter and required features. On macOS
the pool skips Apple's `/usr/bin/python3` launcher when `xcode-select -p`
fails. A missing or broken runtime leaves the helper available for direct
`run` commands and `test` lanes. Use `--require python3` to stop setup
instead. Install Python 3 on the helper's login PATH, then run
`herdr-pool doctor --refresh`. The pool rechecks before sending a tree
for preparation or an agent check.

For example, to coordinate from the laptop, host Codex and Claude on
`studio` and let them use `mini` for checks that require Cargo, run

```sh
herdr-pool init --share --host studio=codex,claude --helper mini --require cargo,python3 --yes
herdr-pool doctor
```

Use `--require` to check named tools on helpers. In a script, omit
`--yes` to validate and preview. A pending change exits
with status 2. A script never prompts or repairs a missing prerequisite.
Repeating a saved plan checks it again without rewriting it or recopying
templates. Use `herdr-pool refresh --on studio` to refresh the login PATH
and eligible templates.

* Repeat `--host` for more hosts. Use `--host local=codex` for the laptop.
  The laptop coordinates unless you explicitly give it work. List every
  desired agent on each selected host and every helper those hosts may use.
  A machine named only by `--helper` becomes compute only. Other unnamed
  peers keep their settings.
* A new host also takes dependency installs, local checks and direct pool
  commands. Repeating `--host` preserves an existing compute opt-out,
  pause and limits. To grant compute explicitly, also name that host with
  `--helper`. A cold install needs compute and a free job slot on the host.
  With compute off or `max_jobs = 0`, an agent can still use a ready tree
  if the host is accepting agents.
* The host needs a compatible herdr-pool on its login PATH. Use the same
  build as on the laptop. It checks its own outgoing hc connection to each
  helper by core ID. The names can differ. The laptop does not relay work.
  If the link is missing, on `studio` run `hc machine add --name mini user@mini`
  with an SSH target that works from there. For an hc login issue, use
  `hc machine ls` and `hc machine login NAME` on the computer making the
  connection. Agent sign-in uses `codex login` or `claude auth login` on
  the agent host.
* To restore native launches, run `herdr-pool init --unshare --yes`.
  This clears participation on the laptop and all its known peers.
  Use `--on studio,mini` to clear just those computers. An unreachable
  selection must be reconnected or excluded. Existing files, hc links
  and active reservations stay in place.

## Agent readiness

### Agent Prism

Each AGP host keeps its own accounts. Sign in there and check `agp status`
locally. The pool supports the AGP 0.3 status format. It asks AGP on the
destination whether the selected profile for the requested provider is
usable and unexpired. It checks again just before launch. The response
sent back to the coordinator contains a state such as signed in or expired.
Profile names, account lists and raw status responses stay on the host.

| Host role | Launch | Session |
| --- | --- | --- |
| `agp` | `herdr-pool run agp "Review the parser"` | Claude selected by AGP |
| `agp-codex` | `herdr-pool run agp codex "Review the parser"` | Codex selected by AGP |
| `codex` | `herdr-pool run codex "Review the parser"` | Native Codex |
| `claude` | `herdr-pool run claude "Review the parser"` | Native Claude Code |

Use the scripted setup to choose AGP roles. For example, to keep Claude
accounts in AGP and use the native Codex login on the same host, preview
the selection from a non-interactive shell.

```sh
herdr-pool init --share --host studio=agp,codex --helper mini </dev/null
```

Review the complete list of roles, then add `--yes` to save it. Include
`agp-codex` only if AGP has an eligible Codex profile too. That name is
a role. Use `agp codex` to launch it. Templates can use the literal
commands `agp` and `agp codex`. Account selection and quota handling
belong to AGP. Per-invocation account overrides are unsupported.
The host's agent limit still controls total concurrency across all profiles.
Folder trust belongs to the selected Claude profile. For `run agp` in a pool
tree, the host asks AGP which account it would pick and records the trust of
that one repository there with `agp exec`. AGP gives its other accounts the
same trust when it starts them, unless its `sync_trust` is off. `trust = false` turns this off. The Codex flag
is only added to a direct `run codex`, not to `run agp codex`. If an
interactive agent stops for a prompt, attach to its terminal with
`hc attach ADDRESS`.

To keep a laptop for coordination, leave it out of both role lists. If it
already accepts work, remove those roles in the panel. For compute work
with SDKs or emulators, see [capabilities](capabilities.md).

### Login checks

`herdr-pool doctor` shows each installed agent's version and login state
on agent hosts. Codex and Claude report their own status on that computer.
Only the result leaves it. A working hc connection and a version number
tell you nothing about an agent's login.

If the session expired or the agent signed out, sign in on its host and
run `herdr-pool doctor --refresh`. This also checks the login PATH again.
An unavailable check may mean the host took too long to reply.

An **unverified** agent is installed, but its login could not be confirmed.
Codex and Claude require a positive status for shared placement. For agents
without a supported login check, explicitly select a host where the agent
works. Compute-only helpers need no agent login.

## Limits

| Setting | Default | Applies to |
| --- | ---: | --- |
| `max_agents` | 8 | Concurrent agents, including pending starts |
| `max_jobs` | 2 | Concurrent compute work, including pending starts |
| `min_free_pct` | 10 | Both kinds require at least this percentage of memory free |
| `max_load_per_core` | 1.0 | Compute requires one-minute load divided by logical CPU count at or below this value |

Counts are nonnegative integers. Zero closes just that kind of work.
The memory threshold is an integer from 0 to 100. The load ceiling must be
positive and finite. Missing or stale required readings prevent admission.
A busy CPU alone never disqualifies an agent host. A cold install still
needs compute capacity.

The caller's `config.toml` can set these fields in `[defaults]` or override
them under `[machine.studio]`. Use the lower counts and CPU ceiling and the
higher memory floor at each hop. For example, a caller with `max_jobs = 4`
can take only one slot on a helper that sets `max_jobs = 1`. Existing
`defaults.local`, `disabled`, tags, weights and roots keep their meanings.

## Repository rules

Keep `setup`, `setup_when` and `test` in `.herdr-pool.toml` so older clients
can read them. Per-user repo settings still win field by field. Additional
rules live in a separate optional `.herdr-pool.shared.toml` in the repo root.

```toml
local_only = false
local_commands = ["make"]
requires = [".env"]
outputs = ["dist/index.js"]
```

Set `local_only = true` to keep all agent checks on the host. Otherwise
`local_commands` lists program names to keep there. A required input missing
from the helper snapshot keeps a check local. Never send an ignored input
to fill the gap. `outputs` names exact regular files relative to the
repository root. List each product separately. Directories, links and
paths outside the tree are unsafe. Rules cannot enable machines or
authorize commands. Unknown rules and unsafe paths are errors.

Common build commands such as `cargo build`, `make` and `npm run build`
stay on the host without declared outputs. Explicit destinations such as
`-o dist/app` must match the declarations. For a custom build script or
one with unpredictable outputs, put its program in `local_commands`.
The pool cannot infer which files a shell script will need later.

## Storage and handoff

Use `sharing::DISCLOSURE` before confirming a sharing change in the panel.
`sharing::routes(host, ids, deadline)` returns one result per helper core ID
in request order. `Route::Direct` confirms the link and compute permission.
Recheck capacity at admission. Use `sharing::role` and
`sharing::cold_install_note` to describe the saved role and any setup limit.

Resolve the requested command with `readiness::Program::resolve` and the
result of `templates.list`. Use `Request::for_program` for placement and
`Cache::probe` to receive one report per machine as results arrive. Pass
the same `readiness::deadline()` to `Hc::connect_until` for related calls.
The cache keeps only successful login checks in memory for up to five
seconds per core and executable. Set `Request::refresh` for a fresh check
or call `Cache::invalidate` on a failed launch. Check `Report::can_host`
alongside the destination's policy limits and current occupancy.

The destination's hc document `herdr-pool-capacity` holds schema 1, its
permanent core ID, the optional policy and reservations keyed by operation
ID. Aliases only select an hc route. The separate `herdr-pool` document
continues to hold tree leases.

Read with `policy::Snapshot::read`. Save an explicit choice with
`save_policy` on that same snapshot. Passing `None` opts out and preserves
live reservations. A competing writer makes the save fail. Reload and show
the new state before asking for another edit. For `save_reservations`,
`Ok(false)` means re-read and reconsider both policy and occupancy. Never
overwrite an unknown schema or treat an unreadable document as empty.

Create a private `context::JobContext` for each parent job. The original
caller resolves `Repository::capture` before shipping, preserving the key
even without an origin. Keep the parent ID across hops. Use
`next_operation` for each new action and reuse the operation ID for retries
of that action. Carry roots and caller limits by core ID. Recheck current
host approval and destination policy before starting work.

Use `encode` and `decode` for the private job data. Keep it out of terminal
labels and logs. It excludes account state, environment, origins, prompts,
templates and test commands. Treat repository contents and configured setup
commands as code entrusted to the selected computers. Keep credentials out
of both. An empty setup command disables installation, including with
`--no-setup`. An absent command selects lockfile detection.

## Job placement

A caller enrolled in sharing considers only participating destinations.
`run --on` and `run --here` keep the requested target. They can select a
machine disabled for automatic placement, but a shared target still needs
the requested tags, current readings, available capacity and the right role.
Codex and Claude need a confirmed login on the selected host. The pool
rechecks that login before launch. A computer lending only compute can
run commands and test lanes without any agent installed.

Each copy from `run --count` gets its own reservation. With `--wait-slot=S`,
selection refreshes occupancy, load and login state within one time budget.
If a later copy fails, `--json` still reports the jobs that started.
`test --each --on studio,mini` needs a lane on both computers. A split test
can run more shards than lanes, keeping each slot until its lane finishes.
The separate `each` command still runs explicit maintenance directly.

A shared terminal carries the host core ID in `herdr-pool.host`, alongside
the parent ID, operation ID and step. Use `JobContext::read` on that host
with the operation ID to load its private `hpjob-<operation>`
document. Its suffix is the full 128-bit ID in lowercase Base32 without
padding, so the document name fits hc’s 32-character limit. The tree lease keeps the operation and parent IDs so cleanup
can distinguish a pending start or install from an abandoned checkout.
An unconfirmed shard fails the suite and keeps its tree for recovery.

## Live pool panel

Run `herdr-pool panel` in a terminal. The panel opens on a computer
hosting a live agent if there is one. Use the arrow keys or `j` and `k`
to select another computer. The selection follows that computer across
refreshes, even if hc changes its name or order.

The table shows live slots, pending starts and effective limits. For
example, `2+1/4` under Jobs means two running, one reserved and one slot
left. CPU is the one-minute load as a percentage of logical cores. Free
RAM is the percentage still available. A high CPU reading can stop a
new check while leaving room for another agent.

Select an agent host to see login status, helpers and work under each
job. Select a helper to see the jobs it serves and where their agents
run. A stale reading or `?` means availability could not be verified.
Use `r` to recheck logins immediately, especially after signing in.

* **Enter** opens details. Scroll with the arrows or Page Up and Page Down.
  Left and Right change the selected computer. **Esc** returns to the list.
* **?** shows shortcuts and recovery commands. **q** exits.
* `herdr-pool panel --once` prints one plain snapshot. A pipe, `TERM=dumb`
  or `HERDR_POOL_PLAIN=1` does the same. `--json` returns the machines and
  their readiness alongside the tasks and their activity. `NO_COLOR=1`
  keeps keyboard controls in a terminal and turns off color.

### Edit one computer

Select a computer and press **e**. The saved settings belong to that
computer and apply to everyone sending it work. **Caller** shows the
limit from this caller's `config.toml`, including any machine override.
**Effective** shows the stricter of the draft and caller limits. Another
caller can have tighter limits. Saving leaves every TOML file alone.

* **Pause new work** stops new starts. Existing work and reservations can
  finish, even if you also lower the slot limit below current use.
* **Host agents** picks programs from `defaults.agents`. Use Space to
  change a selection and Enter to apply it to the draft. A new host also
  lends compute by default. A saved compute opt-out stays in effect.
* **Lend compute** allows installs, checks and direct pool commands.
  Leave it off on a laptop that should host agents in ready trees while
  other computers handle checks. A cold install needs compute on the host.
* **Trusted helpers** controls where this host can send checks. To add
  `mini` for `studio`, turn on lending on `mini`, then edit `studio` and
  select `mini` under **Trusted helpers**. The host needs a direct hc link.

Use the arrows or **j** and **k** to move. Type a number to replace a
limit, then press Enter. Esc cancels an input. Esc from the main form
discards the draft. **r** refreshes live data without changing your draft.

Press **s** to review. First enrollment, new roles and additional trusted
helpers require the same disclosure as setup. Read it, using Page Down if
needed. Type **y** to agree and save. Enter defaults to No. For other
edits, such as a pause, press Enter to save the reviewed changes.

If someone else changes the policy, the panel keeps your draft and shows
the latest saved values. Press **l** on the form to discard your draft
and load them. If a save loses its reply, the panel checks the target
again. When it cannot confirm the result, reconnect, press **r** and
check the saved values before retrying. Quitting during a save cannot
undo a write that reached the target.

## Preparing a helper

For a shared agent with a pool worktree and an approved helper, `run`
starts the agent first. Its own tree still needs to be usable at launch.
An hc worker on the signed-in host can then prepare one helper while the
agent works. The worker needs no connection back to the laptop. It checks
the agent terminal, job and tree lease and stops when the agent exits.
A worker launch failure leaves the agent running. A lost launch reply
never triggers a second worker.

The host checks its outgoing hc routes by core ID and rechecks the helper's
participation, capacity, OS, CPU architecture and tools. Automatic work
requires matching systems and architectures. Use an explicit matrix such
as `herdr-pool test --each --on studio,mini 'make test'` to test different
platforms. That choice still requires an available slot on each machine.

The worker uses the pinned starting snapshot, original repository key,
roots and setup overrides. A local mirror URL stays on the host. A required
input must be a regular file in the snapshot. A root `.env` present on the
caller or host is also treated as required, so an ignored `.env` prevents
helper use. Neither its contents nor any missing file is added to the
snapshot to make a helper eligible.

Use `herdr-pool ls` to see which helper is preparing, waiting or finished.
While waiting for a full helper, the worker holds no slot or checkout.
It stops waiting after ten minutes or on parent exit. Preparation takes
one compute slot through transfer, checkout and setup. Completion or a
confirmed stop returns the slot and worktree. If the installer outcome
is unknown, the lease stays protected until hc can confirm it ended.

The next operation can reuse the checkout and its successful setup mark.
Changing the lockfile or configured setup inputs invalidates the mark.
`--fresh` discards cached dependencies and `--no-setup` skips installation
on both hops. Idle agents hold no helper slots. A prepared tree can be
reused or reclaimed at any time.

## Running a check

Start the agent as usual, for example `herdr-pool run codex` or
`herdr-pool run claude "Check the parser"`. In a shared work tree with
approved helpers, supported checks can use a ready helper automatically.
The agent stays on its signed-in computer and asks for its usual approvals.
This also works without an initial task. `--raw` leaves the task text alone.

The pool adds a private directory to the agent terminal's PATH for tools
already installed on the host. Job-only Bash and zsh startup files let
the usual startup files run once. When a profile prepends a folder such
as `~/.cargo/bin` and keeps the job directory, the hook puts the job
directory first again. A native run still uses the executable the profile
selected, including its symlink name. No profile is edited.

The hooks use `BASH_ENV` and `ZDOTDIR` only when those settings are absent
or point to supported absolute paths outside the tree. The shell reads
existing startup files on the host. Expressions and relative paths are
left alone. Aliases, functions, explicit paths, a replaced PATH or a
different shell such as `sh` can keep a check local. A saved environment
loaded after startup can also change precedence.

Run `herdr-pool doctor --checks` in the agent's shell to see the first
executable for each installed check tool. Use `command -v cargo` to check
for shell functions and aliases too. Use `herdr-pool ls --all` for actual
execution and placement reasons. An empty history proves neither a helper
start nor idle capacity.

Automatic routing accepts only the following noninteractive forms.

| Tool | Accepted forms |
| --- | --- |
| Cargo | `test`, `check`, `clippy` or `build`, optionally with the flags below |
| Go | `test`, `vet` or `build`, optionally with `.` or `./...` |
| pytest | `pytest` with optional `-q`, `-v`, `-x`, `--quiet` or `--verbose` |
| Make | `make` with one of `test`, `check`, `lint`, `typecheck` or `build` |
| npm, pnpm, Yarn, Bun | `test` or `run` followed by `test`, `lint`, `typecheck`, `type-check` or `build`. pnpm, Yarn and Bun also accept the lint and type-check names directly. |
| TypeScript, Ruff | `tsc --noEmit`, `ruff check` or `ruff check .` |

Cargo accepts `-q`, `--quiet`, `--locked`, `--offline`, `--frozen`,
`--workspace`, `--all-features`, `--no-default-features`, `--all-targets`,
`--lib`, `--tests` and `--release`. Builds require declared outputs.
Repository rules can narrow this list. Other arguments, nested repositories
and commands outside the tree use the native tool. So do checks with a
different home directory. A recognized execution override such as
`RUSTFLAGS` for Cargo or `NODE_OPTIONS` for npm keeps that check local.
The activity reason identifies an environment override without recording
its value. Cache settings such as `NODE_DISABLE_COMPILE_CACHE`,
`npm_config_cache` and `YARN_CACHE_FOLDER` allow routing and stay on the
host. If a check depends on a custom variable or service, use
`local_commands` or `local_only`.

Automatic checks use the same path as `herdr-pool exec`. For an explicitly
approved check with additional arguments, from a package directory run

```sh
herdr-pool exec -- cargo test -- "parser handles spaces" </dev/null
```

The check sees that directory and the latest Git snapshot, including
uncommitted edits and new files. Only checks with `/dev/null` as standard
input can use a helper. A terminal, pipe or input file keeps the command
in the current environment. Interactive work needs the agent's own terminal.

A routed check reserves a compute slot on a compatible, ready helper or,
if none is ready, on the agent host. A helper needs Git, Python 3 and
the project's tools on its login PATH. It needs no agent login. The
supervisor passes the command its exact arguments and only the helper's
HOME and PATH. Choose commands you trust on that computer. Keep checks
that need private inputs, a particular environment or local state on
the host with the [repository rules](#repository-rules).

If the sandbox denies starting hc before any request can leave, the
wrapper runs the already permitted command once in the same sandbox.
It keeps the original arguments, working directory, environment, streams
and exit status. This exceptional run is outside pool capacity accounting.
The agent's tree holds a best-effort [fallback report](#following-a-job).

If hc starts but the first read of the pool fails, a sandbox refusal
and a lost connection can look identical. The wrapper stops. Only when
it knows the check never started does it show a direct command with the
original executable path. Use that command only with the usual approval.
A denial, timeout, lost reply or failed check never triggers a second
execution. Keep an uncertain launch for reconciliation. Setup, helper
programs, native execution and nested pool calls use no pool startup hooks
or wrapper paths.

The preparation worker holds no slot while it watches for terminal exit
and removes the private links. It keeps them through an idle turn.
`rm` and `gc` also remove them if the worker lost its connection.

Preparation can finish long before a check starts. Each operation takes
its own worktree lease before checkout, checks setup inputs in that tree,
and verifies the snapshot and ownership again before launch. A cold
install, missing tool or incompatible platform can keep a check on the
host. A second check can use a separate slot and tree while the first
is still running or collecting results.

When both destinations are busy, a caller with a known command limit can
pass the time available for this invocation in
`HERDR_POOL_COMMAND_TIMEOUT_MS`. Probes, retries and waits share up to
four seconds, with time reserved to report a non-start. Without a known
limit the pool tries once and skips the queue. A full pool returns a
nonzero status and explains that the check never ran.

On the agent host, a local supervisor owns the reserved compute slot.
If the calling pool process disappears, the supervisor stops its own
check group, waits for the child to exit and releases the slot.

Standard output and standard error stream back separately, including
binary data. Failure messages identify the computer on standard error.
The caller receives the command's exit code or signal. A short-lived hc
terminal supervises the command, so the 600-second limit on individual
`machine.exec` requests does not limit the check. Reads use bounded byte
ranges in a private directory under the helper's pool `tmp` directory.
The supervisor stops its own process group on cancellation, agent exit
or 35 seconds without renewal. A lost launch reply never starts a second
copy. If the outcome is unknown, check `herdr-pool ls --all` after
reconnecting. A later admission or `gc` reconciles confirmed exits.
When the caller has disappeared, `gc` also saves a matching terminal's
exit in the host's check history before removing the terminal.

## Returning check results

The helper releases its compute slot on exit. The pool returns edits,
deletions and new source files to the agent tree, even when the check
failed. It leaves the agent's Git index and the laptop checkout alone.
A later `herdr-pool pull <job>` brings the agent's final source changes
back to the laptop as usual.

For example, declare `outputs = ["dist/index.js"]` in
`.herdr-pool.shared.toml` to let the agent use that build file even if Git
ignores `dist/`. The pool uses the list from the start of the check.
Absent products, untouched files from a previous build and other ignored
files stay out of the result. A rebuild that writes the same bytes can
still supply a missing artifact. Ignored products remain outside the
agent's normal Git pull.

Before installing any changes the pool checks the entire transfer,
the original snapshot and the destinations of changed outputs. A check
with nothing to return can finish while the agent keeps editing. When
two checks change files from the same snapshot, the first can install
its edits. The other keeps its result on the helper.

If a transfer breaks, a link is unsafe or the agent has newer edits,
the pool reports the helper and operation ID on standard error. A
passing command then returns status 1 to signal the collection problem.
A failed command keeps its original exit status. The helper keeps the
result through `gc --force --purge` and `repos rm --force`.

Run these commands from a computer connected to the helper.

```sh
herdr-pool results                # list the pending operation IDs
herdr-pool results <operation>    # save a private binary Git patch
```

Recovery prints the patch path beside the pool state and releases the
helper tree. It never runs the check again or applies the patch. A
repeat request finds the saved copy. Inspect the patch with
`git apply --stat <patch>` and test it with `git apply --check <patch>`
in the intended tree. Reconcile conflicting edits before applying.
If the original caller disappeared, run `herdr-pool gc` after reconnecting
to identify abandoned checks. For an unsafe result, inspect the leased
tree on the helper. Only after saving any work you need elsewhere, use
`herdr-pool results <operation> --discard` to release it without a patch.

## Following a job

Give shared jobs a short name you can show on screen. Without `--name`,
shared launches use the agent program name or `job`, adding a number as
needed. This keeps words from the task out of shared terminal labels.

```sh
herdr-pool run --name parser codex "Check the parser"
herdr-pool status
herdr-pool ls --all
herdr-pool wait parser
```

`status` shows live slots against their limits and lists pending reservations
separately. A start moves from reserved to live once. An unknown load or
capacity reading means the pool could not verify available room. A stale
terminal is the last observation on a disconnected machine.

`ls` groups reported checks, preparation and fallbacks under the agent.
Use the address shown on this computer with `hc attach`. The same helper
may have another name on the host. The agent's job name still selects the
agent for `wait`, `diff`, `pull` and `rm`. Use `--all` for earlier activity.

Waiting means no start has been attempted. Dispatching means a start has
been requested. Never started means there is evidence that it did not
run. Unknown means the result of a request is unresolved. Check for a
terminal before trying again. Running and finished identify confirmed
work. A finished operation can include an exit code, signal or outcome.

If a sandbox prevents starting hc or a tool needs a local environment
override, the native run stays on the agent host outside pool limits.
Its reporter can write only in a private directory reserved
in the agent's leased tree. Git ignores its report and local ignore file.
There is no report directory in a user checkout selected with `--here` or
`--cwd`. A missing or unreadable report leaves local activity unknown.
Activity updates are best effort. If the final write fails, an expired
check still marked waiting becomes unknown when read. Inspect the terminal
before deciding whether to try again. If the sandbox
denies a write, that command may be absent from the history or lack a final
result. Its output and exit status still belong to the command. An empty
history cannot establish spare capacity.

### Reporting and reading activity

On the agent host, call `JobContext::next_operation` once per action.
Keep that operation through dispatch, terminal labels and the final
result. Use `activity::Entry::new(&child, kind, state)`, adding `.on(core_id)`
when execution is confirmed, `.because(reason)` and `.outcome(result)` as
applicable. Call `record_with` with a deadline-bound connection to the
host. Reporting is best effort. A failed report never justifies retrying
a command.

For a native fallback without hc, use the same parent and operation IDs
with `Entry::for_ids`, `Kind::Fallback`, `.on(host_id)` and
`.because(Reason::SandboxBlocked)`. Call `record_fallback` with the original
absolute leased tree for running and finished updates. Supply an outcome
on finish. The writer needs neither a shared temp directory nor access
to the host's hc connection.

The host's `hpact-<parent>` document keeps up to 64 operations. It uses
the same Base32 encoding as job documents.
The separate untrusted fallback file holds up to 64 updates by operation
and 32 KiB. Only validated IDs, timings and outcomes are accepted from it.
It cannot change capacity or override a confirmed terminal. The combined
view shows active work and at most 128 earlier results, even if hc retains
older terminals. Removing a job clears its history and reserved files. An
uncertain launch keeps them with the lease.

`status --json` adds `tasks` alongside `machines` and `live_jobs`. The
`ls --json` array adds the same activity to each job. Join by `parent_id`
and `operation_id`, using core IDs for machines. Terminal addresses and
aliases are relative to the reader. A panel worker can use
`activity::read_peer` with a cancellable hc deadline and combine the
readings by core ID with `activity::View::from_readings`. These reads
leave policy and reservations unchanged.

## Shared admission

The shared placement API uses one capacity document per destination, across
repositories and callers. A live pool agent counts even when idle. A manual
agent counts while working. Each command, check or test lane takes one job
slot, including any install it runs. A cold install for an agent takes its
own job slot just for setup. A warm tree needs only the agent slot.

1. Use `capacity::refresh` to reconcile the destination, or
   `capacity::inspect` for a read-only view of a snapshot and terminal list.
   Both return live and pending counts. Use the same probe deadline for
   related reads. An incomplete list or unknown record makes capacity
   unavailable.
2. Pass a `capacity::Request` to `Capacity::score` inside `capacity::rank`.
   Include the caller limits, tags and readiness report for this core.
   Use `Work::Agent` with the full resolved executable or `Work::Compute`
   for other work. Check command-specific tool and platform requirements
   in the same ranking callback. Pinning permits manual-only machines.
   Login, participation, tags and resource checks still apply.
3. Rank by one-minute load per logical CPU, memory pressure and the
   fraction of the effective cap already live or pending. Agent placement
   gives more weight to occupancy. Compute placement gives more weight to
   CPU load. A higher configured weight favors a machine. Ties use core ID
   then alias. Keep `Ranking::excluded` for diagnostics.
4. Call `capacity::reserve` **before shipping**. Use a distinct operation
   for every simultaneous start, including each test lane. A version
   conflict repeats the policy, occupancy and freshness checks. For a
   helper this includes checking the current host's approval. Refresh
   expired readings before trying again. Only a returned `Permit` grants
   capacity.
5. After checkout, call `Permit::setup` with the leased tree and a current
   report. It checks the checksum before reserving extra compute. Use a
   connection with time for the install itself. A labeled hc terminal
   records the outcome. On `SetupFailure::Uncertain`, keep the tree leased.
6. Pass the original labels to `Permit::dispatch` just before
   `terminal.run`. It records the start intent and adds the parent ID,
   operation ID and step. Use `AfterExit::Hold` between shards and
   `AfterExit::Release` for a single command or agent. Record the returned
   address with `started`. If a reply is lost, use `find` to recover the
   matching terminal. An empty result leaves the start uncertain. Never
   repeat that launch.
7. Cancel a held slot with `cancel`. Once dispatched, use `finish` only
   with confirmed evidence of exit or a definite non-start. A held lane
   can then dispatch the next shard or cancel to return the slot.

The next refresh or admission can reclaim an abandoned pre-launch slot
when the reserving process is confirmed gone on its own core. A missing
connection, a reused PID or an old timestamp cannot establish that. After
dispatch, the slot stays occupied until the matching terminal exits, hc
confirms removal of its known address, or the owner confirms the outcome.
Pausing, lowering limits and opting out still allow this cleanup.
