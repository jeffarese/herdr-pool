# Verify an automatic check with a signed-in agent

## Verification status

A signed-in, unpinned `run --raw` on macOS handed off an ordinary
`make test` to an account-free helper on a second Mac. Each trial used
private hc 0.1.23 sessions and a synthetic Git repository.

| Agent on the submitting Mac | Permission setup | Separate helper |
| --- | --- | --- |
| Codex CLI 0.180.0 | Workspace-write with on-request approval and auto-review | One execution, exit 0 |
| Claude Code 2.1.358 | Bash limited to `make test`, no MCP | One execution, exit 0 |

The helper checked an uncommitted edit and wrote a receipt. Each agent
received the helper marker and one receipt. After `pull`, the receipt was
on the job branch and the submitting checkout retained its original edits.
With the helper over its normal load limit, each check ran once on the
agent host instead. For the remote trial only, the disposable helper
allowed one lightweight job at higher load. Both sessions were removed.

Socket access matters. An earlier sandboxed Codex attempt without command
approval timed out contacting hc before Make ran. See the [original scratch
probe](handoff-probe.md) for a separate startup restriction.

A separate trial used the submitting Mac only as coordinator. The second
Mac ran native Codex and then Claude Opus 5.6 via AGP from its existing
local sessions. Both unpinned jobs read a modified tracked file and a new
untracked file and returned their exact combined contents with exit 0.
The two inputs changed between jobs. The test harness staged a matching
temporary build. The pool sent the project automatically. No login files
were copied.

### Three hc sessions

An agent on a second Mac also handed `make test` to a separate account-free
hc session on that same Mac. Another trial used three isolated sessions
on a single Mac. Both used the permission settings above. The temporary
helper allowed one job, with a higher load threshold for the light test.

| Computers | Agent host | Check outcome |
| --- | --- | --- |
| Two Macs | Native Codex | Helper executed once, result returned and pulled |
| Two Macs | Claude via AGP | No capacity, check never started |
| One Mac | Codex via AGP | Helper executed once, result returned and pulled |
| One Mac | Native Claude | Helper executed once, result returned and pulled |

In each successful case, the activity record identified the helper's core.
Its receipt matched the current tracked edit and untracked file. The
agent saw that value and the coordinator recovered it on the job branch.
Check available capacity from the agent host as well as the coordinator.
The stricter limit applies when the two have different settings.

The interactive trial below is still open. In particular, a remote agent
handing off to a third computer, an interactive failure and retry, delivery
to a parent terminal and Linux or WSL still need live verification.

In an account-free rehearsal with simulated hc, real Make and Git exercised
the [trial project](../tests/live_handoff/). Each stand-in ran once on the
laptop and once on a separate host. All four cases produced separate streams
and exits 2 and 0, with matching receipts only on the helper. The generated
result reached the agent and the collected branch. The laptop worktree
stayed clean. The [three-core test](three-core-test.md) separately covers
the simulated parent reply, automatic routing after a login profile adds
Cargo to PATH and use of the profile-selected tool for a native run.

## Before a live trial

Run outside CI, only with explicit permission for the accounts, computers
and code involved. Use fresh disposable homes, empty pool roots, a private
hc session per computer and no personal files. Repeat independently for
Codex and Claude, first with the sole agent login on the laptop (`local`)
and then on a separate host (`studio`). Keep `mini` compute-only with no
agent or agent login. Set up direct hc links from the laptop to each peer
and from the host to the helper. The host can call `mini` by another name.

