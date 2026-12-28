#!/usr/bin/env python3
"""Build zoder's PUBLIC corpus + pricing artifacts from public data.

Single source of truth for the daily-synced, public, self-serve artifacts that
zoder and the tokenomics plugins pull (raw.githubusercontent.com/ncz-os/zoder/master/...):

  corpus/model_corpus.json   the classified routing corpus (zoder-core ModelEntry shape)
  pricing/catalog.json       per-token rates ({"models": {id: {input_usd_per_mtok, output_usd_per_mtok}}})

Data sources are ALL PUBLIC — no private gateway dependency:
  * LiteLLM model_prices_and_context_window.json  (cost + mode)  [authoritative pricing]
  * OpenRouter /api/v1/models                      (cost, gap-fill) [best-effort]
  * Public coding benchmarks (LMArena / SWE-bench / terminal-bench) [best-effort overlay]

Routability rule (operator decision): a model is route_candidate when it is a
zero-cost ("public-free") chat model; bench scores, when available, are an
OPTIONAL overlay used for tier ranking and never gate routability. Per-user
`zoder refresh` then reconciles this baseline against the operator's OWN served
endpoint, and local config can mark provider-specific free-tier models.

Usage:
  build-public-corpus.py [--out-dir DIR] [--no-bench] [--status-out PATH]
Writes corpus/ and pricing/ under --out-dir (default: repo root).

With --status-out PATH a JSON run status is written to PATH so a CI wrapper
does not have to parse stderr:

  {"litellm": {"ok", "models", "reason"},
   "openrouter": {"ok", "added", "reason"},
   "catalog_models", "corpus_models", "routable", "scored"}

Without the flag the behaviour is unchanged.
"""
import argparse
import datetime
import json
import os
import sys
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from corpus_match import canon_key  # noqa: E402
from rsc_util import fetch  # noqa: E402

LITELLM_URL = "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json"
OPENROUTER_URL = "https://openrouter.ai/api/v1/models"
PER_TOK_TO_MTOK = 1_000_000.0


def fetch_json(url, timeout=30, **kwargs):
    """Fetch one JSON document, retrying transient failures like rsc_util.fetch.

    The retry semantics (3 attempts, backoff, 4xx non-retryable) live in the
    shared helper; only the JSON parse stays here. The corpus builder keeps its
    own User-Agent so upstream sees the same client as before.
    """
    kwargs.setdefault("user_agent", "zoder-corpus-builder")
    return json.loads(fetch(url, timeout=timeout, **kwargs))


def split_id(model_id):
    """host/leaf/family from an id, matching zoder-core ModelEntry::from_served_id."""
    if "/" in model_id:
        host, leaf = model_id.split("/", 1)
        family = host
    else:
        host, leaf, family = "", model_id, model_id
    return host, leaf, family


# Substrings that mark a LiteLLM key as an enterprise SKU / placeholder / region
# variant rather than a routable model id. These pollute a naive zero-cost pool.
_SKU_MARKERS = ("commitment", "*", "/container", "sample_spec", "predibase")


# Closed-weight commercial vendors with no $0 public API. A zero price for these
# in the public feed is a placeholder/region row, never a real free tier. The
# open-weight gpt-oss family is intentionally NOT here (it can legitimately be $0).
_COMMERCIAL_PAID_ONLY = (
    "anthropic", "claude-", "/claude", ".claude",
    "openai/o", "/o1", "/o3", "/o4", "-o3-", "gpt-4", "gpt-5",
    "gemini", "google/", "/palm",
)


def _is_commercial_paid_only(mid):
    low = mid.lower()
    if "gpt-oss" in low:
        return False
    return any(mark in low for mark in _COMMERCIAL_PAID_ONLY)


def _is_sku_noise(mid):
    low = mid.lower()
    return any(mark in low for mark in _SKU_MARKERS)


