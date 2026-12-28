#!/usr/bin/env bash
# Reproduce the numbers in the Samyama-SDG paper (arXiv:2611.11295) from this
# repository: Tables I-III and the Q2 conformance counts. No API keys,
# no network, fixed seed (20261019). Needs a Rust toolchain and Python 3.10+
# with numpy and pyyaml. `./run.sh --with-adult` also re-runs Table IV, which
# downloads UCI Adult and needs scipy and scikit-learn. See REPRODUCIBILITY.md
# for what this does and does not re-run.
set -euo pipefail
cd "$(dirname "$0")"

WITH_ADULT=0
case "${1:-}" in
    "") ;;
    --with-adult) WITH_ADULT=1 ;;
    *) echo "usage: $0 [--with-adult]" >&2; exit 2 ;;
esac

PY="${PYTHON:-python3}"
export PYTHONDONTWRITEBYTECODE=1
BIN="${CARGO_TARGET_DIR:-target}/release/sdg-rs"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

ONTO=tests/fixtures/ontology-build
TOPO=tests/fixtures/Geant2012.graphml
DICT=configs/schemas/dictionary.yaml

# Run a step quietly; on failure show its output and stop.
quiet() { "$@" > "$WORK/step.log" 2>&1 || { cat "$WORK/step.log" >&2; echo "FAILED: $*" >&2; exit 1; }; }

if ! "$PY" -c 'import numpy, yaml' 2>/dev/null; then
    echo "error: $PY needs numpy and pyyaml (pip install numpy pyyaml), or set PYTHON=..." >&2
    exit 2
fi
if [ "$WITH_ADULT" = 1 ] && ! "$PY" -c 'import scipy, sklearn' 2>/dev/null; then
    echo "error: --with-adult needs scipy and scikit-learn in $PY (pip install '.[eval]')" >&2
    exit 2
fi

echo "1/6  checking the inputs against SHA256SUMS"
sha256sum -c --quiet SHA256SUMS

echo "2/6  building sdg-rs (cargo build --release --locked)"
cargo build --release --locked -q

echo "3/6  Health Clinic at 100,000 rows (Table II) and 1,000,000 rows (Q2 conformance)"
for scale in 100 1000; do
    quiet "$BIN" schema configs/schemas/health_clinic.graphql --dictionary "$DICT" \
        --scale "$scale" --format csv --out "$WORK/hc_$scale"
    quiet "$BIN" validate-schema configs/schemas/health_clinic.graphql "$WORK/hc_$scale" \
        --dictionary "$DICT" --scale "$scale"
done
mv "$WORK/hc_1000/realism.json" "$WORK/hc_1000_realism.json"
rm -rf "$WORK/hc_1000"

echo "4/6  multi-scale runs, 1x to 5000x (Table I; up to 5,000,000 rows each)"
for spec in health_clinic:csv health_clinic:both ecommerce:csv university:csv; do
    schema="${spec%%:*}"; fmt="${spec##*:}"
    TMPDIR="$WORK" quiet "$BIN" bench "configs/schemas/$schema.graphql" --format "$fmt" \
        --out-json "$WORK/bench_${schema}_${fmt}.json"
done

echo "5/6  telecom pack on GEANT 2012, Rust and Python (Table III)"
ms_since() { echo $(( ($(date +%s%N) - $1) / 1000000 )); }
for cfg in small large; do
    t0=$(date +%s%N)
    quiet "$BIN" generate "configs/telecom/$cfg.yaml" --ontologies "$ONTO" --topology "$TOPO" \
        --out "$WORK/tel_rs_$cfg"
    ms_since "$t0" > "$WORK/tel_rs_$cfg.ms"
    quiet "$BIN" validate "$WORK/tel_rs_$cfg"
    t0=$(date +%s%N)
    PYTHONPATH=src quiet "$PY" -m sdg.cli generate "configs/telecom/$cfg.yaml" \
        --ontologies "$ONTO" --topology "$TOPO" --out "$WORK/tel_py_$cfg"
    ms_since "$t0" > "$WORK/tel_py_$cfg.ms"
    PYTHONPATH=src quiet "$PY" -m sdg.cli validate "$WORK/tel_py_$cfg"
done

if [ "$WITH_ADULT" = 1 ]; then
    echo "6/6  UCI Adult fit-generate-audit (Table IV; downloads UCI Adult, several minutes)"
    quiet examples/adult_e2e/fetch.sh
    (cd examples/adult_e2e/data && sha256sum -c --quiet) <<'SUMS'
