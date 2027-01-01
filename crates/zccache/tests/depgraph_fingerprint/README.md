# Dependency-graph and fingerprint — `depgraph_fingerprint` integration tests

This directory covers depgraph persistence, warm classification, depfile ingestion and drift detection, the fingerprint matrices, and lineage propagation.

These modules share the integration test process (#2524). Use explicit cache roots or hold `crate::cache_env_lock()` across cache environment changes and restoration.

## Adding a test

1. Drop the file in this directory.
2. Register it in `../integration/main.rs` with `#[path = "../depgraph_fingerprint/<file_stem>.rs"]` and `mod <file_stem>;`.
3. Keep any `#![cfg(...)]` gate or `#![allow(...)]` block as an inner attribute
   at the top of your file — it applies to your module alone.

Its test ID is `depgraph_fingerprint::<file_stem>::<test_name>`. Run one with:

```
soldr cargo nextest run -p zccache --features zccache-bin,daemon-bin,test-support --test integration -E 'test(/^<file_stem>::/)'
```

## Modules

- `daemon_depgraph_persistence_test`
- `daemon_depgraph_warm_classify_test`
- `daemon_fingerprint_test`
- `daemon_lineage_propagation`
- `depgraph_depfile_integration_test`
- `depgraph_drift_detection_test`
- `depgraph_stress_adversarial_test`
- `depgraph_stress_concurrent_test`
- `depgraph_stress_integration_test`
- `fingerprint_concurrent`
- `fingerprint_edge_cases`
- `fingerprint_end_to_end`
- `fingerprint_glob_scan`
- `fingerprint_stress`
- `symbols_stamp_roundtrip`
