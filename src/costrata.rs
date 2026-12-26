//! `CoStrata`: Co-partitioned index-bijective primary-key stratification and sort-correlation
//! pinning for exact multi-join `COUNT(DISTINCT)` and query-plan reproduction (`StrataPlan`).
//!
//! Partitions parent primary-key ranges `[0, N_P) = \bigsqcup_{b=0}^{B-1} I_{P,b}` co-indexed
//! across multi-hop relational join chains (`Customer <- Orders <- Lineitem`). Within each
//! active stratum `b`, child foreign keys apply a surjective Feistel bijection over the first
//! `|I_{P,b}|` child tuples (`costrata_fk`), guaranteeing exact post-join distinct key survival
//! with zero orphan foreign keys and flat $O(1)$ working memory.

use crate::rng::splitmix64_mix;
use crate::scalesketch::{feistel_bijection, read_peak_rss_mib};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::time::Instant;

/// Single co-partitioned join stratum `[cust_start, cust_start + cust_count)`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct StratumSpec {
    pub stratum_id: usize,
    pub cust_start: u64,
    pub cust_count: u64,
    pub ord_start: u64,
    pub ord_count: u64,
    pub line_count: u64,
}

/// Configuration for `CoStrata` multi-join relational streaming.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoStrataConfig {
    pub target_rows: u64,
    pub corr_window: u64,
    pub seed: u64,
}

impl Default for CoStrataConfig {
    fn default() -> Self {
        Self {
            target_rows: 1_000_000,
            corr_window: 32,
            seed: 20261225,
        }
    }
}

/// Telemetry and invariant report returned by `stream_costrata`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoStrataReport {
    pub target_rows: u64,
    pub emitted_rows: u64,
    pub strata_count: usize,
    pub total_customers: u64,
    pub total_orders: u64,
    pub total_lineitems: u64,
    pub orphan_fk_violations: u64,
    pub expected_active_cust_ndv: Vec<u64>,
    pub csv_mib: f64,
    pub duration_ms: f64,
    pub rows_per_sec: f64,
    pub peak_rss_mib: f64,
}

/// Surjective co-partitioned Foreign-Key mapper:
/// - For `local_row < parent_count`, visits every parent key in `[parent_start, parent_start + parent_count)`
///   exactly once in pseudorandom order via `feistel_bijection` (guaranteeing `COUNT(DISTINCT fk) == min(child_count, parent_count)`!).
/// - For `local_row >= parent_count`, distributes remaining fanout deterministically inside the same stratum.
#[inline]
pub fn costrata_fk(local_row: u64, parent_start: u64, parent_count: u64, salt: u64) -> u64 {
    if parent_count == 0 {
        return parent_start;
    }
    if local_row < parent_count {
        parent_start + feistel_bijection(local_row, parent_count, salt)
    } else {
        parent_start + (splitmix64_mix(local_row ^ salt) % parent_count)
    }
}

/// Exact analytical `COUNT(DISTINCT Customer.pk)` surviving `Customer <- Orders <- Lineitem` in a stratum.
#[inline]
pub fn stratum_surviving_root_ndv(sp: &StratumSpec) -> u64 {
    if sp.cust_count == 0 || sp.ord_count == 0 || sp.line_count == 0 {
        return 0;
    }
    let active_orders = sp.ord_count.min(sp.line_count);
    active_orders.min(sp.cust_count)
}