def from_litellm(litellm):
    """Build {id: economics} from the LiteLLM public price list (chat models).

    `free` is determined by the caller, but we only trust an explicit zero: a
    model counts as zero-cost only when BOTH cost keys are present and 0.0. A
    missing key means "LiteLLM doesn't track this price" (unknown), NOT free —
    treating absent-as-free is what floods the pool with unpriced placeholders.
    """
    econ = {}
    for mid, m in litellm.items():
        if mid == "sample_spec" or not isinstance(m, dict):
            continue
        if m.get("mode") != "chat" or _is_sku_noise(mid):
            continue
        has_in = m.get("input_cost_per_token") is not None
        has_out = m.get("output_cost_per_token") is not None
        if not (has_in and has_out):
            continue
        inp = float(m["input_cost_per_token"]) * PER_TOK_TO_MTOK
        out = float(m["output_cost_per_token"]) * PER_TOK_TO_MTOK
        # explicit_zero: both keys present and zero — a real free-tier/local model,
        # not an unpriced placeholder.
        explicit_zero = has_in and has_out and inp == 0.0 and out == 0.0
        econ[mid] = {
            "input_usd_per_mtok": inp,
            "output_usd_per_mtok": out,
            "source": "litellm",
            "_explicit_zero": explicit_zero,
            "_priced": True,
        }
        # The cache-read rate: the price for an input token the provider served
        # from its prompt cache. Without it a cache-heavy call bills as if every
        # token missed the cache, which overstates the spend by an order of
        # magnitude on a 98%-hit workload.
        try:
            cache = float(m["cache_read_input_token_cost"]) * PER_TOK_TO_MTOK
        except (KeyError, TypeError, ValueError):
            cache = None
        if cache is not None and cache >= 0:
            econ[mid]["cache_read_usd_per_mtok"] = cache
    return econ


def overlay_openrouter(econ, openrouter_status=None):
    """Best-effort: add OpenRouter chat models missing from LiteLLM.

    The enrichment stays best-effort (a failure must not lose the LiteLLM
    prices), but it is no longer SILENT: when `openrouter_status` is given it
    is filled with {"ok", "added", "reason"} so the CI price gate can tell a
    successful overlay from a skipped one and block a degraded publish.

    `openrouter_status` IS the nested "openrouter" entry of the run status
    (the caller passes status["openrouter"]); it is updated in place.
    """
    try:
        data = fetch_json(OPENROUTER_URL).get("data", [])
    except Exception as e:  # noqa: BLE001 — best-effort enrichment
        print(f"  (openrouter overlay skipped: {e})", file=sys.stderr)
        if openrouter_status is not None:
            openrouter_status.update({"ok": False, "added": 0, "reason": str(e)[:300]})
        return econ
    added = 0
    for m in data:
        mid = m.get("id")
        pricing = m.get("pricing") or {}
        if not mid:
            continue
        if pricing.get("prompt") is None or pricing.get("completion") is None:
            continue
        try:
            inp = float(pricing["prompt"]) * PER_TOK_TO_MTOK
            out = float(pricing["completion"]) * PER_TOK_TO_MTOK
        except (TypeError, ValueError):
            continue
        openrouter_free_alias = (
            mid.lower().endswith(":free") and inp == 0.0 and out == 0.0
        )
        if mid in econ:
            # Preserve LiteLLM as the pricing source, but record that OpenRouter
            # itself currently serves this exact :free alias at zero cost. The
            # corpus builder uses this marker to distinguish a real hosted free
            # route from a commercial-vendor placeholder with missing pricing.
            if openrouter_free_alias:
                econ[mid]["_openrouter_free_alias"] = True
            continue
        econ[mid] = {
            "input_usd_per_mtok": inp,
            "output_usd_per_mtok": out,
            "source": "openrouter",
            "_explicit_zero": inp == 0.0 and out == 0.0,
            "_priced": True,
            "_openrouter_free_alias": openrouter_free_alias,
        }
        added += 1
    print(f"  openrouter: +{added} models", file=sys.stderr)
    if openrouter_status is not None:
        openrouter_status.update({"ok": True, "added": added, "reason": ""})
    return econ


