"""Print two views of one running check using the three-core test fixture."""
import argparse
from pathlib import Path
import sys

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tests" / "journey"))
from run import AGENTS, Task, cluster, one, rows, setup_workflow


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--host", choices=("laptop", "studio"), default="studio")
    args = parser.parse_args()
    with cluster(args.binary.resolve(strict=True), None, args.host, AGENTS) as pool:
        setup_workflow(pool)
        task = Task(pool, "codex")
        check = task.check("demo")
        active = one(task.activity(), kind="check", state="running", execution_id=pool.ids[check.node])
        for width, height in ((80, 24), (120, 36)):
            with pool.screen(width, height) as term:
                term.until("Live", timeout=8)
                term.until("check on " + active["address"])
                # Drain the final frame before reading it, while pytest is held.
                term.quit()
                pool.private(term.data)
                frame = rows(term)
                assert task.job in frame and frame.count(active["address"]) == 1
                print(f"\nSynthetic panel · {width}×{height} · simulated hc · Codex stand-in · pytest -q\n")
                print(frame.rstrip(), flush=True)
        task.result("demo", check)
        task.finish()


if __name__ == "__main__":
    main()