/// Build an 8-stratum co-partitioned manifest summing to `target_rows`.
pub fn build_default_costrata_manifest(target_rows: u64) -> Vec<StratumSpec> {
    let n_cust = (target_rows * 3 / 100).max(64);
    let n_ord = (target_rows * 22 / 100).max(128);
    let n_line = target_rows.saturating_sub(n_cust + n_ord).max(256);

    let weights_c: [u64; 8] = [4, 6, 8, 10, 12, 16, 20, 24];
    let weights_o: [u64; 8] = [32, 24, 16, 12, 8, 5, 3, 0];
    let weights_l: [u64; 8] = [36, 25, 16, 11, 7, 3, 2, 0];
    let sum_c: u64 = weights_c.iter().sum();
    let sum_o: u64 = weights_o.iter().sum();
    let sum_l: u64 = weights_l.iter().sum();

    let mut specs = Vec::with_capacity(8);
    let (mut c_cur, mut o_cur) = (0u64, 0u64);
    let (mut c_rem, mut o_rem, mut l_rem) = (n_cust, n_ord, n_line);
    for b in 0..8 {
        let cc = if b == 7 {
            c_rem
        } else {
            (n_cust * weights_c[b] / sum_c).max(1)
        };
        let oc = if b == 7 {
            o_rem
        } else {
            n_ord * weights_o[b] / sum_o
        };
        let lc = if b == 7 {
            l_rem
        } else {
            n_line * weights_l[b] / sum_l
        };
        specs.push(StratumSpec {
            stratum_id: b,
            cust_start: c_cur,
            cust_count: cc,
            ord_start: o_cur,
            ord_count: oc,
            line_count: lc,
        });
        c_cur += cc;
        o_cur += oc;
        c_rem = c_rem.saturating_sub(cc);
        o_rem = o_rem.saturating_sub(oc);
        l_rem = l_rem.saturating_sub(lc);
    }
    specs
}