def load_known_good(out_dir):
    """Read the curated high-SWE allow-list (bench/known-good-swe.json).

    This is the corpus's only QUALITY dimension: the public pricing feeds carry
    no capability score, so without it every model ranks 0 and the router has
    nothing to sort on. Returns the ordered pattern list (first match wins), [].
    """
    import os

    path = os.path.join(out_dir, "bench", "known-good-swe.json")
    try:
        with open(path) as f:
            data = json.load(f)
        pats = data.get("patterns", [])
        print(f"  known-good overlay: {len(pats)} patterns from {path}", file=sys.stderr)
        return pats
    except FileNotFoundError:
        print("  known-good overlay: none (bench/known-good-swe.json absent)", file=sys.stderr)
        return []
    except Exception as e:  # noqa: BLE001
        print(f"  known-good overlay: skipped ({e})", file=sys.stderr)
        return []


def match_known_good(mid, patterns):
    """First pattern (ordered most-specific first) any of whose `match`
    substrings appear in `mid` (case-insensitive). Returns the capability +
    workflow fields to merge into the ModelEntry, or None. Applies to free AND
    paid models alike: a paid known-good model stays non-routed but carries a
    score so a `--strong`/`--allow-paid` escalation can rank it."""
    low = mid.lower()
    for p in patterns:
        if any(sub.lower() in low for sub in p.get("match", [])):
            swe = p["swe"]
            return {
                "agentic_score": round(swe / 100.0, 3),
                "w_swe": round(swe / 100.0, 3),
                "capability": {
                    "swe_verified": {
                        "acc": float(swe),
                        "source": "ncz-known-good",
                        "harness": "curated",
                    }
                },
                "workflows": {
                    "single_pass": p["single_pass"],
                    "grind": p["grind"],
                },
            }
    return None


def build_corpus(econ, generated, bench=None, known_good=None):
    """Project economics (+ optional bench + curated known-good) into the
    ModelEntry corpus shape."""
    bench = bench or {}
    known_good = known_good or []
    models = []
    routable = 0
    scored = 0
    for mid, e in sorted(econ.items()):
        host, leaf, family = split_id(mid)
        explicit_zero = e.get("_explicit_zero", False)
        priced = e.get("_priced", False)
        # Strip internal helper keys before publishing the economics block so it
        # deserializes cleanly into zoder-core Economics.
        econ_pub = {k: v for k, v in e.items() if not k.startswith("_")}
        # A closed-weight commercial vendor (Anthropic/OpenAI/Gemini) normally
        # has no $0 public API, so an isolated zero-price row remains blocked.
        # The narrow exception is an exact :free alias independently observed
        # in OpenRouter's live feed with both prices at zero. Open-weight gpt-oss
        # remains exempt from the commercial-vendor heuristic.
        verified_openrouter_free_alias = e.get("_openrouter_free_alias", False)
        commercial_zero = (
            explicit_zero
            and _is_commercial_paid_only(mid)
            and not verified_openrouter_free_alias
        )
        free = explicit_zero and not commercial_zero
        route_candidate = free  # free chat models route out-of-box; refresh narrows to served
        if commercial_zero:
            gated = "listed $0 in public feed but vendor is paid-only — not auto-routed"
        elif route_candidate:
            gated = None
        elif not priced:
            gated = "unpriced in public feed — not auto-routed (run a local classify/refresh)"
        else:
            gated = "paid (non-zero public price)"
        entry = {
            "id": mid,
            "host": host,
            "leaf": leaf,
            "family": family,
            "kind": "chat",
            "route_candidate": route_candidate,
            "free": free,
            "paid": priced and not free,
            "gated_reason": gated,
            "economics": econ_pub,
        }
        # Curated known-good is applied FIRST as a fallback: its `workflows`
        # tags (which no benchmark provides) survive, while the measured bench
        # overlay below OVERRIDES any curated capability/agentic_score with real
        # leaderboard data when a model is name-matched there.
        kg = match_known_good(mid, known_good)
        if kg:
            entry.update(kg)
        # Bench overlay (capability / preference / elo), matched by canonical key
        # so every provider/region variant inherits it. Never gates routing.
        b = bench.get(canon_key(mid))
        if b:
            entry.update(b)
        if kg or b:
            scored += 1
        if route_candidate:
            routable += 1
        models.append(entry)
    return {
        "source": "public: litellm+openrouter pricing"
        + (" + public bench overlay" if bench else "")
        + (" + ncz known-good swe overlay" if known_good else ""),
        "arena_date": generated,
        "generated": generated,
        "count": len(models),
        "routable": routable,
        "scored": scored,
        "models": models,
    }


