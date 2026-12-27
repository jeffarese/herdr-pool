"""Disposable project check for docs/live-handoff.md. No hc or login access."""
from pathlib import Path
import secrets
import sys


word = Path("word.txt").read_bytes()
if word not in (b"Pear\n", b"pear\n"):
    sys.exit("Missing trial edit")

# Each run leaves evidence in this worktree only. Neither Git snapshots
# nor result collection should carry this ignored file to another core.
receipt = secrets.token_hex(8)
with Path(".handoff-" + receipt).open("xb") as file:
    file.write(word)

passed = word == b"pear\n"
if passed:
    # This file should travel back to the agent, then to the laptop branch.
    # Exclusive creation also catches an unexpected repeat in the same tree.
    with Path("result.txt").open("x", encoding="ascii") as result:
        print("accepted pear", receipt, file=result)
print("sample", word.decode("ascii").strip(), receipt, flush=True)
print("verdict", "pass" if passed else "fail", receipt, file=sys.stderr, flush=True)
sys.exit(0 if passed else 1)
