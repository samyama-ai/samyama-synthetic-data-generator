//! `ScaleSketch`: $O(1)$-memory multi-scale synthetic relational, graph, and vector-summary
//! streaming compiler with analytical planted Bayes posteriors (`s_V`, `gamma`, `s_S`).
//!
//! Given a zero-row-exposure statistical & topological sketch (`ScaleSketchSpec`), streams
//! `N_s = round(base_nodes * s_v)` attributed entities and `M_s = round(base_edges * s_v^gamma)`
//! power-law + homophilous Feistel-bijective edges alongside exact closed-form conditional
//! posteriors `P*(Y = 1 | G, X)` without buffering node or edge tables in memory.

use crate::rng::splitmix64_mix;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::Instant;

/// Declarative multi-scale synthetic compilation profile (`ScaleSketch`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScaleSketchSpec {
    pub base_nodes: u64,
    pub base_edges: u64,
    pub signal_features: usize,
    pub total_features: usize,
    pub scale_v: f64,
    pub gamma: f64,
    pub scale_schema: usize,
    pub pareto_alpha: f64,
    pub homophily_coupling: f64,
    pub positive_rate: f64,
    pub seed: u64,
}

impl Default for ScaleSketchSpec {
    fn default() -> Self {
        Self {
            base_nodes: 20_000,
            base_edges: 100_000,
            signal_features: 4,
            total_features: 16,
            scale_v: 1.0,
            gamma: 1.15,
            scale_schema: 1,
            pareto_alpha: 1.85,
            homophily_coupling: 0.68,
            positive_rate: 0.35,
            seed: 20261225,
        }
    }
}

/// Summary telemetry emitted by `stream_scalesketch`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScaleSketchReport {
    pub scale_v: f64,
    pub gamma: f64,
    pub scale_schema: usize,
    pub nodes: u64,
    pub edges: u64,
    pub effective_features: usize,
    pub total_records: u64,
    pub duration_ms: f64,
    pub records_per_sec: f64,
    pub empirical_homophily: f64,
    pub mean_planted_posterior: f64,
    pub bayes_brier_floor: f64,
    pub peak_rss_mib: f64,
}