def _hhmm_to_min(s):
    h, m = s.split(":")
    return (int(h) * 60 + int(m)) % 1440


def load_peak_pricing(out_dir):
    """Curated time-of-day (off-peak) pricing windows (pricing/peak-pricing.json)."""
    path = os.path.join(out_dir, "pricing", "peak-pricing.json")
    try:
        with open(path) as f:
            wins = json.load(f).get("windows", [])
        print(f"  peak-pricing overlay: {len(wins)} windows from {path}", file=sys.stderr)
        return wins
    except FileNotFoundError:
        return []
    except Exception as e:  # noqa: BLE001
        print(f"  peak-pricing overlay: skipped ({e})", file=sys.stderr)
        return []


def _matches(mid, window):
    """True when the model id contains one of the window's match substrings."""
    low = mid.lower()
    return any(sub.lower() in low for sub in window.get("match", []))


def _match_peak(mid, windows):
    for w in windows:
        if _matches(mid, w):
            return w
    return None


def build_pricing(econ, generated, peak=None):
    peak = peak or []
    models = {}
    for mid, e in sorted(econ.items()):
        inp = e["input_usd_per_mtok"]
        out = e["output_usd_per_mtok"]
        cache = e.get("cache_read_usd_per_mtok", 0.0)
        entry = {"input_usd_per_mtok": inp, "output_usd_per_mtok": out}
        if cache > 0:
            entry["cache_read_usd_per_mtok"] = cache
        # Off-peak overlay: apply the curated discount to the base rates and record
        # the UTC window so consumers can charge the cheaper rate inside it.
        off = _match_peak(mid, [w for w in peak if w.get("kind", "off_peak") != "peak"])
        if off and (inp > 0 or out > 0):
            start, end = off["window_utc"]
            block = {
                "input_usd_per_mtok": round(inp * off.get("input_mult", 1.0), 6),
                "output_usd_per_mtok": round(out * off.get("output_mult", 1.0), 6),
                "window_start_utc_min": _hhmm_to_min(start),
                "window_end_utc_min": _hhmm_to_min(end),
            }
            # The cache-read rate scales with the input rate: a provider
            # charges the same fraction of the miss rate for a hit.
            if cache > 0:
                block["cache_read_usd_per_mtok"] = round(
                    cache * off.get("input_mult", 1.0), 6
                )
            entry["off_peak"] = block
        # Peak overlay: a premium during busy hours. The standard rates are the
        # base scaled by `base_mult`; inside a peak window the premium rates
        # apply. Every matching peak entry contributes a window, so a provider
        # with two daily windows gets both.
        peaks = [w for w in peak if w.get("kind") == "peak" and _matches(mid, w)]
        if peaks and (inp > 0 or out > 0):
            base_mult = float(peaks[0].get("base_mult", 1.0))
            window_mult = float(peaks[0].get("window_mult", 1.0))
            windows = []
            for w in peaks:
                start, end = w["window_utc"]
                win = {
                    "window_start_utc_min": _hhmm_to_min(start),
                    "window_end_utc_min": _hhmm_to_min(end),
                }
                if w.get("weekdays_only"):
                    win["weekdays_only"] = True
                windows.append(win)
            block = {
                "input_usd_per_mtok": round(inp * window_mult, 6),
                "output_usd_per_mtok": round(out * window_mult, 6),
                "windows": windows,
            }
            if cache > 0:
                block["cache_read_usd_per_mtok"] = round(cache * window_mult, 6)
            entry["peak"] = block
            # The standard rates are the base scaled by the off-peak factor.
            entry["input_usd_per_mtok"] = round(inp * base_mult, 6)
            entry["output_usd_per_mtok"] = round(out * base_mult, 6)
            if cache > 0:
                entry["cache_read_usd_per_mtok"] = round(cache * base_mult, 6)
        models[mid] = entry
    return {
        "version": 1,
        "generated": generated,
        "source": "litellm+openrouter (public)" + (" + ncz peak-pricing overlay" if peak else ""),
        "models": models,
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out-dir", default=".")
    ap.add_argument("--no-bench", action="store_true", help="skip the public bench overlay")
    ap.add_argument("--date", default=None, help="override generated date (ISO); default today UTC")
    ap.add_argument("--status-out", default=None,
                    help="write a JSON run status (price-source health, counts) to this path")
    args = ap.parse_args()

    status = {
        "litellm": {"ok": False, "models": 0, "reason": ""},
        "openrouter": {"ok": False, "added": 0, "reason": ""},
        "catalog_models": 0,
        "corpus_models": 0,
        "routable": 0,
        "scored": 0,
    }

    def _write_status():
        if not args.status_out:
            return
        path = args.status_out
        parent = os.path.dirname(os.path.abspath(path))
        if parent:
            os.makedirs(parent, exist_ok=True)
        with open(path, "w") as f:
            json.dump(status, f, indent=2, sort_keys=True)
            f.write("\n")

    generated = args.date or datetime.datetime.now(datetime.timezone.utc).date().isoformat()

    print("fetching LiteLLM public price list…", file=sys.stderr)
    # A LiteLLM fetch failure is a HARD failure: without it there are no
    # prices at all. The status file still records why, so the CI price
    # gate can report it instead of guessing.
    try:
        litellm_raw = fetch_json(LITELLM_URL)
    except Exception as e:
        status["litellm"] = {"ok": False, "models": 0, "reason": str(e)[:300]}
        _write_status()
        print(f"  litellm fetch failed: {e}", file=sys.stderr)
        raise
    econ = from_litellm(litellm_raw)
    status["litellm"] = {"ok": True, "models": len(econ), "reason": ""}
    print(f"  litellm: {len(econ)} chat models", file=sys.stderr)
    # The nested "openrouter" entry is updated IN PLACE by the overlay.
    econ = overlay_openrouter(econ, status["openrouter"])

    bench = None
    if not args.no_bench:
        # Bench overlay is a best-effort enrichment layer. The fetch-*.py
        # scripts in this repo produce id->scores maps; wiring them in is the
        # next layer. Absent bench, the corpus is still valid + routable
        # (capability is optional per zoder-core ModelEntry).
        bench = load_bench_overlay(args.out_dir)

    # Curated known-good SWE overlay is the corpus quality dimension; always
    # applied (it is a committed file, not a heavy fetch, so --no-bench keeps it).
    known_good = load_known_good(args.out_dir)

    import os
    corpus = build_corpus(econ, generated, bench, known_good)
    pricing = build_pricing(econ, generated, load_peak_pricing(args.out_dir))

    cdir = os.path.join(args.out_dir, "corpus")
    pdir = os.path.join(args.out_dir, "pricing")
    os.makedirs(cdir, exist_ok=True)
    os.makedirs(pdir, exist_ok=True)
    with open(os.path.join(cdir, "model_corpus.json"), "w") as f:
        json.dump(corpus, f, indent=2, sort_keys=False)
        f.write("\n")
    with open(os.path.join(pdir, "catalog.json"), "w") as f:
        json.dump(pricing, f, indent=2, sort_keys=False)
        f.write("\n")
    status["catalog_models"] = len(pricing["models"])
    status["corpus_models"] = corpus["count"]
    status["routable"] = corpus["routable"]
    status["scored"] = corpus["scored"]
    _write_status()
    print(
        f"wrote corpus ({corpus['count']} models, {corpus['routable']} routable) "
        f"+ pricing ({len(pricing['models'])} models) [generated {generated}]",
        file=sys.stderr,
    )


def load_bench_overlay(out_dir):
    """Best-effort: read a prebuilt id->bench map if present (bench/overlay.json).

    Kept decoupled so the heavy benchmark fetch/normalize can run on its own
    cadence and drop a file here; this builder folds it in when present.
    """
    import os

    path = os.path.join(out_dir, "bench", "overlay.json")
    try:
        with open(path) as f:
            data = json.load(f)
        print(f"  bench overlay: {len(data)} models from {path}", file=sys.stderr)
        return data
    except FileNotFoundError:
        print("  bench overlay: none (bench/overlay.json absent) — pricing-only corpus", file=sys.stderr)
        return None
    except Exception as e:  # noqa: BLE001
        print(f"  bench overlay: skipped ({e})", file=sys.stderr)
        return None


if __name__ == "__main__":
    main()
