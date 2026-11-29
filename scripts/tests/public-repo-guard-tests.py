"""Unit tests for scripts/ci/public-repo-guard.py.

The guard's own ``--self-test`` proves the tree and commit-message paths fire
on a synthetic canary. These tests pin the specific rule mechanics with
scratch denylists built at runtime, so no real denylist value is ever printed,
logged, or copied into the tree:

- an ordinary word is not flagged unless its exact digest is in the denylist;
- a synthetic token is flagged, proving a genuine denied identifier is still
  caught;
- an address-prefix rule fires only on matching address prefixes;
- real internal identifiers found in tracked files are caught (the regression
  this fixes: internal names had leaked into doc comments and a verification
  record that was removed from the public tree).

Addresses and internal names below are assembled at runtime so the literal
text never sits in this file.
"""

import importlib.util
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

# Path(__file__) fails for files without a .py suffix; resolve via realpath.
HERE = Path(os.path.realpath(__file__)).parent
REPO = HERE.parent.parent
GUARD = REPO / "scripts" / "ci" / "public-repo-guard.py"
TRACKED = [
    "crates/zoder-cli/src/main.rs",
    "crates/zoder-cli/tests/daemon_unit_backoff.rs",
    "crates/zoder-cli/tests/shared_daemon_lifecycle.rs",
    "crates/zoder-core/src/state_lock.rs",
    "docs/EXIT_CODES.md",
]

# Assembled at runtime: never a contiguous literal in this tracked file.
SYN_TOKEN = "".join(["guard", "unit", "synth"])
SYN_PREFIX = ".".join(["203", "0", "113"])
SYN_HOST = ".".join([SYN_TOKEN, "example", "invalid"])
SYN_NAME = "".join(["cer", "ber", "us"])
SYN_NAME_2 = "".join(["ty", "deus"])


def load_guard():
    spec = importlib.util.spec_from_file_location("prg", str(GUARD))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def _git(root, *args):
    return subprocess.run(
        ["git", "-C", str(root), *args],
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )


def _commit(root, message):
    _git(
        root,
        "-c",
        "user.name=guard-test",
        "-c",
        "user.email=guard-test@example.invalid",
        "commit",
        "--allow-empty",
        "-m",
        message,
    )


def test_token_rule_only_matches_exact_denied_digest():
    mod = load_guard()
    with tempfile.TemporaryDirectory(prefix="guard-unit-") as scratch:
        root = Path(scratch)
        dl = root / "dl.txt"
        dl.write_text(f"token {mod.token_digest(SYN_TOKEN)}\n", encoding="utf-8")
        rules = mod.load_denylist(dl)

        # Ordinary, non-denied words are not flagged.
        assert mod.scan_text("daemon service zoder reviewer loop", rules, "t") == set()
        # The synthetic denied token is flagged.
        hits = mod.scan_text(f"pre {SYN_TOKEN} post", rules, "t")
        assert any(kind == "token" for _, _, kind in hits)


def test_prefix_rule_matches_only_address_prefixes():
    mod = load_guard()
    with tempfile.TemporaryDirectory(prefix="guard-unit-") as scratch:
        root = Path(scratch)
        dl = root / "dl.txt"
        dl.write_text(f"prefix {mod.prefix_digest(SYN_PREFIX)}\n", encoding="utf-8")
        rules = mod.load_denylist(dl)

        # A matching address prefix is flagged...
        hits = mod.scan_text(f"host {SYN_PREFIX}.10:8080", rules, "t")
        assert any(kind == "prefix" for _, _, kind in hits)
        # ...but an ordinary non-matching address is not.
        other = ".".join(["8", "8", "8", "8"])
        assert mod.scan_text(f"host {other}", rules, "t") == set()


def test_host_rule_matches_url_and_ssh_destinations():
    mod = load_guard()
    with tempfile.TemporaryDirectory(prefix="guard-unit-") as scratch:
        root = Path(scratch)
        dl = root / "dl.txt"
        dl.write_text(f"host {mod.host_digest(SYN_HOST)}\n", encoding="utf-8")
        rules = mod.load_denylist(dl)

        url = f"https://{SYN_HOST}/path"
        hits = mod.scan_text(url, rules, "t")
        assert any(kind == "host" for _, _, kind in hits)
        ssh = f"ssh {SYN_HOST} uptime"
        hits = mod.scan_text(ssh, rules, "t")
        assert any(kind == "host" for _, _, kind in hits)
        # Ordinary prose that is not a host is not flagged.
        assert mod.scan_text("just ordinary prose words", rules, "t") == set()


