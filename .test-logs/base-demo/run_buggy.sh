level_rustflags() {
  local level="$1" repo="$2" base=""
  if [ -f "$repo/.cargo/config.toml" ]; then
    base="$(python3 - "$repo/.cargo/config.toml" <<'PY'
import sys
try:
    import tomllib
except ImportError:
    sys.exit(0)
with open(sys.argv[1],"rb") as fh:
    cfg=tomllib.load(fh)
flags=cfg.get("target",{}).get("x86_64-unknown-linux-gnu",{}).get("rustflags",[])
words=[str(w) for w in flags]
out,skip=[],False
for w in words:
    if skip: skip=False; continue
    if w=="-C": skip=True; continue
    if w.startswith("target-cpu=") or w.startswith("target-feature="): continue
    out.append(w)
print(" ".join(out))
PY
)"
  fi
  printf '%s %s' "${RUSTFLAGS:-}" "$base -C target-cpu=x86-64-$level"
}
