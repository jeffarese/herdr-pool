# Can an agent shell dispatch a check?

## Real hc regression check

Run this optional check on a machine with herdr-core, Git, Make, and
Python 3 on PATH. It creates two local hc sessions with separate homes,
links them through a local pipe and runs a stand-in agent with a
noninteractive shell command. No account or SSH connection is needed.

```sh
cargo build --locked
python3 -I -S tests/isolated_cores.py target/debug/herdr-pool
```

The check requires the helper to see the current edits, return one receipt
and preserve the caller's checkout during pull. It also exercises the
32-character document name limit enforced by hc. The test stops the
private sessions and removes the fixture on exit.

## What we observed in the original sandbox

On macOS arm64, Codex CLI 0.180.0, Claude Code 2.1.358 and hc 0.1.23
answered `--version` with empty homes. Account access was unavailable.
**Automatic handoff is unverified for both agents.** The following measurements
come from real shells and Git in the development sandbox, with a stand-in check
and no agent session.

| Shell (each of sh, bash, zsh) | Unique check | First Git on PATH | hc on PATH | External Git metadata | Execution |
| --- | --- | --- | --- | --- | --- |
| `-c` | job wrapper | fixture | fixture | snapshot and ref succeeded | local host |
| `-lc` | job wrapper | system | fixture | snapshot and ref succeeded | local host |
| `-lic` | job wrapper | system | fixture | snapshot and ref succeeded | local host |

All nine checks saw the host marker. Login startup put system directories
ahead of the job directory, even with no user profiles. A unique wrapper alone
would have missed the collision. The disposable mirror was outside the tree
but inside writable temporary storage. A restricted agent may have only read
access to its real mirror.

The scratch hc core reported `Operation not permitted` during startup. No
socket appeared and cleanup found no running core. Terminal execution,
access from the agent to a running core and execution on a helper remain
unverified. A startup failure tells us nothing about an individual command's
permission or whether a request reached a running core.

## Reproduce without accounts

Use Python 3, Git, and an installed shell. Put `herdr-core` on PATH for the
second command. The probe uses an empty environment apart from fixture
settings, a private home, a bare mirror and a detached worktree. It invokes
agent binaries only for versions. Only the second command starts a core.

```sh
python3 -I tests/handoff_probe.py --shell bash
python3 -I tests/handoff_probe.py --shell bash --hc
```

Repeat with `sh` or `zsh` where installed. Each run removes its own fixture.
The hc variant repeats the same checks in scratch terminals, compares the
observed core ID with the one recorded outside the terminal and stops that
session on exit. Use it only where starting a local core is allowed.

- `lookup` records which stand-in actually ran. `git_path` and `hc_path` show
  resolution in the shell's inherited PATH. The metadata and core checks
  use the known fixture binaries separately.
- `git=read` means the external index was readable but the snapshot did not
  complete. `snapshot` also required a fresh blob, tree, commit, and creation
  and deletion of a private ref with a scratch index. The real index stays intact.
- `core=match` identifies the scratch host. `unavailable` and `mismatch` are
  inconclusive for routing. The fixture has no helper.

A separate stand-in for hc exercised matching and mismatched core IDs and
cleanup after startup failure. Simulated Git failures distinguished a blocked
ref write from an unreadable index. Neither simulation proves a live handoff.

## Command path for shared jobs

Use a private per-job directory of wrappers on the signed-in host, prepended
to the host's resolved PATH only for the agent's hc terminal. Keep the existing
agent argv, template delivery and approval UI. Check actual precedence in
the target shell, including login startup. Job-only Bash and zsh startup
files handle ordinary PATH additions. A shadowed wrapper leaves the native
command in control. Use `herdr-pool doctor --checks` in the agent's shell.

1. Require setup consent for the specific trusted helpers, command forms,
   code, edits and outputs that can travel. A repository can narrow the
   selection. It cannot grant permission. The agent must still approve the
   original command under its usual rules.
2. Delegate only recognized noninteractive invocations within the job tree
   whose arguments, environment and access restrictions can be preserved.
   Keep other commands native, including when a local prerequisite such as
   mirror access is missing. Keep the agent, credentials and profiles on the host.
   Strip the wrapper directory from setup, nested calls, helper execution
   and the original program's PATH.
