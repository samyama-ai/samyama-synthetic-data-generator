# Reproducing the Samyama-SDG paper

The paper: *Samyama-SDG: A Declarative GraphQL @count and Regex/Ontology Synthetic
Data Compiler with O(1)-Memory Referential Integrity and Causal Ground Truth*,
[arXiv:2611.11295](https://arxiv.org/abs/2611.11295). Its counts and statistics are
outputs of this repository at a fixed seed, so they can be regenerated exactly; its
timings can only be re-measured.

## Quick check (no API keys, no network, about 15 seconds after the build)

```bash
git clone https://github.com/samyama-ai/samyama-synthetic-data-generator.git
cd samyama-synthetic-data-generator
pip install numpy==2.5.4 pyyaml==6.0.3   # or point PYTHON= at an interpreter that has them
./run.sh
```

`run.sh` needs Linux with `bash` and GNU coreutils (`sha256sum`), a Rust toolchain
(`cargo`), Python 3.10+ with `numpy` and `pyyaml`, and about 2.5 GB free in the
temporary directory (the 5,000,000-row CSV + graph run writes about 2 GB, deleted as
it goes). The first run also compiles `sdg-rs` (about a minute). It:

1. checks the inputs (schemas, data dictionary, telecom configs, the GEANT 2012
   topology, the vendored vocabulary builds, the Adult spec and ledger, and
   `expected_numbers.json`) against [`SHA256SUMS`](SHA256SUMS), so a changed input
   is caught before anything runs;
2. builds `sdg-rs` with `cargo build --release --locked`;
3. generates Health Clinic at 100,000 rows and at 1,000,000 rows with
   `sdg-rs schema ... --dictionary configs/schemas/dictionary.yaml` and checks each
   with `sdg-rs validate-schema`, which writes the foreign-key degree statistics and
   conformance counts;
4. runs `sdg-rs bench` (1x, 10x, 100x, 1000x, 5000x) for Health Clinic in CSV and in
   CSV + graph mode, and for E-Commerce and University in CSV mode;
5. runs the telecom pack on `small.yaml` and `large.yaml` in Rust (`sdg-rs generate`
   / `validate`) and in Python (`python -m sdg.cli generate` / `validate`), with the
   vocabularies and topology taken from `tests/fixtures/`;
6. compares everything with [`expected_numbers.json`](expected_numbers.json) and
   fails unless every count and statistic matches exactly. It then prints the
   re-measured timings next to the paper's.

All runs use the default seed `20261019`, the seed the paper reports.

| Input | Command | Paper number it checks |
|---|---|---|
| `configs/schemas/health_clinic.graphql`, `dictionary.yaml` (scale 100) | `schema` + `validate-schema` | Table II: coverage, p90, max in-degree, Gini for all four foreign keys; caption's 100,000 rows / 115,000 edges |
| same, scale 1000 | `schema` + `validate-schema` | Q2: 0 conformance errors over 1,000,000 rows, 1,150,000 foreign keys, 450,000 regex attributes, 900,000 `@after` constraints |
| `health_clinic.graphql`, `ecommerce.graphql`, `university.graphql` | `bench` | Table I: Total Rows and Graph Edges for every row (time, throughput and RSS re-measured only) |
| `configs/telecom/small.yaml`, `large.yaml`, `tests/fixtures/Geant2012.graphml`, `tests/fixtures/ontology-build/` | `generate` + `validate`, Rust and Python | Table III: 70 / 350 faults, 40 / 200 scored eval incidents, 0 conformance errors in both implementations (also the alarm counts and Python RCA-baseline scores recorded with the paper's runs) |
| `examples/adult_e2e/adult.fitted.graphql`, `ledger.json`, UCI Adult (only with `--with-adult`) | `examples/adult_e2e/run.sh` | Table IV and the Q5 text: 21 numbers (TSTR / TRTR AUCs, ratio, pairwise gaps, MIA AUCs, exact-match rates, distances, row counts) |

## Table IV (`./run.sh --with-adult`)

```bash
pip install numpy==2.5.4 scipy==1.18.1 scikit-learn==1.9.1 pyyaml==6.0.3
./run.sh --with-adult           # adds 4 to 8 minutes
```

This also runs [`examples/adult_e2e/run.sh`](examples/adult_e2e/run.sh): it downloads
UCI Adult (not vendored), checks `adult.data` and `adult.test` against the SHA-256
values written into `run.sh`, generates 32,561 rows from the committed DP-fitted spec
(`--seed 1`), evaluates them with `sdg-eval` (`--seed 20261113`), and compares the 21
numbers with the paper at the precision the paper prints them. The example rewrites
`examples/adult_e2e/report.md`; `git diff` shows whether it changed. The versions
above are the ones `uv.lock` pins for Python 3.12; with them, on Python 3.12, the whole
report came out identical to the paper's. Other scikit-learn versions were not checked.

## Pins

- **Code.** arXiv v1 used commit `359df68` (release v2.0.0); v2 used `b99ac69`
  (tag `v2.1.0`, which adds the Adult example). The commits after them add new
  features without changing these outputs: the files generated for Table II, the
  1,000,000-row check, E-Commerce and University at 1000x, Health Clinic CSV + graph
  at 1x and both Rust telecom runs hash identically at `359df68`, `b99ac69` and
  `9e9eb75` (v2.2.0), and the Python telecom code is the same at all three.
- **Data.** Every number above is a function of the inputs and the seed:
  `20261019` for Tables I-III, `1` (generation) and `20261113` (evaluation) for
  Table IV. Inputs are pinned by `SHA256SUMS`; the downloaded Adult files by the two
  checksums in `run.sh`.
- **Dependencies.** Rust crates by `Cargo.lock` (`--locked`); Python packages by
  `uv.lock`.

## What the quick check does not re-run

- **Timings and memory.** Table I's wall time, throughput and peak RSS, Table III's
  milliseconds and speedups, and the throughput / memory figure are measurements of
  one machine (the paper reports 16 Rayon threads). `run.sh` re-measures and prints them
  but does not compare them. Peak RSS is read from Linux `/proc/self/status`
  (`VmHWM`), a high-water mark across the scales of one `bench` run.
- **Table IV**, unless `--with-adult` is given, because it needs the network and
  scikit-learn. The differentially private fitting step that produced
  `adult.fitted.graphql` and `ledger.json` is not part of this repository; those two
  files are committed and pinned, so everything downstream of them is reproducible.
- **The figures** are drawn from the same numbers in the paper's source, not here.
- **The test suites** (`cargo test`, `pytest`) are separate from this check.
