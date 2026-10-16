# persist-formats-bench

Standalone (non-workspace) benchmark for zccache#1948. It builds realistic large instances of the
depgraph snapshot, the artifact `index.bin` and the fscache metadata snapshot, and reports median
encode time, decode time and encoded size for bincode 1, prost (with and without the domain
conversion), bitcode and postcard.

```
soldr cargo run --release --manifest-path bench/persist-formats/Cargo.toml -- [iterations] [depgraph_files depgraph_contexts index_entries fscache_entries]
```

Timings are on-CPU time of the benchmarking thread (Linux `/proc/thread-self/schedstat`), not wall
clock, so the table stays meaningful on a loaded host. Re-run on a quiet machine for absolute numbers.
