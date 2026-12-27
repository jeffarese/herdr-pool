# Test the laptop workflow

The test starts three isolated homes named `laptop`, `studio` and `mini`.
Each has its own PATH, Git configuration, load readings and core identity.
Only one home has the stand-in agents and their synthetic sign-in. The
helper has Git, Python and check tools. It has no agents or pool binary.

## Run it

Use Python 3.9 or newer, Bash, Git and a Rust build of the pool. The
fixture uses the Python standard library. The normal Cargo test runs the
debug binary with simulated hc.

```sh
cargo test --locked --test journey
cargo build --release --locked
sh tests/integration.sh --fixture
```

For one case, pass `--case laptop`, `studio`, `edges`, `matrix` or `timing`
to the driver. For example, to check saturation and the panel editor in
release mode, run

```sh
python3 -I -S tests/journey/run.py target/release/herdr-pool --case edges
```

On a machine where scratch hc sessions can start, use the normal integration
entry point. It runs the same driver against three local hc sessions before
the existing command, shard and tree checks.

```sh
sh tests/integration.sh
```

The driver creates a private home and session name for each core. Local
`--via` links install the destination's environment, including its own
config and state paths. The laptop calls its helper `mini`. The agent host
calls the same core `workhorse`. The driver verifies each direct link and
matches the live core ID at both ends. It stops the callers before the
destination so a reconnect cannot restart a helper during cleanup.

## What counts as evidence

- **Laptop and studio.** Each case runs `init --share` once. The laptop
  case prepares the tree first, then reports a load of 12.8 on eight CPUs
  with 65% free RAM. Separate parent terminals start Codex and Claude in
  turn without a placement flag. The test checks the task footer and reply delivered
  to the parent through hc.
- **Execution.** A stand-in edits a Python parser and invokes `pytest -q`.
  The scratch tool starts a Python unit test against that edit. The driver
  holds the process at a barrier and compares its private core marker and
  source contents with the running operation in `status` and the live panel.
  The first edit fails. The next one passes. The test verifies both exit
  codes, stderr, the released slot, and a single preparation across the two
  agents. It checks `wait`, `diff`, protection from `gc` and `rm`, the
  collected branch and the unchanged original worktree.
- **Participation and capacity.** The driver uses a PTY to pause the helper
  and reopen its settings. The existing check finishes there. The next
  unpinned task and ordinary check run on the host. A separate test fills the
  two one-job slots, checks that a third command never starts and cancels
  only the held check. Removing the sign-in blocks both agent starts.
- **Helper runtime.** The driver replaces the helper's Python with a failing
  executable after a successful warm-up. The panel must name Python 3. One
  check runs on the host, a second cannot start while that slot is occupied,
  and the helper's Git mirror must contain no copy of the new edit.
- **Program names.** The fixture compares the names probed on an unconfigured
  panel with the full list of programs it launches. It also launches a
  configured agent and an hc template that selects Claude. A stand-in verifies
  the resulting argv, task and labels. These checks use no agent accounts.
- **Privacy and cleanup.** Actor messages, command output, scratch files
  and unpacked Git objects are checked for random login and profile markers.
  Simulated hc also checks RPCs, decoded transfers and every reservation
  update. Before deleting the scratch homes the test checks that there are
  no live terminals, reservations, leased trees or job wrapper directories.

The simulated transport runs real terminal processes, Git commands, installs,
checks and panel keystrokes. It supplies the hc registry, documents and
routing in memory. Only this mode injects a disconnected laptop, an
unreachable helper and a stalled RPC. It records peak per-core reservations
and reaps the terminal processes it started.

## Read the timing output

Placement measures an unpinned `run -- true` outside the repository with
three eligible computers. Cold means no cached remote login paths. Warm
means both paths were populated with `refresh`. Load probes should still
run. A warm command should need no login shell startups, agent login calls
or version checks. The stalled comparison holds one peer's readiness reply
and permits up to three extra seconds. Panel timing measures the first
loading frame and the time from quit through terminal restoration. The
stalled case also opens help while the peer is blocked.

## Limits observed on macOS

In the simulated three-core run, both a clean Bash login and a scratch
profile with `export PATH="$HOME/.cargo/bin:$PATH"` sent `cargo test --locked`
to the helper. The check process reports its core independently. A forced
native invocation must use the profile's `cargo` symlink to a multicall tool.
`cargo test --locked --test wrappers` also checks Bash and, when installed,
zsh with `-c` and `-lc`, including a saved PATH from interactive zsh. A
shadowed command in `sh` stays local.

The [scratch startup probe](handoff-probe.md) reported
`Operation not permitted` before hc created a socket in the macOS sandbox.
That run could not verify the full three-core path. Linux and WSL CI
include the real-core path. macOS CI runs the simulated case. Separate
[signed-in trials](live-handoff.md#verification-status) verified automatic
handoff on two Macs with Codex and Claude. The three-core interactive
case and delivery to a parent still need live verification.
