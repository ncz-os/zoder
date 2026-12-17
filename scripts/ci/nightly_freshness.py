#!/usr/bin/env python3
"""Fail loudly when the published Linux nightly has gone stale.

The GitHub Actions workflow `native-builds.yml` builds the Linux x86_64 and
aarch64 trio and uploads it to the GitLab generic package `zoder-nightly`.
It stopped firing completely from 2026-11-29 to 2026-12-15 and nothing
alerted: the `master` channel pointer kept serving a three-week-old
`release.json` and hosts installed that.

This script is the watchdog for that failure mode.  It reads the channel
pointer `release.json` and asks the GitLab packages API when the pointer's
files were last published, then fails when:

  * the pointer's `release.json` lacks either target manifest, or
  * the pointer is older than `NIGHTLY_MAX_AGE_HOURS` (default 30 h), or
  * any part of the API round trip fails (fail closed, never "assume ok").

Why the FILE timestamp and not the package timestamp: the generic
`zoder-nightly` channel `master` is ONE long-lived package (created
2026-07-03) whose files are overwritten on every nightly upload.  The
package row's `created_at` is therefore the day the channel was first
created and never moves -- it can never say "stale".  The per-file
`created_at` from `GET .../packages/<id>/package_files` IS the upload time
of that nightly, which is the signal this job needs.

Why 30 h: the GitLab schedule runs at 09:00 UTC and the GitHub build at 09:15
UTC (about 16 minutes to publish).  A 30 h threshold tolerates one late or
delayed build while still catching a full missed day.

The only credentials are the predefined CI variables `CI_JOB_TOKEN`,
`CI_API_V4_URL` and `CI_PROJECT_ID` -- no new secrets.

Public surface
--------------
    CHANNEL                "master"  (the channel pointer hosts install from)
    PACKAGE_NAME           "zoder-nightly"
    POINTER_FILE_NAME      "release.json"
    TARGETS                ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu")
    DEFAULT_MAX_AGE_HOURS  30

    def fetch_json(url, token, http=None) -> Any
    def parse_utc(stamp) -> datetime
    def find_channel_package(packages, channel) -> dict | None
    def pointer_file(package_files, channel) -> dict | None
    def check_freshness(release, package_files, now, max_age_hours) -> Result
    def run(env, http=None, now=None) -> int          (0 ok, 1 fail)

Run with:  python3 scripts/ci/nightly_freshness.py
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Callable
from dataclasses import dataclass
from datetime import datetime, timezone
from typing import Any

# The channel hosts install from, and the package the GitHub nightly uploads.
CHANNEL = "master"
PACKAGE_NAME = "zoder-nightly"

# The channel pointer file inside the generic package.
POINTER_FILE_NAME = "release.json"

# Both Linux targets must appear in release.json["manifests"].
TARGETS = (
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
)

# Schedule at 09:00 UTC, build at 09:15 UTC (~16 min).  30 h tolerates one
# late build while still catching any full missed day.
DEFAULT_MAX_AGE_HOURS = 30

# The one line printed on every failure.  The text is a contract: the CI job
# and the alerting that watches it both rely on it naming the GitHub workflow.
NOT_PUBLISHED = (
    "the GitHub nightly did not publish; check ncz-os/zoder Actions "
    "(native-builds.yml)"
)

HTTP_TIMEOUT = 30

# An injected transport: (url, job_token) -> decoded JSON.
HttpFn = Callable[[str, str], Any]


class ApiError(RuntimeError):
    """A failed API round trip.  Always fatal: the watchdog never guesses."""


@dataclass
class Result:
    """Outcome of one freshness check."""

    ok: bool
    line: str
    channel: str = CHANNEL
    published_at: str | None = None
    age_hours: float | None = None
    reason: str = ""


def fail_line(channel: str, detail: str) -> str:
    """The ONE line printed on any failure.

    Always carries the four things the alert cares about: the channel, the
    published-at timestamp (or `unknown`), the age (or `unknown`), and the
    GitHub-workflow hint.  `detail` says what actually went wrong.
    """
    return (
        f"nightly-freshness: channel {channel} published-at=unknown "
        f"age=unknown: {detail}: {NOT_PUBLISHED}"
    )


def urllib_http(url: str, token: str) -> Any:
    """GET `url` and decode JSON.

    Sends the job token as the `JOB-TOKEN` header (the header the GitLab
    packages API expects for CI job tokens).  Raises `ApiError` on any
    non-2xx or transport failure so the caller fails closed with a readable
    message.
    """
    request = urllib.request.Request(
        url,
        headers={"JOB-TOKEN": token, "Accept": "application/json"},
        method="GET",
    )
    try:
        with urllib.request.urlopen(request, timeout=HTTP_TIMEOUT) as response:
            raw = response.read().decode("utf-8")
    except urllib.error.HTTPError as exc:
        body = ""
        try:
            body = exc.read().decode("utf-8", errors="replace").strip()
        except Exception:  # pragma: no cover - best effort only
            pass
        detail = f": {body[:200]}" if body else ""
        raise ApiError(f"HTTP {exc.code} from {url}{detail}") from exc
    except urllib.error.URLError as exc:
        raise ApiError(f"could not reach {url}: {exc.reason}") from exc
    except OSError as exc:
        raise ApiError(f"could not reach {url}: {exc}") from exc
    try:
        return json.loads(raw)
    except json.JSONDecodeError as exc:
        raise ApiError(f"invalid JSON from {url}: {exc}") from exc


def fetch_json(url: str, token: str, http: HttpFn | None = None) -> Any:
    """Fetch and decode JSON, wrapping any transport failure in `ApiError`."""
    fn = http or urllib_http
    try:
        return fn(url, token)
    except ApiError:
        raise
    except Exception as exc:  # an injected transport may raise anything
        raise ApiError(f"request to {url} failed: {exc}") from exc


def parse_utc(stamp: str) -> datetime:
    """Parse an RFC 3339 timestamp (e.g. ``2026-12-15T09:31:00.000Z``)."""
    text = stamp.strip()
    if text.endswith("Z"):
        text = text[:-1] + "+00:00"
    parsed = datetime.fromisoformat(text)
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=timezone.utc)
    return parsed.astimezone(timezone.utc)


def find_channel_package(packages: Any, channel: str = CHANNEL) -> dict | None:
    """Return the `zoder-nightly` package row whose `version` is `channel`.

    The GitLab packages API returns one row per (name, version); for the
    generic `zoder-nightly` package the version IS the channel string
    (`master`).  Dated channels (`2026-12-17`) and other names are ignored.
    Returns None when no row matches, so a missing package fails closed
    instead of being mistaken for fresh.
    """
    if not isinstance(packages, list):
        return None
    for package in packages:
        if not isinstance(package, dict):
            continue
        name = str(package.get("name") or "")
        if name and name != PACKAGE_NAME:
            continue
        if str(package.get("version") or "") != channel:
            continue
        return package
    return None


def pointer_file(package_files: Any, channel: str = CHANNEL) -> dict | None:
    """Return the `release.json` file entry for `channel` from a file list.

    `GET /projects/:id/packages/:package_id/package_files` returns the files
    of ONE package (the channel), each with a `file_name` and its own
    `created_at` (the upload time).  The request has no channel in it, so
    the channel must match the file name: the pointer for `master` is
    `release.json`, the pointer for a dated channel is `2026-12-17/release.json`.
    """
    if not isinstance(package_files, list):
        return None
    want = POINTER_FILE_NAME if channel == CHANNEL else f"{channel}/{POINTER_FILE_NAME}"
    found = None
    for entry in package_files:
        if not isinstance(entry, dict):
            continue
        name = str(entry.get("file_name") or "")
        if name != want:
            continue
        created = entry.get("created_at")
        if not created:
            continue
        if found is None or str(created) > str(found.get("created_at") or ""):
            found = entry
    return found


def check_freshness(
    release: Any,
    package_files: Any,
    now: datetime,
    max_age_hours: float = DEFAULT_MAX_AGE_HOURS,
    channel: str = CHANNEL,
) -> Result:
    """Decide whether the channel pointer is fresh enough to serve."""
    if not isinstance(release, dict):
        return Result(
            ok=False,
            line=(
                f"nightly-freshness: channel {channel} published-at=unknown "
                f"age=unknown (release.json is not a JSON object): {NOT_PUBLISHED}"
            ),
            channel=channel,
            reason="bad release.json",
        )

    manifests = release.get("manifests")
    missing = [
        target
        for target in TARGETS
        if not isinstance(manifests, dict) or target not in manifests
    ]
    if missing:
        names = ", ".join(missing)
        return Result(
            ok=False,
            line=(
                f"nightly-freshness: channel {channel} published-at=unknown "
                f"age=unknown missing manifest(s) {names}: {NOT_PUBLISHED}"
            ),
            channel=channel,
            reason=f"missing manifest(s): {names}",
        )

    entry = pointer_file(package_files, channel)
    if entry is None:
        return Result(
            ok=False,
            line=(
                f"nightly-freshness: channel {channel} published-at=unknown "
                f"age=unknown (no {POINTER_FILE_NAME} file for the channel): "
                f"{NOT_PUBLISHED}"
            ),
            channel=channel,
            reason="no release.json file",
        )

    created = str(entry.get("created_at") or "")
    try:
        published = parse_utc(created)
    except ValueError:
        return Result(
            ok=False,
            line=(
                f"nightly-freshness: channel {channel} published-at={created} "
                f"age=unknown (unparseable created_at): {NOT_PUBLISHED}"
            ),
            channel=channel,
            published_at=created,
            reason="unparseable created_at",
        )

    age_hours = (now - published).total_seconds() / 3600.0
    published_text = published.isoformat().replace("+00:00", "Z")
    if age_hours > max_age_hours:
        return Result(
            ok=False,
            line=(
                f"nightly-freshness: channel {channel} published-at={published_text} "
                f"age={age_hours:.1f}h > {max_age_hours:g}h: {NOT_PUBLISHED}"
            ),
            channel=channel,
            published_at=published_text,
            age_hours=age_hours,
            reason="stale",
        )

    return Result(
        ok=True,
        line=(
            f"nightly-freshness: channel {channel} published-at={published_text} "
            f"age={age_hours:.1f}h <= {max_age_hours:g}h: ok"
        ),
        channel=channel,
        published_at=published_text,
        age_hours=age_hours,
        reason="fresh",
    )


def _api(env: dict[str, str]) -> tuple[str, str, str]:
    api = str(env.get("CI_API_V4_URL") or "").rstrip("/")
    project = str(env.get("CI_PROJECT_ID") or "")
    token = str(env.get("CI_JOB_TOKEN") or "")
    if not api or not project or not token:
        raise ApiError(
            "CI_API_V4_URL, CI_PROJECT_ID and CI_JOB_TOKEN are required "
            "(predefined CI variables; no new secrets)"
        )
    return api, urllib.parse.quote(project, safe=""), token


def run(
    env: dict[str, str],
    http: HttpFn | None = None,
    now: datetime | None = None,
) -> int:
    """Run the whole check and return 0 (fresh) or 1 (stale/error)."""
    channel = str(env.get("NIGHTLY_CHANNEL") or CHANNEL)
    raw_max = str(env.get("NIGHTLY_MAX_AGE_HOURS") or DEFAULT_MAX_AGE_HOURS)
    try:
        max_age_hours = float(raw_max)
    except ValueError:
        print(
            fail_line(channel, f"invalid NIGHTLY_MAX_AGE_HOURS={raw_max!r}"),
            flush=True,
        )
        return 1

    try:
        api, project, token = _api(env)
    except ApiError as exc:
        print(fail_line(channel, f"API check failed: {exc}"), flush=True)
        return 1

    base = f"{api}/projects/{project}"
    pointer_url = f"{base}/packages/generic/{PACKAGE_NAME}/{channel}/release.json"
    # One row per (name, version): the `master` channel is its own version.
    # Filter server-side to that version so the row cannot be pushed off the
    # first page by a long history of dated versions.  If the server ignores
    # the filter, the client-side match in `find_channel_package` still
    # picks the right row.
    packages_url = (
        f"{base}/packages?package_name={PACKAGE_NAME}"
        f"&package_version={urllib.parse.quote(channel, safe='')}"
        "&per_page=100&order_by=created_at&sort=desc"
    )

    try:
        release = fetch_json(pointer_url, token, http)
    except ApiError as exc:
        print(
            fail_line(channel, f"could not read release.json ({exc})"),
            flush=True,
        )
        return 1

    try:
        packages = fetch_json(packages_url, token, http)
    except ApiError as exc:
        print(
            fail_line(channel, f"could not list packages ({exc})"),
            flush=True,
        )
        return 1

    package = find_channel_package(packages, channel)
    if package is None or not package.get("id"):
        print(
            fail_line(
                channel,
                f"no {PACKAGE_NAME} package for version {channel}",
            ),
            flush=True,
        )
        return 1

    files_url = (
        f"{base}/packages/{package['id']}/package_files?per_page=100"
        "&order_by=created_at&sort=desc"
    )
    try:
        package_files = fetch_json(files_url, token, http)
    except ApiError as exc:
        print(
            fail_line(channel, f"could not list package files ({exc})"),
            flush=True,
        )
        return 1

    result = check_freshness(
        release,
        package_files,
        now or datetime.now(timezone.utc),
        max_age_hours=max_age_hours,
        channel=channel,
    )
    print(result.line, flush=True)
    return 0 if result.ok else 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--channel",
        default=None,
        help="override the channel (default: env or master)",
    )
    args = parser.parse_args(argv)
    env = dict(os.environ)
    if args.channel:
        env["NIGHTLY_CHANNEL"] = args.channel
    return run(env)


if __name__ == "__main__":
    sys.exit(main())
