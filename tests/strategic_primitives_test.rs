use samyama_sdg::costrata::{
    build_default_costrata_manifest, stream_costrata, stratum_surviving_root_ndv, CoStrataConfig,
};
use samyama_sdg::graphrepro::{stream_graphrepro, GraphReproSpec};
use samyama_sdg::scalesketch::{feistel_bijection, stream_scalesketch, ScaleSketchSpec};
use std::collections::{HashMap, HashSet};
use std::fs;

#[test]
fn feistel_is_exact_bijection_for_non_power_of_two_domains() {
    for &n in &[1usize, 2, 17, 63, 100, 257, 1025] {
        let mut seen = HashSet::with_capacity(n);
        for x in 0..(n as u64) {
            let y = feistel_bijection(x, n as u64, 0xCAFE_BABE_1234);
            assert!(y < n as u64, "y={} out of bounds for n={}", y, n);
            assert!(seen.insert(y), "collision on y={} for n={}", y, n);
        }
        assert_eq!(seen.len(), n);
    }
}

#[test]
fn costrata_enforces_exact_multijoin_distinct_counts_and_zero_orphans() {
    let tmp = std::env::temp_dir().join(format!("sdg_costrata_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);

    let cfg = CoStrataConfig {
        target_rows: 12_000,
        corr_window: 8,
        seed: 20261225,
    };
    let manifest = build_default_costrata_manifest(cfg.target_rows);
    let rep = stream_costrata(&cfg, Some(&tmp)).expect("costrata stream");
    assert_eq!(rep.orphan_fk_violations, 0);

    // Parse customer.tbl, orders.tbl, lineitem.tbl and verify exact 3-table post-join COUNT(DISTINCT cust_pk) per stratum!
    let cust_raw = fs::read_to_string(tmp.join("customer.tbl")).unwrap();
    let ord_raw = fs::read_to_string(tmp.join("orders.tbl")).unwrap();
    let line_raw = fs::read_to_string(tmp.join("lineitem.tbl")).unwrap();

    let mut cust_strata: HashMap<u64, usize> = HashMap::new();
    for ln in cust_raw.lines() {
        let cols: Vec<&str> = ln.split('|').collect();
        let pk: u64 = cols[0].parse().unwrap();
        let st: usize = cols[1].parse().unwrap();
        cust_strata.insert(pk, st);
    }

    let mut ord_to_cust: HashMap<u64, (u64, usize)> = HashMap::new();
    for ln in ord_raw.lines() {
        let cols: Vec<&str> = ln.split('|').collect();
        let ok: u64 = cols[0].parse().unwrap();
        let fk_c: u64 = cols[1].parse().unwrap();
        let st: usize = cols[2].parse().unwrap();
        assert_eq!(cust_strata.get(&fk_c), Some(&st), "orphan or cross-stratum order FK");
        ord_to_cust.insert(ok, (fk_c, st));
    }

    let mut surviving_cust_by_stratum: Vec<HashSet<u64>> = vec![HashSet::new(); manifest.len()];
    for ln in line_raw.lines() {
        let cols: Vec<&str> = ln.split('|').collect();
        let fk_o: u64 = cols[0].parse().unwrap();
        let st: usize = cols[1].parse().unwrap();
        let &(fk_c, ord_st) = ord_to_cust.get(&fk_o).expect("orphan lineitem FK");
        assert_eq!(st, ord_st);
        surviving_cust_by_stratum[st].insert(fk_c);
    }

    for sp in &manifest {
        let expected = stratum_surviving_root_ndv(sp);
        let actual = surviving_cust_by_stratum[sp.stratum_id].len() as u64;
        assert_eq!(
            actual, expected,
            "stratum {} expected exact 3-table COUNT(DISTINCT cust)={}, got {}",
            sp.stratum_id, expected, actual
        );
    }

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn scalesketch_scales_densification_and_preserves_planted_bayes_bounds() {
    let tmp = std::env::temp_dir().join(format!("sdg_scalesketch_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);

    let spec = ScaleSketchSpec {
        base_nodes: 400,
        base_edges: 1_200,
        signal_features: 4,
        total_features: 8,
        scale_v: 2.0,
        gamma: 1.25,
        scale_schema: 2,
        pareto_alpha: 1.85,
        homophily_coupling: 0.70,
        positive_rate: 0.35,
        seed: 42,
    };
    let rep = stream_scalesketch(&spec, Some(&tmp)).expect("scalesketch stream");
    assert_eq!(rep.nodes, 800);
    let expected_edges = (1200.0 * 2.0_f64.powf(1.25)).round() as u64;
    assert_eq!(rep.edges, expected_edges);
    assert_eq!(rep.effective_features, 16);
    assert!(
        rep.empirical_homophily > 0.54,
        "expected positive homophily lift above uniform base rate, got {}",
        rep.empirical_homophily
    );
    assert!(rep.mean_planted_posterior > 0.15 && rep.mean_planted_posterior < 0.85);
    assert!(rep.bayes_brier_floor > 0.05 && rep.bayes_brier_floor <= 0.25);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn graphrepro_emits_unit_vmf_vectors_assortativity_and_planted_triangles() {
    let tmp = std::env::temp_dir().join(format!("sdg_graphrepro_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);

    let spec = GraphReproSpec {
        nodes: 1_600,
        edges: 8_000,
        blocks: 8,
        intra_block_prob: 0.80,
        wedge_closure_prob: 0.45,
        d_vec: 12,
        vmf_concentration: 3.0,
        seed: 20261225,
    };
    let rep = stream_graphrepro(&spec, Some(&tmp)).expect("graphrepro stream");
    assert_eq!(rep.nodes, 1_600);
    assert_eq!(rep.edges, 8_000);
    assert!(
        (rep.mean_vector_l2_norm - 1.0).abs() < 1e-3,
        "unit hypersphere L2 norm drift: {}",
        rep.mean_vector_l2_norm
    );
    assert!(
        rep.intra_block_edge_fraction > 0.72,
        "expected strong block assortativity, got {}",
        rep.intra_block_edge_fraction
    );
    assert!(
        rep.planted_wedge_closures > 400,
        "expected planted triangle closures, got {}",
        rep.planted_wedge_closures
    );

    let _ = fs::remove_dir_all(&tmp);
}