5b00264637dbfec36bdeaab5676b0b309ff9eb788d63554ca0a249491c86603d  adult.data
a2a9044bc167a35b2361efbabec64e89d69ce82d9790d2980119aac5fd7e9c05  adult.test
SUMS
    # the example calls `python3`; put the chosen interpreter first on PATH
    PATH="$(dirname "$(command -v "$PY")"):$PATH" quiet examples/adult_e2e/run.sh
    cp examples/adult_e2e/work/report.json "$WORK/adult_report.json"
else
    echo "6/6  Table IV skipped (needs network and scikit-learn; run ./run.sh --with-adult)"
fi

echo
"$PY" - "$WORK" <<'EOF'
import json, sys
from pathlib import Path

work = Path(sys.argv[1])
exp = json.loads(Path("expected_numbers.json").read_text())
load = lambda p: json.loads((work / p).read_text())
bad = []

def check(name, got, want):
    if isinstance(got, dict) and isinstance(want, dict):
        for k in want:
            check(f"{name} {k}", got.get(k), want[k])
    elif got != want:
        bad.append(f"{name}: got {got!r}, paper has {want!r}")

# Table II and the 100k / 1M conformance counts
hc = load("hc_100/realism.json")
t2 = exp["table2_health_clinic_100k"]
check("Table II summary", hc["summary"], t2["summary"])
for edge, want in t2["fk_degree_realism"].items():
    check(f"Table II {edge}", hc["fk_degree_realism"].get(edge), want)
check("1M conformance", load("hc_1000_realism.json")["summary"], exp["conformance_health_clinic_1m"])

# Table I: rows and edges per scale are compared; time and memory are re-measured only
print("Re-measured, not compared (this machine; the paper's value in brackets):")
print(f"  {'Table I run':<34}{'wall ms':>18}{'peak RSS MiB':>18}")
for t in exp["table1_counts"]:
    runs = load(f"bench_{t['schema'].removesuffix('.graphql')}_{t['format']}.json")["runs"]
    for want, got in zip(t["runs"], runs, strict=True):
        tag = f"{t['schema']} {t['format']} {want['scale']}x"
        check(f"Table I {tag} rows", got["total_records"], want["total_records"])
        check(f"Table I {tag} edges", got["total_edges"], want["total_edges"])
        ms = f"{got['duration_ms']:.2f} [{want['paper_ms']:.2f}]"
        rss = f"{got['peak_rss_kib'] / 1024:.1f} [{want['paper_rss_mib']:.1f}]"
        print(f"  {tag:<34}{ms:>18}{rss:>18}")

# Table III: faults, scored incidents, alarms, conformance (Rust and Python)
print(f"  {'Table III run':<34}{'Rust ms':>18}{'Python ms':>18}")
for cfg, want in exp["table3_telecom"].items():
    rs = load(f"tel_rs_{cfg}/realism.json")["summary"]
    py = load(f"tel_py_{cfg}/realism.json")["summary"]
    check(f"Table III {cfg} Rust", {k: rs.get(k) for k in want["rust"]}, want["rust"])
    check(f"Table III {cfg} Python", {k: py.get(k) for k in want["python"]}, want["python"])
    r_ms = f"{int((work / f'tel_rs_{cfg}.ms').read_text())} [{want['paper_rust_ms']:.2f}]"
    p_ms = f"{int((work / f'tel_py_{cfg}.ms').read_text())} [{want['paper_python_ms']:.2f}]"
    print(f"  {'telecom ' + cfg + '.yaml':<34}{r_ms:>18}{p_ms:>18}")
print()

# Table IV (only with --with-adult): compared at the precision the paper prints
if (work / "adult_report.json").exists():
    rep = load("adult_report.json")
    for path, (want, places) in exp["table4_adult"].items():
        got = rep
        for part in path.split("."):
            got = got[part]
        check(f"Table IV {path}", round(got, places), want)

if bad:
    sys.stdout.flush()
    print("MISMATCH: the regenerated numbers differ from the paper's:", file=sys.stderr)
    for line in bad:
        print("  " + line, file=sys.stderr)
    sys.exit(1)
print("OK: Table I row/edge counts, Table II, the 1M-row conformance counts and the "
      "Table III counts regenerate exactly.")
if (work / "adult_report.json").exists():
    print("OK: the 21 Q5 numbers (Table IV and its text) regenerate at the paper's precision.")
EOF
