#!/usr/bin/env python3
"""Pack a source tree into one transcript-shaped JSON fixture.

Walks the tree (skipping .git/target/vendor), collects every .rs/.toml/.md
file as a tool-result turn, and writes {"turns": [...]}. Deterministic: the
walk is sorted, so re-runs produce byte-identical input for the benchmark.
"""
import json
import os
import sys


def main() -> int:
    root, out = sys.argv[1], sys.argv[2]
    turns = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(d for d in dirnames if d not in (".git", "target", "vendor"))
        for name in sorted(filenames):
            if not name.endswith((".rs", ".toml", ".md")):
                continue
            path = os.path.join(dirpath, name)
            try:
                body = open(path, encoding="utf-8", errors="replace").read()
            except OSError:
                continue
            turns.append(
                {
                    # `tool` is the wire role zoder's Turn carries; elision
                    # and digesting both branch on it.
                    "role": "tool",
                    "source": os.path.relpath(path, root),
                    "content": body,
                    "bytes": len(body),
                }
            )
    # A synthetic diff header per turn so the digest pass exercises its
    # `diff --git a/X b/X` / `+++ b/X` path extraction, not just line scans.
    for turn in turns:
        turn["content"] = (
            f"diff --git a/{turn['source']} b/{turn['source']}\n"
            f"--- a/{turn['source']}\n"
            f"+++ b/{turn['source']}\n"
            + turn["content"]
        )
        turn["bytes"] = len(turn["content"])
    with open(out, "w", encoding="utf-8") as fh:
        json.dump({"turns": turns}, fh)
    print(f"{len(turns)} turns, {os.path.getsize(out)} bytes", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
