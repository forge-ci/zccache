# Source

Source files for `zccache-core`.

`cache_root_lock.rs` owns the shared writer lease for daemons and offline snapshots.

`persist_frame.rs` is the shared `magic | version | bitcode body` header for persisted bitcode snapshots (zccache#1948).
