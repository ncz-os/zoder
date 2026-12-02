#!/usr/bin/env python3
"""Classify a unified-diff blob: count files, added and removed lines.

The same line-oriented pass a diff parser makes before it builds hunks.
Prints the counts so the run is not optimized away and is easy to audit.
"""
import sys


def main() -> int:
    files = added = removed = 0
    with open(sys.argv[1], encoding="utf-8", errors="replace") as fh:
        for line in fh:
            if line.startswith("diff --git "):
                files += 1
            elif line.startswith("+") and not line.startswith("+++"):
                added += 1
            elif line.startswith("-") and not line.startswith("---"):
                removed += 1
    print(files, added, removed)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
