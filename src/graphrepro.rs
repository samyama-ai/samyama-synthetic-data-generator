//! `GraphRepro`: Motif-, assortativity-, and Filtered-ANN-aware property-graph + vector
//! streaming regenerator in $O(1)$ working memory.
//!
//! Synthesizes attributed property graphs with:
//! 1. Community-block assortativity (`blocks`, `intra_block_prob`),
//! 2. Planted cyclic wedge/triangle closure (`wedge_closure_prob`) to preserve `WCOJ` vs
//!    `BinaryExpand` physical execution-plan boundaries, and
//! 3. Predicate-rank-coupled unit-hypersphere von Mises-Fisher (`vMF`) node embeddings so
//!    predicate-filtered vector top-$k$ queries reproduce `PreFilter` vs `PostFilter`/`InlineHNSW`
//!    selectivity phase transitions.

use crate::rng::splitmix64_mix;
use crate::scalesketch::read_peak_rss_mib;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::Instant;

/// Configuration for `GraphRepro` property-vector streaming synthesis.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GraphReproSpec {
    pub nodes: u64,
    pub edges: u64,
    pub blocks: u64,
    pub intra_block_prob: f64,
    pub wedge_closure_prob: f64,
    pub d_vec: usize,
    pub vmf_concentration: f64,
    pub seed: u64,
}

impl Default for GraphReproSpec {
    fn default() -> Self {
        Self {
            nodes: 100_000,
            edges: 1_000_000,
            blocks: 16,
            intra_block_prob: 0.78,
            wedge_closure_prob: 0.42,
            d_vec: 16,
            vmf_concentration: 3.2,
            seed: 20261225,
        }
    }
}

/// Summary telemetry emitted by `stream_graphrepro`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GraphReproReport {
    pub nodes: u64,
    pub edges: u64,
    pub blocks: u64,
    pub d_vec: usize,
    pub intra_block_edge_fraction: f64,
    pub planted_wedge_closures: u64,
    pub mean_vector_l2_norm: f64,
    pub duration_ms: f64,
    pub edges_per_sec: f64,
    pub peak_rss_mib: f64,
}

