# Reproduce the synthetic demos

## One-login panel

The [panel in the README](../../README.md#run-and-follow-a-task) shows
`parser-codex` running on `studio`. Its ordinary `pytest -q` check runs
on `mini`. The laptop can send work without hosting an agent or taking
checks. The second example hosts the agent on the laptop, where CPU
pressure blocks new compute but the agent's work tree is ready.

From the checkout, use Git, Bash, Python 3.9 or later and Rust 1.85 or
later. Run these commands without signing in to an agent or starting hc.

```sh
cargo build --locked
python3 -I -S docs/demo/panel.py target/debug/herdr-pool
python3 -I -S docs/demo/panel.py target/debug/herdr-pool --host laptop
```

[The driver](panel.py) prints the live panel at 80×24 and 120×36 in
plain text. Use a wide terminal to avoid wrapping. Both views show the
same check. Look under **Work** for the agent and check addresses. Use
the addresses printed in your own session for `hc attach`. These demo
terminals are gone when the script finishes.

The [three-computer fixture](../three-core-test.md) creates private homes,
a Git repo, synthetic logins and a Codex stand-in. It simulates hc and
load readings. The real pool binary runs in a pseudo-terminal. The test
process identifies which computer received the edit, independently of
the panel. The driver releases the check, verifies a passing result, a
parent report and a pull, then cleans up. For both stand-ins, the pause
editor and shell profiles, run `cargo test --locked --test journey`.
For result recovery, run `cargo test --locked --test exec recover_interrupted_artifact_transfer`.

**Signed-in Codex and Claude Code both remain unverified.** These demos
cannot confirm either agent's usual approvals or shell environment.
See the [verification record for each CLI](../live-handoff.md#verification-status).

## Native placement video

The [video](../media/demo.mp4) and stills in [A session](../../README.md#a-session)
show the earlier workflow with sharing off. Two machines can each start
a scripted agent. This recording uses real hc with a synthetic repository,
agents and load readings. It is independent of the one-login panel above.

The release build of herdr-pool and hc place the jobs, ship snapshots,
create work trees, install dependencies, split and run the Vitest suite,
then show the diff and bring the work back with `pull`.

### How the video is staged

- **The machines.** laptop, studio and mini are three hc cores on one Mac, like the integration suite's, each
  with its own home folder and core name. herdr-pool asks a machine for its cores, memory, chip and load with
  `sysctl`; for these, [bin/sysctl](bin/sysctl) answers from [machines/](machines) instead. `hostname` and
  `ioreg` give each its own name and hardware id ([bin](bin)), and [bin/login-shell](bin/login-shell) keeps
  each machine's PATH as [stage.sh](stage.sh) set it, so the real `sysctl` stays out of the way.
- **The repository.** [shop/](shop) is a small TypeScript library made up for the demo. Its vitest suite has
  42 tests and takes about 12 seconds in one go, since its [config](shop/vitest.config.ts) runs files one at
  a time.
- **The agents.** [bin/claude](bin/claude) is a script, started by herdr-pool as it would start Claude Code. It
  reports its status with OSC 7501 as Claude Code does, so hc and `herdr-pool wait` follow it; draws a screen
  modelled on Claude Code's; puts its change from [changes/](changes) in its work tree; runs the real tests
  on it; and ends with a summary. `DEMO_PACE` stretches its pauses (`record.sh` uses 3) so `wait` has
  something to wait for. It never calls a model.
- **The person.** Git commits as Sam Rivera, sam@example.com.

hc, herdr-pool, git, npm and Claude Code's config all live in one folder under `/tmp`: nothing of yours is
read or written, and your own hc sessions don't show.

### Record it again

```sh
brew install vhs          # it also needs ffmpeg; and node, and python3 with Pillow
cargo build --release
sh docs/demo/record.sh
```

[record.sh](record.sh) stages the pool with [stage.sh](stage.sh), with warm work trees on every machine as a
pool in use has. It records [demo.tape](demo.tape) with [VHS](https://github.com/charmbracelet/vhs) into
`target/demo`, encodes `docs/media/demo.mp4` (H.264) and `demo.gif` (12 fps, 960 px wide), crops the tape's
screenshots into `docs/media` with [stills.py](stills.py), and stops the pool. The tape's first lines end
its shell if the demo's environment isn't in place, so a take can never reach your own machines.

### Look around

In a shell you can close afterwards (`env.sh` changes its HOME and PATH):

```sh
w=$(sh docs/demo/stage.sh) && . "$w/env.sh" && cd "$HOME/code/shop"
herdr-pool status
herdr-pool run claude "Add retries to the webhook client"   # or "...prices...": the stories in bin/claude
herdr-pool ls                                               # its ADDRESS is what hc attach takes
sh "$DEMO_KIT/stage.sh" --down "$w"                          # stops it all and deletes the folder
```
