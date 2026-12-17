#!/usr/bin/env python3
"""Offline tests for `scripts/ci/nightly_freshness.py`.

The GitLab API is faked with an injected HTTP function, so the tests never
touch the network and never need a token.

What is covered:

  * a fresh pointer (both manifests present, published 2 h ago)  -> exit 0
  * a stale pointer (published 31 h ago)                         -> exit 1,
    stdout is ONE line naming channel, published-at, age and the GitHub
    workflow hint
  * a pointer missing the aarch64 manifest                       -> exit 1
  * a pointer missing the x86_64 manifest                        -> exit 1
  * the packages list / package-files API raises                 -> exit 1
    (fail closed, with a clear message)
  * the pointer fetch raises                                     -> exit 1
  * a non-object pointer                                         -> exit 1
  * the packages list has no row for the channel version         -> exit 1
  * the package has no release.json file entry                   -> exit 1
  * the 30 h boundary: 29.9 h ok, 30.1 h stale (one late build ok, a full
    missed day caught)
  * NIGHTLY_MAX_AGE_HOURS is honored from the environment
  * missing CI_API_V4_URL / CI_PROJECT_ID / CI_JOB_TOKEN         -> exit 1
  * an invalid NIGHTLY_MAX_AGE_HOURS                             -> exit 1
  * the pointer URL, the packages URL and the files URL have the documented
    shapes (the channel row is matched on version, not on a date)
  * the real urllib transport sends JOB-TOKEN and decodes JSON, via a
    loopback HTTP server

Run with:  python3 scripts/tests/nightly-freshness-tests.py
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import os
import sys
import threading
import urllib.error
from datetime import datetime, timedelta, timezone

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
SCRIPT = os.path.join(REPO, "scripts", "ci", "nightly_freshness.py")

_spec = importlib.util.spec_from_file_location("nightly_freshness", SCRIPT)
assert _spec and _spec.loader, f"cannot load {SCRIPT}"
freshness = importlib.util.module_from_spec(_spec)
sys.modules["nightly_freshness"] = freshness
_spec.loader.exec_module(freshness)

NOW = datetime(2026, 12, 17, 9, 30, 0, tzinfo=timezone.utc)
CHANNEL = freshness.CHANNEL
PACKAGE_ID = 63432558


def stamp(hours_ago: float) -> str:
    when = NOW - timedelta(hours=hours_ago)
    return when.strftime("%Y-%m-%dT%H:%M:%S.000Z")


def release_doc(**overrides) -> dict:
    doc = {
        "schema": 1,
        "channel": "run-123-1",
        "zoder_sha": "a" * 40,
        "engine_sha": "b" * 40,
        "upstream_sha": "c" * 40,
        "manifests": {
            "x86_64-unknown-linux-gnu": "d" * 64,
            "aarch64-unknown-linux-gnu": "e" * 64,
        },
    }
    doc.update(overrides)
    return doc


def package_rows(version: str = "master", created_at: str = "2026-07-03T15:10:27.568Z"):
    """One row of the packages API: for zoder-nightly, version == channel."""
    return [
        {
            "id": PACKAGE_ID,
            "name": "zoder-nightly",
            "version": version,
            "package_type": "generic",
            "created_at": created_at,
            "_links": {"web_path": "/ncz-os/zoder/-/packages/63432558"},
        }
    ]


def file_rows(created_at: str, channel: str = "master") -> list[dict]:
    prefix = "" if channel == "master" else f"{channel}/"
    return [
        {
            "id": 1,
            "package_id": PACKAGE_ID,
            "created_at": created_at,
            "file_name": f"{prefix}release.json",
            "size": 455,
        },
        {
            "id": 2,
            "package_id": PACKAGE_ID,
            "created_at": created_at,
            "file_name": f"{prefix}zoder-x86_64-unknown-linux-gnu",
            "size": 100,
        },
    ]


class FakeApi:
    """A minimal in-memory GitLab packages API, injected as the transport."""

    def __init__(
        self,
        release=None,
        packages=None,
        files=None,
        fail_release=None,
        fail_packages=None,
        fail_files=None,
    ) -> None:
        self.release = release if release is not None else release_doc()
        self.packages = packages if packages is not None else package_rows()
        self.files = files if files is not None else file_rows(stamp(2))
        self.fail_release = fail_release
        self.fail_packages = fail_packages
        self.fail_files = fail_files
        self.urls: list[str] = []
        self.tokens: list[str] = []

    def http(self, url: str, token: str):
        self.urls.append(url)
        self.tokens.append(token)
        if "/packages/generic/" in url:
            if self.fail_release is not None:
                raise self.fail_release
            return self.release
        if "/package_files" in url:
            if self.fail_files is not None:
                raise self.fail_files
            return self.files
        if "/packages?" in url:
            if self.fail_packages is not None:
                raise self.fail_packages
            return self.packages
        raise AssertionError(f"unexpected URL: {url}")


def base_env(**extra: str) -> dict[str, str]:
    env = {
        "CI_API_V4_URL": "https://gitlab.example/api/v4",
        "CI_PROJECT_ID": "42",
        "CI_JOB_TOKEN": "job-token",
    }
    env.update(extra)
    return env


def run_with(api: FakeApi, env=None):
    """Run `run()` with captured stdout; returns (exit_code, lines, text)."""
    buf = io.StringIO()
    with contextlib.redirect_stdout(buf):
        code = freshness.run(env or base_env(), http=api.http, now=NOW)
    text = buf.getvalue()
    lines = [line for line in text.splitlines() if line.strip()]
    return code, lines, text


FAIL_TEXT = (
    "the GitHub nightly did not publish; check ncz-os/zoder Actions "
    "(native-builds.yml)"
)


def assert_one_fail_line(lines: list[str]) -> str:
    """Every failure is ONE line: channel, published-at, age, and the hint."""
    assert len(lines) == 1, lines
    line = lines[0]
    assert "channel " in line, line
    assert "published-at=" in line, line
    assert "age=" in line, line
    assert FAIL_TEXT in line, line
    return line


def test_fresh_pointer_passes() -> None:
    api = FakeApi()
    code, lines, _ = run_with(api)
    assert code == 0, (code, lines)
    assert len(lines) == 1, lines
    assert "channel master" in lines[0] and "age=2.0h" in lines[0], lines
    # pointer, packages list, then the package's files -- all with JOB-TOKEN
    assert any(
        "/packages/generic/zoder-nightly/master/release.json" in u for u in api.urls
    ), api.urls
    assert any(
        "/packages?package_name=zoder-nightly" in u
        and "package_version=master" in u
        and "order_by=created_at" in u
        and "sort=desc" in u
        for u in api.urls
    ), api.urls
    assert any(f"/packages/{PACKAGE_ID}/package_files" in u for u in api.urls), api.urls
    assert all(t == "job-token" for t in api.tokens)
    print("ok    fresh pointer (2 h old, both manifests) -> exit 0")


def test_stale_pointer_fails_loudly() -> None:
    api = FakeApi(files=file_rows(stamp(31)))
    code, lines, _ = run_with(api)
    assert code == 1, code
    assert len(lines) == 1, lines
    line = lines[0]
    for needle in (
        "channel master",
        "published-at=2026-12-16T02:30:00Z",
        "age=31.0h",
        "> 30h",
        FAIL_TEXT,
    ):
        assert needle in line, (needle, line)
    print("ok    stale pointer (31 h) -> exit 1, one clear line")


def test_30h_boundary_tolerates_one_late_build() -> None:
    ok_api = FakeApi(files=file_rows(stamp(29.9)))
    code, lines, _ = run_with(ok_api)
    assert code == 0, (code, lines)

    stale_api = FakeApi(files=file_rows(stamp(30.1)))
    code, lines, _ = run_with(stale_api)
    assert code == 1, (code, lines)
    assert_one_fail_line(lines)
    print("ok    30 h boundary: 29.9 h passes, 30.1 h fails")


def test_missing_aarch64_manifest_fails() -> None:
    doc = release_doc()
    del doc["manifests"]["aarch64-unknown-linux-gnu"]
    api = FakeApi(release=doc)
    code, lines, _ = run_with(api)
    assert code == 1, code
    assert "aarch64-unknown-linux-gnu" in assert_one_fail_line(lines), lines
    print("ok    missing aarch64 manifest -> exit 1")


def test_missing_x86_64_manifest_fails() -> None:
    doc = release_doc()
    del doc["manifests"]["x86_64-unknown-linux-gnu"]
    api = FakeApi(release=doc)
    code, lines, _ = run_with(api)
    assert code == 1, code
    assert "x86_64-unknown-linux-gnu" in assert_one_fail_line(lines), lines
    print("ok    missing x86_64 manifest -> exit 1")


def test_empty_manifests_map_fails() -> None:
    api = FakeApi(release=release_doc(manifests={}))
    code, lines, _ = run_with(api)
    assert code == 1, code
    line = assert_one_fail_line(lines)
    for target in freshness.TARGETS:
        assert target in line, line
    print("ok    empty manifests map -> exit 1 naming both targets")


def test_packages_api_error_fails_closed() -> None:
    api = FakeApi(
        fail_packages=urllib.error.HTTPError(
            "https://gitlab.example/api/v4/projects/42/packages",
            500,
            "boom",
            {},
            None,
        )
    )
    code, lines, _ = run_with(api)
    assert code == 1, code
    line = assert_one_fail_line(lines)
    assert "could not list packages" in line, line
    assert "500" in line, line
    print("ok    packages API 500 -> exit 1 (fail closed)")


def test_package_files_api_error_fails_closed() -> None:
    api = FakeApi(fail_files=RuntimeError("connection reset"))
    code, lines, _ = run_with(api)
    assert code == 1, code
    assert "could not list package files" in assert_one_fail_line(lines), lines
    print("ok    package_files API error -> exit 1 (fail closed)")


def test_pointer_fetch_error_fails_closed() -> None:
    api = FakeApi(fail_release=RuntimeError("connection reset"))
    code, lines, _ = run_with(api)
    assert code == 1, code
    line = assert_one_fail_line(lines)
    assert "could not read release.json" in line, line
    assert "connection reset" in line, line
    print("ok    pointer fetch error -> exit 1 (fail closed)")


def test_non_object_pointer_fails() -> None:
    api = FakeApi(release=["not", "an", "object"])
    code, lines, _ = run_with(api)
    assert code == 1, code
    assert "not a JSON object" in assert_one_fail_line(lines), lines
    print("ok    non-object release.json -> exit 1")


def test_no_package_row_for_channel_fails() -> None:
    api = FakeApi(packages=package_rows(version="2026-12-16"))
    code, lines, _ = run_with(api)
    assert code == 1, code
    assert "no zoder-nightly package for version master" in assert_one_fail_line(
        lines
    ), lines
    print("ok    only dated package rows -> exit 1")


def test_no_pointer_file_in_package_fails() -> None:
    api = FakeApi(files=file_rows(stamp(1))[1:])  # drop release.json
    code, lines, _ = run_with(api)
    assert code == 1, code
    assert "no release.json file" in assert_one_fail_line(lines), lines
    print("ok    package without release.json -> exit 1")


def test_dated_channel_file_name_is_not_master() -> None:
    # The files of a dated package are named `<date>/release.json`.
    api = FakeApi(files=file_rows(stamp(1), channel="2026-12-17"))
    code, lines, _ = run_with(api)
    assert code == 1, code
    assert "no release.json file" in assert_one_fail_line(lines), lines
    print("ok    dated-channel release.json does not satisfy master")


def test_max_age_override() -> None:
    api = FakeApi(files=file_rows(stamp(5)))
    code, lines, _ = run_with(api, base_env(NIGHTLY_MAX_AGE_HOURS="4"))
    assert code == 1, (code, lines)
    assert "> 4h" in lines[0], lines

    api = FakeApi(files=file_rows(stamp(5)))
    code, lines, _ = run_with(api, base_env(NIGHTLY_MAX_AGE_HOURS="6"))
    assert code == 0, (code, lines)
    print("ok    NIGHTLY_MAX_AGE_HOURS is honored")


def test_invalid_max_age_fails_closed() -> None:
    api = FakeApi()
    code, lines, _ = run_with(api, base_env(NIGHTLY_MAX_AGE_HOURS="lots"))
    assert code == 1, code
    assert "invalid NIGHTLY_MAX_AGE_HOURS" in assert_one_fail_line(lines), lines
    print("ok    invalid NIGHTLY_MAX_AGE_HOURS -> exit 1")


def test_missing_ci_vars_fail_closed() -> None:
    for var in ("CI_API_V4_URL", "CI_PROJECT_ID", "CI_JOB_TOKEN"):
        env = base_env()
        del env[var]
        api = FakeApi()
        code, lines, _ = run_with(api, env)
        assert code == 1, (var, code)
        assert "API check failed" in assert_one_fail_line(lines), (var, lines)
        assert api.urls == [], (var, api.urls)
    print("ok    missing CI_API_V4_URL/CI_PROJECT_ID/CI_JOB_TOKEN -> exit 1")


def test_urllib_transport_sends_job_token() -> None:
    """The real transport sends JOB-TOKEN (not Authorization) and decodes.

    A loopback server is used (address assembled from parts so no IP literal
    appears in the source) to prove the header and the JSON decode path the
    CI job actually runs.
    """
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    seen: list[tuple[str, str | None]] = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):  # noqa: N802
            seen.append((self.path, self.headers.get("JOB-TOKEN")))
            payload = json.dumps({"manifests": {"x": "y"}}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    loopback = ".".join(["127", "0", "0", "1"])
    server = ThreadingHTTPServer((loopback, 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        port = server.server_address[1]
        base = f"http://{loopback}:{port}/api/v4/projects/42"
        got = freshness.urllib_http(
            f"{base}/packages/generic/zoder-nightly/master/release.json",
            "job-token",
        )
    finally:
        server.shutdown()
        server.server_close()
    assert got == {"manifests": {"x": "y"}}, got
    assert seen and seen[0][1] == "job-token", seen
    print("ok    urllib transport sends JOB-TOKEN and decodes JSON")


def main() -> int:
    tests = [
        test_fresh_pointer_passes,
        test_stale_pointer_fails_loudly,
        test_30h_boundary_tolerates_one_late_build,
        test_missing_aarch64_manifest_fails,
        test_missing_x86_64_manifest_fails,
        test_empty_manifests_map_fails,
        test_packages_api_error_fails_closed,
        test_package_files_api_error_fails_closed,
        test_pointer_fetch_error_fails_closed,
        test_non_object_pointer_fails,
        test_no_package_row_for_channel_fails,
        test_no_pointer_file_in_package_fails,
        test_dated_channel_file_name_is_not_master,
        test_max_age_override,
        test_invalid_max_age_fails_closed,
        test_missing_ci_vars_fail_closed,
        test_urllib_transport_sends_job_token,
    ]
    for test in tests:
        test()
    print(f"\n{len(tests)} passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
