#!/bin/sh
# Measure LLVM source-based line coverage for Dots ACP (v1, v2, and full crate)
# and optionally enforce the >= 95% coverage gate for ACP v1 and ACP v2 scopes.
#
# Uses the Rust toolchain's built-in `llvm-tools` component (no external crates).
set -eu

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd -P)
cd "$SCRIPT_DIR"

THRESHOLD=${COVERAGE_THRESHOLD:-95.0}
ENFORCE=0
SHOW_UNCOVERED=0
OFFLINE_FLAG="--offline"
FEATURES=""

while [ "$#" -gt 0 ]; do
    case "$1" in
        --enforce) ENFORCE=1 ;;
        --show-uncovered) SHOW_UNCOVERED=1 ;;
        --online) OFFLINE_FLAG="" ;;
        --daily-usage) FEATURES="--features daily-usage" ;;
        --threshold)
            shift
            THRESHOLD="$1"
            ;;
        -h|--help)
            cat <<'EOF'
Usage: ./rust/check-coverage.sh [OPTIONS]

Options:
  --enforce           Exit non-zero if ACP v1 or ACP v2 coverage is below threshold
  --threshold N       Minimum line coverage percentage (default: 95.0)
  --show-uncovered    Print uncovered line numbers for v1 and v2 source files
  --daily-usage       Include opt-in `daily-usage` feature tests
  --online            Omit `--offline` when invoking cargo (for CI runners)
EOF
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 2
            ;;
    esac
    shift
done

SYSROOT=$(rustc --print sysroot)
HOST=$(rustc -vV | awk '/^host:/ { print $2 }')
LLVM_BIN="$SYSROOT/lib/rustlib/$HOST/bin"
LLVM_PROFDATA="$LLVM_BIN/llvm-profdata"
LLVM_COV="$LLVM_BIN/llvm-cov"

if [ ! -x "$LLVM_PROFDATA" ] || [ ! -x "$LLVM_COV" ]; then
    echo "Missing rustup llvm-tools component ($LLVM_BIN)." >&2
    echo "Install it with: rustup component add llvm-tools" >&2
    exit 1
fi

COV_TARGET="${CARGO_TARGET_DIR:-$SCRIPT_DIR/target}/coverage"
PROF_DIR="$COV_TARGET/profraw"
rm -rf "$PROF_DIR"
mkdir -p "$PROF_DIR"

export CARGO_TARGET_DIR="$COV_TARGET"
export RUSTFLAGS="-C instrument-coverage"
export LLVM_PROFILE_FILE="$PROF_DIR/dots-acp-%p-%m.profraw"

# Build test binaries and capture exact executable paths.
ARTIFACTS="$PROF_DIR/artifacts.jsonl"
# shellcheck disable=SC2086
cargo test --locked $OFFLINE_FLAG $FEATURES --all-targets --no-run --message-format=json > "$ARTIFACTS"

# Run the test suite (default targets; plus daily-usage tests when enabled).
# shellcheck disable=SC2086
cargo test --locked $OFFLINE_FLAG $FEATURES --all-targets