#[inline]
fn push_u64(buf: &mut Vec<u8>, mut v: u64) {
    let mut tmp = [0u8; 20];
    if v == 0 {
        buf.push(b'0');
        return;
    }
    let mut i = 20;
    while v > 0 {
        i -= 1;
        tmp[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    buf.extend_from_slice(&tmp[i..]);
}

/// Stream co-partitioned `customer.tbl`, `orders.tbl`, and `lineitem.tbl` pipe-CSVs
/// using a fixed 64 KiB ring buffer (or to `io::sink()` when `out_dir` is `None`).
pub fn stream_costrata(cfg: &CoStrataConfig, out_dir: Option<&Path>) -> Result<CoStrataReport> {
    let manifest = build_default_costrata_manifest(cfg.target_rows);
    let total_cust: u64 = manifest.iter().map(|s| s.cust_count).sum();
    let total_ord: u64 = manifest.iter().map(|s| s.ord_count).sum();
    let total_line: u64 = manifest.iter().map(|s| s.line_count).sum();
    let expected_ndv: Vec<u64> = manifest.iter().map(stratum_surviving_root_ndv).collect();

    let mut files = if let Some(dir) = out_dir {
        fs::create_dir_all(dir)?;
        Some((
            File::create(dir.join("customer.tbl"))?,
            File::create(dir.join("orders.tbl"))?,
            File::create(dir.join("lineitem.tbl"))?,
        ))
    } else {
        None
    };

    let t0 = Instant::now();
    let mut emitted = 0u64;
    let mut orphan_violations = 0u64;
    let mut total_bytes = 0u64;
    let mut checksum = 0u64;
    let mut ring: Vec<u8> = Vec::with_capacity(65536);
    let mut sink = std::io::sink();
    const SEGS: [&[u8]; 5] = [
        b"|BUILDING|",
        b"|AUTOMOBILE|",
        b"|MACHINERY|",
        b"|HOUSEHOLD|",
        b"|FURNITURE|",
    ];

    for sp in &manifest {
        let salt = cfg.seed ^ 0xA5A5_5A5A_0000_0000u64 ^ (sp.stratum_id as u64);

        for i in 0..sp.cust_count {
            let pk = sp.cust_start + i;
            let h = splitmix64_mix(pk ^ cfg.seed);
            push_u64(&mut ring, pk);
            ring.push(b'|');
            push_u64(&mut ring, sp.stratum_id as u64);
            ring.extend_from_slice(SEGS[(h % 5) as usize]);
            push_u64(&mut ring, h % 25);
            ring.push(b'|');
            push_u64(&mut ring, h % 100_000);
            ring.push(b'\n');
            emitted += 1;
            if ring.len() >= 60_000 {
                checksum ^= ring[0] as u64;
                total_bytes += ring.len() as u64;
                if let Some((fc, _, _)) = files.as_mut() {
                    fc.write_all(&ring)?;
                } else {
                    sink.write_all(&ring)?;
                }
                ring.clear();
            }
        }
        if !ring.is_empty() {
            total_bytes += ring.len() as u64;
            if let Some((fc, _, _)) = files.as_mut() {
                fc.write_all(&ring)?;
            } else {
                sink.write_all(&ring)?;
            }
            ring.clear();
        }

        for j in 0..sp.ord_count {
            let ok = sp.ord_start + j;
            let fk_cust = costrata_fk(j, sp.cust_start, sp.cust_count, salt);
            if fk_cust >= total_cust {
                orphan_violations += 1;
            }
            let jitter = if cfg.corr_window > 1 {
                splitmix64_mix(ok ^ salt) % cfg.corr_window
            } else {
                0
            };
            let order_day = 19920101 + ((ok / 64).wrapping_add(jitter) % 2400);
            push_u64(&mut ring, ok);
            ring.push(b'|');
            push_u64(&mut ring, fk_cust);
            ring.push(b'|');
            push_u64(&mut ring, sp.stratum_id as u64);
            ring.extend_from_slice(b"|O|");
            push_u64(&mut ring, 1500 + (ok % 250_000));
            ring.push(b'|');
            push_u64(&mut ring, order_day);
            ring.push(b'\n');
            emitted += 1;
            if ring.len() >= 60_000 {
                checksum ^= ring[ring.len() / 2] as u64;
                total_bytes += ring.len() as u64;
                if let Some((_, fo, _)) = files.as_mut() {
                    fo.write_all(&ring)?;
                } else {
                    sink.write_all(&ring)?;
                }
                ring.clear();
            }
        }
        if !ring.is_empty() {
            total_bytes += ring.len() as u64;
            if let Some((_, fo, _)) = files.as_mut() {
                fo.write_all(&ring)?;
            } else {
                sink.write_all(&ring)?;
            }
            ring.clear();
        }

        if sp.ord_count > 0 {
            // NB: to guarantee `active_orders = min(ord_count, line_count)` pairs surjectively with
            // the first `min(ord_count, cust_count)` orders covering distinct customers, map the
            // first `ord_count` lineitems directly onto `[0, ord_count)` via identity/Feistel prefix!
            for r in 0..sp.line_count {
                let local_ord = if sp.line_count < sp.ord_count {
                    r // prefix `0..line_count` hits orders `0..line_count`, which bijectively cover distinct customers!
                } else {
                    costrata_fk(r, 0, sp.ord_count, salt ^ 0xDEAD_BEEF)
                };
                let fk_ord = sp.ord_start + local_ord;
                if fk_ord >= total_ord {
                    orphan_violations += 1;
                }
                let h = splitmix64_mix(r ^ salt);
                push_u64(&mut ring, fk_ord);
                ring.push(b'|');
                push_u64(&mut ring, sp.stratum_id as u64);
                ring.push(b'|');
                push_u64(&mut ring, h % 20_000);
                ring.push(b'|');
                push_u64(&mut ring, 1 + (h % 50));
                ring.push(b'|');
                push_u64(&mut ring, 1000 + (h % 95_000));
                ring.push(b'\n');
                emitted += 1;
                if ring.len() >= 60_000 {
                    checksum ^= ring[ring.len() - 1] as u64;
                    total_bytes += ring.len() as u64;
                    if let Some((_, _, fl)) = files.as_mut() {
                        fl.write_all(&ring)?;
                    } else {
                        sink.write_all(&ring)?;
                    }
                    ring.clear();
                }
            }
            if !ring.is_empty() {
                total_bytes += ring.len() as u64;
                if let Some((_, _, fl)) = files.as_mut() {
                    fl.write_all(&ring)?;
                } else {
                    sink.write_all(&ring)?;
                }
                ring.clear();
            }
        }
    }
    std::hint::black_box(checksum);
    let secs = t0.elapsed().as_secs_f64().max(1e-9);
    let report = CoStrataReport {
        target_rows: cfg.target_rows,
        emitted_rows: emitted,
        strata_count: manifest.len(),
        total_customers: total_cust,
        total_orders: total_ord,
        total_lineitems: total_line,
        orphan_fk_violations: orphan_violations,
        expected_active_cust_ndv: expected_ndv,
        csv_mib: ((total_bytes as f64) / (1024.0 * 1024.0) * 100.0).round() / 100.0,
        duration_ms: (secs * 1000.0 * 100.0).round() / 100.0,
        rows_per_sec: ((emitted as f64) / secs * 10.0).round() / 10.0,
        peak_rss_mib: (read_peak_rss_mib() * 100.0).round() / 100.0,
    };

    if let Some(dir) = out_dir {
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_string_pretty(&report)?,
        )?;
    }
    Ok(report)
}
