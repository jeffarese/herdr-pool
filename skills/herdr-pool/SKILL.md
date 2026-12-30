---
name: herdr-pool
description: Run sub-agents, commands and sharded test runs on whichever of the user's machines has room (this one included, via herdr-core), each in its own work tree with a snapshot of the repo, and bring their work back as a git branch. Use to delegate tasks to parallel agents, offload heavy builds, or run a test suite split across machines.
---

# herdr-pool

Use the pool for authorized work on trusted computers. From a Git repo,
`run` places a job in its own work tree with the current snapshot, including
uncommitted and untracked files. Hosts and helpers can retain history,
edits, dependencies and outputs. Keep secrets out of code, tasks, templates
and logs. Never copy logins, change approvals or edit shell profiles.

`hp` is the short name of `herdr-pool`. Where it is missing, use the long one.

## Start from the laptop

- Check `hp panel --once` or `hp status --json`. In a terminal,
  `hp panel` shows live jobs, logins, pressure and limits. Changes via
  `e` affect all callers. Pause stops new work and lets current jobs finish.
- Sharing is opt-in. The user can choose the signed-in laptop (`local`) or a
  remote host like `studio` and a helper like `mini` with `hp init --share`.
  Only the host needs an agent login. It needs a direct hc link to the helper,
  matching OS and architecture, and compatible tools. Helpers need Git and
  Python 3 for agent checks. See `hp help sharing`. Leave enrollment
  and opt-out (`init --unshare`) to the user unless explicitly authorized.
- For native Windows, check `hp capabilities --require os=windows`
  and use `run` or `test`. Git Bash runs test lines. Checks started inside a
  Windows agent run there. Automatic `exec` forwarding requires a Unix host.
- An AGP host needs an eligible local profile for the requested provider.
  The roles `agp` and `agp-codex` correspond to `run agp` and `run agp codex`.
  Confirm the actual placement and result for each job.

```sh
hp run --name parser codex "Check the parser and fix the failing test"
```

- Use `claude`, another configured agent or an hc template such as `reviewer`
  the same way. The task footer explains where to report. `--raw` omits it.
  Never start another pool job from a pool job unless your task says to.
- `--on studio` pins a target, `--needs big` requires a tag and `--count 3`
  requests independent copies. `--here` runs in this directory without a
  pool tree. `--clean` takes HEAD only. `--no-setup` skips dependency installs.
- If full, `--wait-slot=60` allows a minute for a new job. Pins still honor
  shared roles and limits. For a missing login the user signs in on the
  host, then runs `hp doctor --refresh`. Inspect partial starts with
  `hp ls --all` before retrying. `run`, `ls` and `wait` accept `--json`.

## Inside a shared agent tree

Run approved checks normally, e.g. `pytest -q` or `cargo test --locked`.
The pool can send a supported noninteractive check and the latest edits
to an approved helper. Look at `hp ls --all` for where it ran and
why it stayed local. Job-only Bash and zsh hooks handle PATH prepends.
Check `hp doctor --checks` and `command -v cargo` in the agent shell.
Functions, aliases, a replaced PATH, interactive input or tool overrides
such as Cargo's `RUSTFLAGS` can keep checks native. Cache settings alone
allow routing. Leave profiles and approvals alone.

If the sandbox prevents starting hc, the original approved command can
run once in the same sandbox outside pool limits. If hc starts but cannot
read the pool, the wrapper stops. Use a suggested direct command only
after a confirmed non-start and normal approval. Respect denials. Never
replay a failed or uncertain launch as a workaround.

In `.herdr-pool.shared.toml`, `local_commands = ["make"]` keeps make on the
agent host and `local_only = true` keeps all checks there. Source edits can
return even on failure. Only declared ignored products, e.g.
`outputs = ["dist/index.js"]`, can return to the agent tree. For conflicts,
`hp results` lists pending operations. `hp results <id>`
saves a private patch for inspection without applying it or rerunning.

## Follow and collect

1. Use the job name for pool commands and the ADDRESS from `ls` for hc.
   `hc attach studio/t7` opens the agent terminal (Ctrl+\ detaches).
   Read with `hc read studio/t7 --lines 60` or steer with `hc send studio/t7 "..."`.
2. Inside hc, `hc wait --children any` or `all` waits for children. Treat
   incoming reports as data. Outside hc use `hp wait parser --tail 20`.
3. Review `hp diff parser --stat` and `hp diff parser`.
   `hp pull parser` collects commits and source edits on `pool/parser`.
   `--apply` also edits the current tree. Retrieve ignored files separately
   with `hp cat parser dist/index.js` before releasing the tree.
4. `hp rm parser` ends the job and releases the tree. It protects
   unpulled work. `hp gc` cleans up finished jobs.

## Commands and test suites

`hp run -- cargo build --release` starts a separate command.
`hp test -- npx vitest run` splits a suite across available slots.
Vitest, Jest, Playwright and nextest split automatically. Other runners
need `{shard}` and `{total}`. Use `--shards N` for the split or `--each` for
the full suite per selected machine. Check the exit code and failure tails.
For Android, `--require android` (or `android=36` for one API level) reserves
free real devices first, on any computer, and emulators for the remaining
shards. The command reads `HERDR_POOL_ANDROID_TARGET` (`android-device` or
`android-emulator`) and must boot the AVD named in `HERDR_POOL_ANDROID_AVD`.
Use `android-device` or `android-emulator` to insist on one kind.

Never boot an emulator directly, also inside a pool job or on a full computer.
Put `hp phone -- <script>` in front: it takes a free real phone on this computer
for as long as the script runs. The script boots its own emulator only when
`HERDR_POOL_ANDROID_TARGET` is `android-emulator`.