"$LLVM_PROFDATA" merge -sparse "$PROF_DIR"/*.profraw -o "$PROF_DIR/merged.profdata"

python3 - "$SCRIPT_DIR" "$LLVM_COV" "$PROF_DIR/merged.profdata" "$ARTIFACTS" "$THRESHOLD" "$ENFORCE" "$SHOW_UNCOVERED" <<'PY'
import json
import os
import subprocess
import sys
from pathlib import Path

rust_dir = Path(sys.argv[1]).resolve()
llvm_cov = sys.argv[2]
profdata = sys.argv[3]
artifacts_path = Path(sys.argv[4])
threshold = float(sys.argv[5])
enforce = sys.argv[6] == "1"
show_uncovered = sys.argv[7] == "1"

objects = []
seen = set()
for line in artifacts_path.read_text().splitlines():
    try:
        msg = json.loads(line)
    except json.JSONDecodeError:
        continue
    if msg.get("reason") != "compiler-artifact":
        continue
    exe = msg.get("executable")
    if exe and os.path.exists(exe) and exe not in seen:
        # Exclude example binaries that are not executed by cargo test
        target_kinds = msg.get("target", {}).get("kind", [])
        if "example" in target_kinds:
            continue
        seen.add(exe)
        objects.append(exe)

if not objects:
    print("No instrumented test executables found.", file=sys.stderr)
    sys.exit(1)

cmd = [
    llvm_cov,
    "export",
    "--instr-profile=" + profdata,
    "--ignore-filename-regex=(/.cargo/|/rustc/|/tests/|/examples/|/target/)",
]
for idx, obj in enumerate(objects):
    if idx == 0:
        cmd.append(obj)
    else:
        cmd.extend(["--object", obj])

proc = subprocess.run(cmd, capture_output=True, text=True, check=True)
data = json.loads(proc.stdout)

src_root = (rust_dir / "src").resolve()
files = {}
for datum in data.get("data", []):
    for f in datum.get("files", []):
        p = Path(f["filename"]).resolve()
        try:
            rel = str(p.relative_to(src_root))
        except ValueError:
            continue
        summary = f["summary"]["lines"]
        segments = f.get("segments", [])
        # Extract uncovered line numbers from segments
        line_hits = {}
        for seg in segments:
            # seg: [line, col, count, hasCount, isRegionEntry, isGapRegion]
            ln, count, has_count = seg[0], seg[2], seg[3]
            is_gap = seg[5] if len(seg) > 5 else False
            if has_count and not is_gap:
                line_hits[ln] = max(line_hits.get(ln, 0), count)
        uncovered = sorted(ln for ln, c in line_hits.items() if c == 0)
        files[rel] = {
            "covered": summary["covered"],
            "count": summary["count"],
            "percent": summary["percent"],
            "uncovered": uncovered,
        }

V1_SCOPE = [
    "router.rs",
    "server.rs",
    "rpc.rs",
    "history.rs",
    "turn.rs",
    "prompt.rs",
    "framing.rs",
    "recovery.rs",
    "mcp.rs",
]
V2_SCOPE = [
    "router.rs",
    "v2.rs",
    "v2_history.rs",
    "prompt.rs",
    "rpc.rs",
    "mcp.rs",
]

def summarize(scope_files):
    cov = sum(files[f]["covered"] for f in scope_files if f in files)
    tot = sum(files[f]["count"] for f in scope_files if f in files)
    pct = (100.0 * cov / tot) if tot else 100.0
    return cov, tot, pct

print("=== Dots ACP Rust Line Coverage (LLVM source-based) ===")
print(f"{'File':22s} {'Covered':>8s} {'Total':>8s} {'Percent':>9s}  Scope")
print("-" * 64)
for name in sorted(files):
    info = files[name]
    tags = []
    if name in V1_SCOPE:
        tags.append("v1")
    if name in V2_SCOPE:
        tags.append("v2")
    tag_str = ",".join(tags) if tags else "infra"
    print(f"{name:22s} {info['covered']:8d} {info['count']:8d} {info['percent']:8.2f}%  {tag_str}")

v1_cov, v1_tot, v1_pct = summarize(V1_SCOPE)
v2_cov, v2_tot, v2_pct = summarize(V2_SCOPE)
all_cov, all_tot, all_pct = summarize(sorted(files))

print("-" * 64)
print(f"{'ACP v1 Scope':22s} {v1_cov:8d} {v1_tot:8d} {v1_pct:8.2f}%  target >= {threshold:.1f}%")
print(f"{'ACP v2 Scope':22s} {v2_cov:8d} {v2_tot:8d} {v2_pct:8.2f}%  target >= {threshold:.1f}%")
print(f"{'All rust/src/*.rs':22s} {all_cov:8d} {all_tot:8d} {all_pct:8.2f}%")

if show_uncovered:
    print("\n=== Uncovered Lines in v1 & v2 Scope ===")
    for name in sorted(set(V1_SCOPE) | set(V2_SCOPE)):
        if name in files and files[name]["uncovered"]:
            lines = files[name]["uncovered"]
            # Compress contiguous ranges
            ranges = []
            start = prev = lines[0]
            for ln in lines[1:]:
                if ln == prev + 1:
                    prev = ln
                else:
                    ranges.append(f"{start}" if start == prev else f"{start}-{prev}")
                    start = prev = ln
            ranges.append(f"{start}" if start == prev else f"{start}-{prev}")
            print(f"  {name} ({files[name]['percent']:.2f}%): {', '.join(ranges)}")

failed = False
if enforce:
    if v1_pct < threshold:
        print(f"COVERAGE GATE FAILED: ACP v1 scope {v1_pct:.2f}% < {threshold:.1f}%", file=sys.stderr)
        failed = True
    if v2_pct < threshold:
        print(f"COVERAGE GATE FAILED: ACP v2 scope {v2_pct:.2f}% < {threshold:.1f}%", file=sys.stderr)
        failed = True
    if not failed:
        print(f"COVERAGE GATE PASSED: v1={v1_pct:.2f}% (>= {threshold:.1f}%), v2={v2_pct:.2f}% (>= {threshold:.1f}%)")
sys.exit(1 if failed else 0)
PY