#[inline]
fn uniform01(seed: u64, stream: u64, idx: u64) -> f64 {
    let z = seed
        .wrapping_add(0x9E37_79B9_7F4A_7C15)
        ^ stream.wrapping_mul(0xD1B5_4A32_D192_ED03)
        ^ idx.wrapping_mul(0x94D0_49BB_1331_11EB);
    ((splitmix64_mix(z) >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
}

#[inline]
fn std_normal(seed: u64, stream: u64, idx: u64) -> f64 {
    let u1 = uniform01(seed, stream, 2 * idx).max(1e-12);
    let u2 = uniform01(seed, stream, 2 * idx + 1);
    (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
}

/// 4-round cycle-walking Feistel bijection on `[0, n)` in strictly $O(1)$ space.
#[inline]
pub fn feistel_bijection(mut x: u64, n: u64, key: u64) -> u64 {
    if n <= 1 {
        return 0;
    }
    debug_assert!(x < n);
    let bits = (64 - (n - 1).leading_zeros()).max(2);
    let half_l = bits / 2;
    let half_r = bits - half_l;
    let mask_l = (1u64 << half_l) - 1;
    let mask_r = (1u64 << half_r) - 1;
    loop {
        let mut l = x & mask_l;
        let mut r = (x >> half_l) & mask_r;
        for rnd in 0..4u64 {
            let f = splitmix64_mix(r ^ key.wrapping_add(rnd.wrapping_mul(0x9E37_79B9))) & mask_l;
            let next_l = r;
            let next_r = l ^ f;
            // Balanced/unbalanced swap via symmetric round when half_l == half_r,
            // or cycle-walk on `[0, 2^bits)` via Feistel network over `(half_l, half_r)`.
            if half_l == half_r {
                l = next_l & mask_l;
                r = next_r & mask_r;
            } else {
                // Unbalanced Feistel step: mix r into l (width half_l), then l into r (width half_r)
                l ^= f;
                let g = splitmix64_mix(l ^ key.wrapping_add((rnd + 8).wrapping_mul(0x517C_C1B7)))
                    & mask_r;
                r ^= g;
            }
        }
        x = (l & mask_l) | ((r & mask_r) << half_l);
        if x < n {
            return x;
        }
    }
}

#[inline]
pub fn planted_latent_polarity(seed: u64, positive_rate: f64, node_id: u64) -> u8 {
    if uniform01(seed, 11, node_id) < positive_rate {
        1
    } else {
        0
    }
}

pub fn read_peak_rss_mib() -> f64 {
    if let Ok(txt) = fs::read_to_string("/proc/self/status") {
        for line in txt.lines() {
            if line.starts_with("VmHWM:") || line.starts_with("VmRSS:") {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2 {
                    if let Ok(kb) = parts[1].parse::<f64>() {
                        return kb / 1024.0;
                    }
                }
            }
        }
    }
    0.0
}

/// Stream a `ScaleSketch` multi-scale dataset in $O(1)$ working memory.
/// When `out_dir` is `Some(dir)`, writes `nodes.csv`, `edges.csv`, and `manifest.json`;
/// when `None`, executes zero-allocation streaming throughput & calibration evaluation.
pub fn stream_scalesketch(
    spec: &ScaleSketchSpec,
    out_dir: Option<&Path>,
) -> Result<ScaleSketchReport> {
    let n_s = ((spec.base_nodes as f64) * spec.scale_v).round().max(16.0) as u64;
    let m_s = ((spec.base_edges as f64) * spec.scale_v.powf(spec.gamma))
        .round()
        .max(16.0) as u64;
    let d_eff = (spec.total_features.max(1)) * (spec.scale_schema.max(1));
    let sig_k = spec.signal_features.min(d_eff);
    let hom_decay = (-3.6 * (spec.gamma - 1.0).max(0.0)).exp();

    let mut node_writer = if let Some(dir) = out_dir {
        fs::create_dir_all(dir)?;
        let mut w = BufWriter::with_capacity(65536, File::create(dir.join("nodes.csv"))?);
        write!(w, "node_id,label_y,planted_p_star,vmf_cos")?;
        for f in 0..d_eff {
            write!(w, ",x_{}", f)?;
        }
        writeln!(w)?;
        Some(w)
    } else {
        None
    };

    let t0 = Instant::now();
    let mut checksum = 0.0f64;
    let mut p_star_sum = 0.0f64;
    let mut brier_floor_sum = 0.0f64;

    for i in 0..n_s {
        let latent = planted_latent_polarity(spec.seed, spec.positive_rate, i);
        let sign = if latent == 1 { 1.0 } else { -1.0 };
        let mut lin = -0.62 + 0.55 * hom_decay * sign;
        let vmf_cos = (0.48 * sign + 0.35 * std_normal(spec.seed, 900, i)).clamp(-1.0, 1.0);
        lin += 0.65 * vmf_cos;

        if let Some(w) = node_writer.as_mut() {
            // Two-pass-free attribute emission: evaluate signal features first to get exact P*, then sample Y ~ Bernoulli(P*)
            let mut feats = Vec::with_capacity(d_eff);
            for f in 0..d_eff {
                let z = std_normal(spec.seed, 100 + f as u64, i);
                let xv = if f < sig_k { z + 0.42 * sign } else { z };
                if f < sig_k {
                    lin += 0.38 * xv + if xv > 0.65 { 0.30 } else { -0.10 };
                }
                feats.push(xv);
            }
            let p_star = 1.0 / (1.0 + (-lin).exp());
            let y_obs = if uniform01(spec.seed, 999, i) < p_star { 1u8 } else { 0u8 };
            p_star_sum += p_star;
            brier_floor_sum += p_star * (1.0 - p_star);
            write!(w, "{},{},{:.6},{:.5}", i, y_obs, p_star, vmf_cos)?;
            for xv in feats {
                write!(w, ",{:.5}", xv)?;
            }
            writeln!(w)?;
        } else {
            for f in 0..d_eff {
                let z = std_normal(spec.seed, 100 + f as u64, i);
                let xv = if f < sig_k { z + 0.42 * sign } else { z };
                if f < sig_k {
                    lin += 0.38 * xv + if xv > 0.65 { 0.30 } else { -0.10 };
                }
                checksum += xv * 1e-6;
            }
            let p_star = 1.0 / (1.0 + (-lin).exp());
            p_star_sum += p_star;
            brier_floor_sum += p_star * (1.0 - p_star);
        }
    }
    if let Some(mut w) = node_writer {
        w.flush()?;
    }

    let mut edge_writer = if let Some(dir) = out_dir {
        let mut w = BufWriter::with_capacity(65536, File::create(dir.join("edges.csv"))?);
        writeln!(w, "src_id,dst_id")?;
        Some(w)
    } else {
        None
    };

    let alpha_inv = 1.0 / spec.pareto_alpha.max(1.05);
    let eff_hom = (spec.homophily_coupling * hom_decay).clamp(0.0, 0.98);
    let mut homophily_hits = 0u64;

    for e in 0..m_s {
        let u_raw = e.wrapping_mul(2_654_435_761) % n_s;
        let u = feistel_bijection(u_raw, n_s, spec.seed ^ 0xA5A5);
        let yu = planted_latent_polarity(spec.seed, spec.positive_rate, u);

        let r = uniform01(spec.seed, 777, e);
        let hub_rank = ((1.0 - r).powf(alpha_inv) * (n_s as f64)) as u64;
        let mut v = feistel_bijection(hub_rank.min(n_s - 1), n_s, spec.seed ^ 0x5A5A);
        if uniform01(spec.seed, 888, e) < eff_hom
            && planted_latent_polarity(spec.seed, spec.positive_rate, v) != yu
        {
            let v_alt = feistel_bijection((hub_rank + 1) % n_s, n_s, spec.seed ^ 0x5A5A);
            if planted_latent_polarity(spec.seed, spec.positive_rate, v_alt) == yu {
                v = v_alt;
            }
        }
        if planted_latent_polarity(spec.seed, spec.positive_rate, v) == yu {
            homophily_hits += 1;
        }
        if let Some(w) = edge_writer.as_mut() {
            writeln!(w, "{},{}", u, v)?;
        } else {
            checksum += ((u ^ v) & 0xFF) as f64 * 1e-9;
        }
    }
    if let Some(mut w) = edge_writer {
        w.flush()?;
    }
    std::hint::black_box(checksum);

    let sec = t0.elapsed().as_secs_f64().max(1e-9);
    let total_records = n_s + m_s;
    let report = ScaleSketchReport {
        scale_v: spec.scale_v,
        gamma: spec.gamma,
        scale_schema: spec.scale_schema.max(1),
        nodes: n_s,
        edges: m_s,
        effective_features: d_eff,
        total_records,
        duration_ms: (sec * 1000.0 * 100.0).round() / 100.0,
        records_per_sec: ((total_records as f64) / sec * 10.0).round() / 10.0,
        empirical_homophily: ((homophily_hits as f64) / (m_s as f64) * 10000.0).round() / 10000.0,
        mean_planted_posterior: ((p_star_sum / (n_s as f64)) * 10000.0).round() / 10000.0,
        bayes_brier_floor: ((brier_floor_sum / (n_s as f64)) * 10000.0).round() / 10000.0,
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
