# zccache-download

Internal download engine and shared download types for zccache.

## Staging

`staging::StagingDir` is a private, OS-locked folder. A download builds its
result in one and publishes it with a rename, so runs never share file names,
and folders left by dead processes are reaped by lock, not age (zccache#2508).
On a file system without locks nothing is reaped; where locks are local to one
machine (some NFS mounts), two machines sharing a folder can reap each other.

## HTTP boundary

`zccache_download::http` is the only product code allowed to use `reqwest`,
enforced by the `ban_raw_network_access` Dylint (#1968). Every request takes a
mandatory `HttpPolicy` and a cancellation token. `CONTROL` caps finite exchanges;
`TRANSFER` has no elapsed-time limit, so a slow download survives as long as bytes
keep arriving. The module docs justify each value. Errors omit URL userinfo and
query strings.
