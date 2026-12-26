# Participation and job settings

Sharing requires a one-time choice in setup or the panel. Reading a pool
doesn't enroll a computer. A missing policy keeps the existing launch
behavior. A saved policy starts with no hosted agents, no compute lending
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
hc, Git and the tools for its checks. It needs no agent, template or Git
author identity.

For example, to coordinate from the laptop, host Codex and Claude on
`studio` and let them use `mini` for checks that require Cargo, run

```sh
herdr-pool init --share --host studio=codex,claude --helper mini --require cargo --yes
herdr-pool doctor
```

In a script, omit `--yes` to validate and preview. A pending change exits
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
to fill the gap. `outputs` names exact build files to return, relative to
the repository root. Check for unsafe links again when collecting files.
Rules cannot enable machines or authorize commands. Unknown rules and
unsafe paths are errors. Never delegate on the strength of a parse failure.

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
with the operation ID to load its private `herdr-pool-job-<operation>`
document. The tree lease keeps the operation and parent IDs so cleanup
can distinguish a pending start or install from an abandoned checkout.
An unconfirmed shard fails the suite and keeps its tree for recovery.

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