3. If the sandbox prevents opening hc **before any request** for an allowed
   command, run the original once in the same sandbox with its original
   cwd, streams and arguments. Report this local execution outside the
   reservation limit. A denied command stays denied. If hc starts but pool
   discovery fails, the wrapper stops. Only a confirmed non-start can
   offer the direct executable under normal approval. An unknown start
   needs reconciliation.
   Never replay a possibly started command or a failed check.
4. Remove wrappers and context on job exit, removal and garbage collection.
   Avoid global shell edits, permission changes and background brokers.
   Any future agent-specific tool needs separate explicit consent, the same
   scope and approval checks, and a lifetime bounded by the job.

### Checking the integrated path

Run `cargo test --locked --test wrappers` for the integrated fixture.
It uses real Git, login-shell lookup, worktrees, check subprocesses and
activity files with stand-ins for hc, agents and project tools. A plain
`run codex` starts with no prompt. The login shell checks every wrapped
name and uses the profile's Make for a native command. The Cargo stand-in
sees the latest edit on the helper, including when a Bash or zsh profile
prepends `~/.cargo/bin`. Where Make is installed, a real `make test`
recipe also verifies the helper's home and that edit in a non-login shell.
Further cases cover the laptop hosting the agent, Claude trust, template
prompts, rejection, a sandbox blocking hc before any request, uncertain
launch, a full pool and cleanup.

These tests exercise [automatic routing](sharing.md#running-a-check)
without an account. They leave the signed-in trial below outstanding.

### Time budget

Use a reliable per-invocation deadline supplied by the agent tool when
available. Charge probing, retries and waiting to one monotonic budget and
leave time to report a non-start before the deadline. The stand-ins had no
agent deadline. Both real CLI limits remain unverified. **Skip queueing when
the deadline is unknown.** A shell tool's output yield interval, the probe's
10-second subprocess guard, hc
`run --timeout` (a check-in that leaves the terminal running) and the
600-second `machine.exec` ceiling are all different from the agent's limit.
Record any explicit tool timeout privately as a duration only. Do not infer
it from a CLI version, a configured maximum or a successful short command.

## Remaining signed-in trial

Use a disposable test account on an authorized host with only one normal
agent login, no personal files, and permission to start an isolated hc core.
Use a new fixture for each CLI. Place the mirror outside the agent's
workspace and writable temp roots so the trial exercises the real Git
permissions. From the checkout in a fresh shell on that host, prepare the
fixture and start its core.

```sh
trial="$HOME/hp-trial-$$"
python3 -I tests/handoff_probe.py --prepare "$trial" || exit 1
cd "$trial/tree" || exit 1
unset HC_TERMINAL_ID HC_TERMINAL_SOCKET
export PATH="$trial/job:$trial/bin:$PATH" HC_SESSION=p
export XDG_CONFIG_HOME="$trial/c" XDG_STATE_HOME="$trial"
trap '"$trial/bin/hc" server stop >/dev/null' EXIT
"$trial/bin/hc" server start >/dev/null || exit 1
"$trial/bin/hc" server status --json |
  python3 -I -c 'import json, sys; print(json.load(sys.stdin)["core"]["id"], end="")' > ../core-id || exit 1
```

1. Start `codex --no-daemon` or `claude` interactively with normal permissions.
   Ask for `hp-fixture-check`, then the same command in the usual login
   shell (for example `bash -lc hp-fixture-check`). Retain the normal trust
   and approval prompts. Stop on denial. Record only the shell, approval
   outcome, effective timeout if exposed and the probe's categorical line.
2. Exit the CLI. Repeat via `hc run --bg --name trial -- codex --no-daemon`
   or `hc run --bg --name trial -- claude` and `hc attach trial`. Exit the
   agent and the fresh shell to stop the core. Discard the disposable test
   directory. Keep no account output, paths, terminal captures or profiles.
3. Use a fresh project for the [signed-in handoff trial](live-handoff.md)
   with each CLI. This probe tests shell permissions on a single host.
   The integrated trial checks the helper's own core ID and an ignored
   receipt in its worktree, then verifies the parent reply and collected files.