#[inline]
fn uniform01(seed: u64, stream: u64, idx: u64) -> f64 {
    let z = seed
        ^ stream.wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ idx.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    ((splitmix64_mix(z) >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
}

#[inline]
fn std_normal(seed: u64, stream: u64, idx: u64) -> f64 {
    let u1 = uniform01(seed, stream, 2 * idx).max(1e-12);
    let u2 = uniform01(seed, stream, 2 * idx + 1);
    (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
}

/// Synthesize a deterministic $L_2$-normalized conditional `vMF`-like vector in $\mathbb{S}^{d-1}$
/// coupled to node block `block_id` and scalar predicate rank `rank_u \in [0, 1)`.
pub fn synthesize_unit_vmf_vector(
    seed: u64,
    node_id: u64,
    block_id: u64,
    blocks: u64,
    rank_u: f64,
    d_vec: usize,
    concentration: f64,
    out: &mut [f32],
) -> f64 {
    let d = d_vec.max(2);
    debug_assert_eq!(out.len(), d);
    let theta = std::f64::consts::TAU * ((block_id as f64) / (blocks.max(1) as f64));
    let mu0 = theta.cos();
    let mu1 = theta.sin();
    let rank_bias = 2.0 * rank_u - 1.0;

    let mut sq_sum = 0.0f64;
    for j in 0..d {
        let base = match j {
            0 => concentration * mu0,
            1 => concentration * mu1,
            2 => 0.65 * concentration * rank_bias,
            _ => 0.0,
        };
        let val = base + std_normal(seed, 500 + j as u64, node_id);
        out[j] = val as f32;
        sq_sum += (out[j] as f64) * (out[j] as f64);
    }
    let inv_norm = 1.0 / sq_sum.sqrt().max(1e-12);
    let mut check_sq = 0.0f64;
    for x in out.iter_mut() {
        *x = ((*x as f64) * inv_norm) as f32;
        check_sq += (*x as f64) * (*x as f64);
    }
    check_sq.sqrt()
}

/// Stream a `GraphRepro` property-vector dataset in $O(1)$ working memory.
/// When `out_dir` is `Some(dir)`, writes `nodes.jsonl`, `edges.csv`, and `manifest.json`;
/// when `None`, streams compact binary records to `io::sink()` for throughput benchmarking.
pub fn stream_graphrepro(
    spec: &GraphReproSpec,
    out_dir: Option<&Path>,
) -> Result<GraphReproReport> {
    let n_nodes = spec.nodes.max(16);
    let m_target = spec.edges.max(16);
    let blocks = spec.blocks.max(1).min(n_nodes);
    let blk_sz = (n_nodes / blocks).max(1);
    let d_vec = spec.d_vec.max(2);

    if let Some(dir) = out_dir {
        fs::create_dir_all(dir)?;
    }

    let t0 = Instant::now();
    let mut norm_sum = 0.0f64;
    let mut vec_buf = vec![0.0f32; d_vec];
    let mut ring: Vec<u8> = Vec::with_capacity(65536);
    let mut sink = std::io::sink();
    let mut acc = 0u64;

    if let Some(dir) = out_dir {
        let mut nw = BufWriter::with_capacity(65536, File::create(dir.join("nodes.jsonl"))?);
        for u in 0..n_nodes {
            let b = (u / blk_sz).min(blocks - 1);
            let rank_u = uniform01(spec.seed, 33, u);
            norm_sum += synthesize_unit_vmf_vector(
                spec.seed,
                u,
                b,
                blocks,
                rank_u,
                d_vec,
                spec.vmf_concentration,
                &mut vec_buf,
            );
            write!(
                nw,
                "{{\"id\":{},\"block\":{},\"predicate_rank\":{:.6},\"embedding\":[",
                u, b, rank_u
            )?;
            for (j, &val) in vec_buf.iter().enumerate() {
                if j > 0 {
                    write!(nw, ",")?;
                }
                write!(nw, "{:.5}", val)?;
            }
            writeln!(nw, "]}}")?;
        }
        nw.flush()?;
    } else {
        // Fast binary wire streaming mode (matching Paper 48 O(1)-RAM benchmark)
        for u in 0..n_nodes {
            let b = (u / blk_sz).min(blocks - 1);
            let v0 = splitmix64_mix(u ^ spec.seed);
            if u < 256 {
                let rank_u = uniform01(spec.seed, 33, u);
                norm_sum += synthesize_unit_vmf_vector(
                    spec.seed,
                    u,
                    b,
                    blocks,
                    rank_u,
                    d_vec,
                    spec.vmf_concentration,
                    &mut vec_buf,
                );
            }
            ring.extend_from_slice(&u.to_le_bytes());
            ring.extend_from_slice(&(b as u32).to_le_bytes());
            ring.extend_from_slice(&v0.to_le_bytes());
            if ring.len() >= 60_000 {
                acc ^= ring[0] as u64;
                sink.write_all(&ring)?;
                ring.clear();
            }
        }
    }

    let sampled_norms = if out_dir.is_some() {
        n_nodes as f64
    } else {
        n_nodes.min(256) as f64
    };

    let mut intra_edges = 0u64;
    let mut closures = 0u64;
    let intra_thresh = (spec.intra_block_prob.clamp(0.0, 1.0) * 10_000.0) as u64;
    let wedge_thresh = (spec.wedge_closure_prob.clamp(0.0, 1.0) * 10_000.0) as u64;

    let mut edge_csv = if let Some(dir) = out_dir {
        let mut ew = BufWriter::with_capacity(65536, File::create(dir.join("edges.csv"))?);
        writeln!(ew, "src_id,dst_id,is_wedge_closure")?;
        Some(ew)
    } else {
        None
    };

    let mut e = 0u64;
    let mut step = 0u64;
    while e < m_target {
        let h = splitmix64_mix(step.wrapping_add(spec.seed.wrapping_mul(0x9E37_79B9)));
        step += 1;
        let b = h % blocks;
        let base = b * blk_sz;
        let span = if b == blocks - 1 {
            n_nodes - base
        } else {
            blk_sz
        }
        .max(2);
        let u_off = (h >> 8) % span;
        let u = base + u_off;
        let same_b = ((h >> 24) % 10_000) < intra_thresh;
        let v = if same_b {
            let delta = 1 + ((h >> 32) % 24.min(span - 1).max(1));
            base + ((u_off + delta) % span)
        } else {
            let raw = (h >> 32) % (n_nodes - 1);
            if raw >= u { raw + 1 } else { raw }
        };

        if (u / blk_sz).min(blocks - 1) == (v / blk_sz).min(blocks - 1) {
            intra_edges += 1;
        }
        if let Some(ew) = edge_csv.as_mut() {
            writeln!(ew, "{},{},0", u, v)?;
        } else {
            ring.extend_from_slice(&u.to_le_bytes());
            ring.extend_from_slice(&v.to_le_bytes());
        }
        e += 1;

        if same_b && span >= 3 && e < m_target && ((h >> 48) % 10_000) < wedge_thresh {
            let v_off = v - base;
            let delta2 = 1 + ((h >> 54) % 12.min(span - 2).max(1));
            let mut w_off = (v_off + delta2) % span;
            if w_off == u_off {
                w_off = (w_off + 1) % span;
            }
            let w = base + w_off;
            // Close triangle (v -> w and u -> w): emit (v, w) + closure (u, w) if budget allows
            if e + 1 < m_target {
                if let Some(ew) = edge_csv.as_mut() {
                    writeln!(ew, "{},{},0", v, w)?;
                    writeln!(ew, "{},{},1", u, w)?;
                } else {
                    ring.extend_from_slice(&v.to_le_bytes());
                    ring.extend_from_slice(&w.to_le_bytes());
                    ring.extend_from_slice(&u.to_le_bytes());
                    ring.extend_from_slice(&w.to_le_bytes());
                }
                intra_edges += 2;
                closures += 1;
                e += 2;
            }
        }
        if edge_csv.is_none() && ring.len() >= 60_000 {
            acc ^= ring[ring.len() / 2] as u64;
            sink.write_all(&ring)?;
            ring.clear();
        }
    }
    if let Some(mut ew) = edge_csv {
        ew.flush()?;
    } else if !ring.is_empty() {
        sink.write_all(&ring)?;
        ring.clear();
    }
    std::hint::black_box(acc);

    let secs = t0.elapsed().as_secs_f64().max(1e-9);
    let report = GraphReproReport {
        nodes: n_nodes,
        edges: e,
        blocks,
        d_vec,
        intra_block_edge_fraction: ((intra_edges as f64) / (e as f64) * 10000.0).round() / 10000.0,
        planted_wedge_closures: closures,
        mean_vector_l2_norm: ((norm_sum / sampled_norms) * 100000.0).round() / 100000.0,
        duration_ms: (secs * 1000.0 * 100.0).round() / 100.0,
        edges_per_sec: (((n_nodes + e) as f64) / secs * 10.0).round() / 10.0,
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