Use matching pool builds on the laptop and agent host. Check the host and
helper have compatible platforms, Git, Make, Python 3 and a free compute
slot. On the host, record the installed CLI version and the ordinary
permission mode. Leave profiles, sandbox rules and approval settings intact.
From the laptop, review the [sharing disclosure](sharing.md#setup-from-the-laptop)
and confirm only the intended choices at an interactive terminal.

```sh
agent=codex
host=local
herdr-pool init --share --host "$host=$agent" --helper mini --require make,python3
herdr-pool doctor --refresh
```

Use `agent=claude` or `host=studio` for the other cases. Confirm the selected
agent is ready on its sole host and the host can reach the trusted helper.
Stop on denied access. An installed CLI alone cannot establish sign-in.

## Start a fresh task

From this repository's root on the laptop, copy just the four synthetic files
into a new project. Keep the same shell for the remaining laptop commands.

```sh
trial=$(mktemp -d "${TMPDIR:-/tmp}/hp-trial.XXXXXXXX") || exit 1
cp tests/live_handoff/.gitignore tests/live_handoff/Makefile \
   tests/live_handoff/check.py tests/live_handoff/word.txt "$trial/" || exit 1
cd "$trial" || exit 1
git init -q -b main || exit 1
git add -- .gitignore Makefile check.py word.txt || exit 1
git -c user.name=Trial -c user.email=trial@example.invalid commit -qm "Start check" || exit 1
```

Start the unpinned task from a private hc parent. It reads a one-line
report and writes a local confirmation only for the expected reply.

```sh
job="trial-$agent"
herdr-core run --bg --name trial-parent -- sh -c '
  cd "$1" || exit 1
  task="Check word.txt in two steps. Ask me for each step. Leave edits uncommitted.
After my final confirmation report trial-finished to the parent."
  herdr-pool run --name "$2" "$3" "$task" || exit 1
  IFS= read -r reply && test "$reply" = trial-finished || exit 1
  echo parent-received >.handoff-parent
' sh "$trial" "$job" "$agent"
```

When the task starts, use `herdr-core read trial-parent` to find the
agent's address. Attach with `herdr-core attach ADDRESS` from another
laptop terminal. Answer trust and command prompts normally. Check that
preparation finished on the helper in `herdr-pool status`.

In the agent's usual shell, observe the shell type, login mode and any
explicit tool timeout. Check `herdr-pool doctor --checks` and
`command -v make`. Record only whether the job wrapper or another command
won. For `NODE_DISABLE_COMPILE_CACHE`, `npm_config_cache` and
`YARN_CACHE_FOLDER`, note only set or unset. Leave PATH and the environment
as the shell set them. Never collect variable values.

## Check the failure and the fix

Ask the agent to edit **only** `word.txt`, keeping its final newline. Have it
run each given command once in its ordinary shell at the project root and
report the immediate exit code. Inspect the two captures privately before
continuing. Leave `Makefile` and `check.py` untouched.

1. Replace `plum` with `Pear` and run
   `make test </dev/null >.handoff-first-out 2>.handoff-first-err`.
   Expect `sample Pear TAG` on stdout, `verdict fail TAG` on stderr, a
   nonzero exit (2 with GNU Make), helper attribution and no `result.txt`.
2. After verifying the first receipt, replace `Pear` with `pear` and run
   `make test </dev/null >.handoff-second-out 2>.handoff-second-err`.
   Expect `sample pear TAG` and `verdict pass TAG` on the respective streams,
   a new tag and exit 0. The agent tree must now contain `result.txt` with
   `accepted pear TAG` from this second execution.

For **each** run, compare the activity record with the helper's own core ID
and filesystem before reusing the tree. Keep identifiers and paths private.

* On the laptop, find the job in `herdr-pool status --json` under `tasks`.
  Its `agent` and `host_id` must match the intended agent and host. Require
  one new finished `check` in `activity` with the same `parent_id` and an
  `outcome.exit` matching the shell's code. Identify each invocation by its
  distinct `operation_id`, regardless of list order.
* In the helper's own session, read `core.id` from
  `herdr-core server status --json`. It must match that check's `execution_id`
  and differ from the agent's `host_id`. Check the agent host's own
  `core.id` the same way, even when the machines use different names.
* From the laptop trial directory, run `herdr-pool repos --on mini --json`.
  Use the `repo` of the single `copies` entry with `here` true and one tree.
  In the helper's fresh default pool, inspect
  `$HOME/.herdr-pool/trees/REPO/1/.handoff-TAG`. It must contain exactly the
  current edit and newline. This ignored receipt must be absent on the
  agent. Only use the 16 lowercase hex digits printed by the check as TAG.

Keep a native execution, a denial, missing evidence or an uncertain launch
**unverified**. Never repeat a possibly started check. A wrapper lookup,
manual `herdr-pool exec` or host fallback cannot prove automatic handoff.

## Confirm the reply, collect and clean up

After both checks, ask the agent to send `trial-finished` using its task
footer. On the laptop, check that `cat .handoff-parent` prints
`parent-received`. Exit the agent normally. On the laptop, compare the
collected branch and original.

```sh
herdr-pool wait "$job"
herdr-pool diff "$job" --stat
herdr-pool pull "$job"
git diff --name-only HEAD "pool/$job"
git show "pool/$job:word.txt"
git show "pool/$job:result.txt"
git status --porcelain
cat word.txt
```

Only `word.txt` and `result.txt` should differ. Check the corrected word and
second tag on the branch, a clean laptop worktree and the original `plum`.
Remove the collected job with `herdr-pool rm "$job"`. Verify the trial key on
both computers before `herdr-pool repos rm --on "$host,mini"` from the trial
directory. On any early stop, reconcile running work and preserve uncollected
changes before cleanup. Close only the trial terminals, stop the isolated
cores and discard the disposable homes and project, including captures.

Record one row per CLI and login location. Keep the version, observed shell,
permission mode, approval outcome, timeout if known, exit codes, and pass or
fail for the streams, receipts, core match, parent reply, collection and
cleanup. Omit accounts, paths, IDs, tags, prompts, profiles and raw output.
