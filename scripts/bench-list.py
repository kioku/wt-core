"""Measure JSON listing on temporary checkouts with a shared commit.

Run python3 scripts/bench-list.py target/release/wt-core [1 32 128 512].
Each size gets one warm-up and five samples. No existing checkout is used.
"""
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import time


def measure(binary, count):
    if count < 1:
        raise ValueError("count includes the main checkout")
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory).resolve()
        repo = root / "repo"
        repo.mkdir()
        env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        env.update(HOME=str(root), XDG_CONFIG_HOME=str(root), GIT_CONFIG_NOSYSTEM="1",
                   GIT_TERMINAL_PROMPT="0")

        def run(*args):
            return subprocess.check_output(args, cwd=repo, env=env, stdin=subprocess.DEVNULL)

        run("git", "init", "-q", "-b", "main")
        run("git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
            "commit", "-qm", "initial", "--allow-empty")
        for i in range(1, count):
            run("git", "worktree", "add", "-q", "-b", f"topic-{i}", str(root / f"tree-{i}"))
        for options in [[], ["--stats"]]:
            times = []
            for _ in range(6):
                start = time.perf_counter()
                output = run(binary, "list", "--json", *options)
                times.append(1000 * (time.perf_counter() - start))
                entries = json.loads(output)["worktrees"]
                assert len(entries) == count
                if options:
                    assert all(e["stats"]["commits_ahead"] == 0 for e in entries)
            print(json.dumps(dict(count=count, stats=bool(options),
                                  median_ms=statistics.median(times[1:]), samples_ms=times[1:])))


if __name__ == "__main__":
    for size in sys.argv[2:] or [1, 32, 128, 512]:
        measure(Path(sys.argv[1]).resolve(), int(size))