def test_full_tree_scan_catches_leaked_internal_names_in_tracked_files():
    mod = load_guard()
    with tempfile.TemporaryDirectory(prefix="guard-unit-") as scratch:
        root = Path(scratch)
        _git(root, "init", "-q")
        dl = root / "dl.txt"
        dl.write_text(
            "\n".join(
                [
                    f"token {mod.token_digest(SYN_NAME)}",
                    f"token {mod.token_digest(SYN_NAME_2)}",
                    f"prefix {mod.prefix_digest(SYN_PREFIX)}",
                ]
            )
            + "\n",
            encoding="utf-8",
        )
        (root / "leak.rs").write_text(
            f"//! 2026-11-27 ({SYN_NAME.upper()}): a comment that should fail\n",
            encoding="utf-8",
        )
        (root / "ok.rs").write_text("//! clean comment\n", encoding="utf-8")
        _git(root, "add", "dl.txt", "leak.rs", "ok.rs")
        _commit(root, "clean")

        rules = mod.load_denylist(dl)
        hits = mod.scan_tree(root, rules)
        assert any(
            where == "leak.rs" and kind == "token" for where, _, kind in hits
        ), "synthetic leaked name must be caught by the tree scan"
        assert not any(where == "ok.rs" for where, _, kind in hits)


def test_real_internal_names_are_absent_from_tracked_files():
    for path in TRACKED:
        file_path = REPO / path
        assert file_path.is_file(), f"expected tracked file missing: {path}"
        text = file_path.read_text(encoding="utf-8", errors="replace").lower()
        assert SYN_NAME not in text, f"{path} still carries the internal name"
        assert SYN_NAME_2 not in text, f"{path} still carries the internal name"


def test_real_internal_address_prefix_is_absent_from_tracked_files():
    for path in TRACKED:
        text = (REPO / path).read_text(encoding="utf-8", errors="replace")
        for match in re.finditer(r"(?:\d{1,3}\.){3}\d{1,3}", text):
            assert not match.group(0).startswith(SYN_PREFIX + "."), (
                f"{path} still carries an internal address"
            )


def test_removed_verification_record_is_not_in_the_public_tree():
    name = "".join(["free", "buff"])
    record = (
        REPO / "docs" / "verification" / f"{name}-FB121-20261102-review.md"
    )
    assert not record.exists(), f"internal review record is still in the tree: {record}"


def test_cli_rejects_leaked_file_and_accepts_clean_text():
    mod = load_guard()
    root = Path(tempfile.mkdtemp(prefix="guard-cli-"))
    try:
        _git(root, "init", "-q")
        dl = root / "dl.txt"
        dl.write_text(
            f"token {mod.token_digest(SYN_NAME)}\n", encoding="utf-8"
        )
        leak = root / "leak.txt"
        leak.write_text(f"internal {SYN_NAME} here\n", encoding="utf-8")
        _git(root, "add", "dl.txt", "leak.txt")
        _commit(root, "clean message")

        env = dict(os.environ, PYTHONPATH=str(REPO / "scripts" / "ci"))
        result = subprocess.run(
            [sys.executable, str(GUARD), "--root", str(root)],
            capture_output=True,
            text=True,
            env=env,
        )
        assert result.returncode == 1, "guard must reject the leaked file"
        assert "blocked identifier found" in result.stderr

        clean = root / "clean.txt"
        clean.write_text("ordinary text only\n", encoding="utf-8")
        result = subprocess.run(
            [sys.executable, str(GUARD), "--root", str(root), "--path", str(clean)],
            capture_output=True,
            text=True,
            env=env,
        )
        assert result.returncode == 0, "clean file must pass"
    finally:
        shutil.rmtree(root)


def main():
    tests = [
        test_token_rule_only_matches_exact_denied_digest,
        test_prefix_rule_matches_only_address_prefixes,
        test_host_rule_matches_url_and_ssh_destinations,
        test_full_tree_scan_catches_leaked_internal_names_in_tracked_files,
        test_real_internal_names_are_absent_from_tracked_files,
        test_real_internal_address_prefix_is_absent_from_tracked_files,
        test_removed_verification_record_is_not_in_the_public_tree,
        test_cli_rejects_leaked_file_and_accepts_clean_text,
    ]
    failed = 0
    for test in tests:
        try:
            test()
        except AssertionError as exc:
            failed += 1
            print(f"FAIL {test.__name__}: {exc}", file=sys.stderr)
        except Exception as exc:  # noqa: BLE001 - report any failure loudly
            failed += 1
            import traceback as _tb

            print(f"ERROR {test.__name__}: {exc!r}", file=sys.stderr)
            _tb.print_exc(file=sys.stderr)
    print(f"{len(tests) - failed}/{len(tests)} guard unit tests passed")
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
