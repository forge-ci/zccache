//! Codec benchmark for zccache#1948. See README.md.

use bitcode::{Decode, Encode};
use prost::Message;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- RNG / data

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn hash(&mut self) -> [u8; 32] {
        let mut h = [0u8; 32];
        for chunk in h.chunks_mut(8) {
            chunk.copy_from_slice(&self.next().to_le_bytes());
        }
        h
    }
    fn path(&mut self, depth: u64) -> String {
        const DIRS: [&str; 8] = [
            "usr", "include", "c++", "bits", "home/user/project", "src", "target/debug/deps", "vendor",
        ];
        let mut p = String::from("/");
        for _ in 0..depth {
            p.push_str(DIRS[self.below(8) as usize]);
            p.push('/');
        }
        p.push_str(&format!("file_{:08x}.h", self.next() as u32));
        p
    }
    fn paths(&mut self, n: u64) -> Vec<String> {
        (0..n).map(|_| { let d = 3 + self.below(3); self.path(d) }).collect()
    }
}

// ------------------------------------------------------------------- depgraph

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize, Encode, Decode)]
struct Inc {
    kind: u8,
    path: String,
    line: u32,
}
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize, Encode, Decode)]
struct FileE {
    path: String,
    includes: Vec<Inc>,
}
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize, Encode, Decode)]
struct Extern {
    name: String,
    path: String,
}
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize, Encode, Decode)]
struct EnvDep {
    name: String,
    value_hash: Option<[u8; 32]>,
}
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize, Encode, Decode)]
struct Ctx {
    context_key: [u8; 32],
    logical_context_key: [u8; 32],
    key_root: Option<String>,
    source_file: String,
    iquote: Vec<String>,
    user: Vec<String>,
    system: Vec<String>,
    after: Vec<String>,
    defines: Vec<String>,
    undefines: Vec<String>,
    flags: Vec<String>,
    force_includes: Vec<String>,
    unknown_flags: Vec<String>,
    resolved_includes: Vec<String>,
    unresolved_includes: Vec<String>,
    has_computed_includes: bool,
    artifact_key: Option<[u8; 32]>,
    last_file_hashes: Vec<(String, [u8; 32])>,
    rustc_externs: Vec<Extern>,
    rustc_env_deps: Vec<EnvDep>,
    state: u8,
    last_accessed_unix_ms: u64,
}
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize, Encode, Decode)]
struct Stats {
    saved_at_epoch_secs: u64,
    file_count: u64,
    context_count: u64,
}
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize, Encode, Decode)]
struct Depgraph {
    files: Vec<FileE>,
    contexts: Vec<Ctx>,
    stats: Stats,
}

fn gen_depgraph(files: u64, contexts: u64) -> Depgraph {
    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    let f: Vec<FileE> = (0..files)
        .map(|_| FileE {
            path: r.path(4),
            includes: (0..r.below(30))
                .map(|_| Inc {
                    kind: r.below(5) as u8,
                    path: format!("{}/{}.h", ["bits", "sys", "linux", "boost/asio"][r.below(4) as usize], r.next() as u16),
                    line: r.below(400) as u32,
                })
                .collect(),
        })
        .collect();
    let c: Vec<Ctx> = (0..contexts)
        .map(|_| {
            let n = 100 + r.below(100);
            let resolved = r.paths(n);
            Ctx {
                context_key: r.hash(),
                logical_context_key: r.hash(),
                key_root: Some(r.path(3)),
                source_file: r.path(4),
                iquote: r.paths(2),
                user: r.paths(6),
                system: r.paths(8),
                after: r.paths(1),
                defines: (0..20).map(|i| format!("-DFEATURE_{i}={}", r.below(9))).collect(),
                undefines: vec!["NDEBUG".into()],
                flags: (0..12).map(|i| format!("-fflag-{i}")).collect(),
                force_includes: r.paths(1),
                unknown_flags: vec![],
                unresolved_includes: vec!["missing/header.h".into()],
                has_computed_includes: false,
                artifact_key: Some(r.hash()),
                last_file_hashes: resolved.iter().map(|p| (p.clone(), r.hash())).collect(),
                resolved_includes: resolved,
                rustc_externs: (0..5).map(|i| Extern { name: format!("dep{i}"), path: r.path(5) }).collect(),
                rustc_env_deps: (0..4)
                    .map(|i| EnvDep { name: format!("ENV_{i}"), value_hash: Some(r.hash()) })
                    .collect(),
                state: 1,
                last_accessed_unix_ms: 1_700_000_000_000 + r.below(1_000_000),
            }
        })
        .collect();
    Depgraph {
        stats: Stats { saved_at_epoch_secs: 1, file_count: files, context_count: contexts },
        files: f,
        contexts: c,
    }
}

// prost mirror
#[derive(Clone, PartialEq, Message)]
struct PInc {
    #[prost(uint32, tag = "1")]
    kind: u32,
    #[prost(string, tag = "2")]
    path: String,
    #[prost(uint32, tag = "3")]
    line: u32,
}
#[derive(Clone, PartialEq, Message)]
struct PFile {
    #[prost(string, tag = "1")]
    path: String,
    #[prost(message, repeated, tag = "2")]
    includes: Vec<PInc>,
}
#[derive(Clone, PartialEq, Message)]
struct PExtern {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(string, tag = "2")]
    path: String,
}
#[derive(Clone, PartialEq, Message)]
struct PEnv {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(bytes = "vec", optional, tag = "2")]
    value_hash: Option<Vec<u8>>,
}
#[derive(Clone, PartialEq, Message)]
struct PFileHash {
    #[prost(string, tag = "1")]
    path: String,
    #[prost(bytes = "vec", tag = "2")]
    hash: Vec<u8>,
}
#[derive(Clone, PartialEq, Message)]
struct PCtx {
    #[prost(bytes = "vec", tag = "1")]
    context_key: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    logical_context_key: Vec<u8>,
    #[prost(string, optional, tag = "3")]
    key_root: Option<String>,
    #[prost(string, tag = "4")]
    source_file: String,
    #[prost(string, repeated, tag = "5")]
    iquote: Vec<String>,
    #[prost(string, repeated, tag = "6")]
    user: Vec<String>,
    #[prost(string, repeated, tag = "7")]
    system: Vec<String>,
    #[prost(string, repeated, tag = "8")]
    after: Vec<String>,
    #[prost(string, repeated, tag = "9")]
    defines: Vec<String>,
    #[prost(string, repeated, tag = "10")]
    undefines: Vec<String>,
    #[prost(string, repeated, tag = "11")]
    flags: Vec<String>,
    #[prost(string, repeated, tag = "12")]
    force_includes: Vec<String>,
    #[prost(string, repeated, tag = "13")]
    unknown_flags: Vec<String>,
    #[prost(string, repeated, tag = "14")]
    resolved_includes: Vec<String>,
    #[prost(string, repeated, tag = "15")]
    unresolved_includes: Vec<String>,
    #[prost(bool, tag = "16")]
    has_computed_includes: bool,
    #[prost(bytes = "vec", optional, tag = "17")]
    artifact_key: Option<Vec<u8>>,
    #[prost(message, repeated, tag = "18")]
    last_file_hashes: Vec<PFileHash>,
    #[prost(message, repeated, tag = "19")]
    rustc_externs: Vec<PExtern>,
    #[prost(message, repeated, tag = "20")]
    rustc_env_deps: Vec<PEnv>,
    #[prost(uint32, tag = "21")]
    state: u32,
    #[prost(uint64, tag = "22")]
    last_accessed_unix_ms: u64,
}
#[derive(Clone, PartialEq, Message)]
struct PStats {
    #[prost(uint64, tag = "1")]
    saved_at_epoch_secs: u64,
    #[prost(uint64, tag = "2")]
    file_count: u64,
    #[prost(uint64, tag = "3")]
    context_count: u64,
}
#[derive(Clone, PartialEq, Message)]
struct PDepgraph {
    #[prost(message, repeated, tag = "1")]
    files: Vec<PFile>,
    #[prost(message, repeated, tag = "2")]
    contexts: Vec<PCtx>,
    #[prost(message, optional, tag = "3")]
    stats: Option<PStats>,
}

fn h(b: &[u8]) -> [u8; 32] {
    b.try_into().unwrap_or([0; 32])
}
fn to_p_depgraph(d: &Depgraph) -> PDepgraph {
    PDepgraph {
        files: d
            .files
            .iter()
            .map(|f| PFile {
                path: f.path.clone(),
                includes: f
                    .includes
                    .iter()
                    .map(|i| PInc { kind: i.kind.into(), path: i.path.clone(), line: i.line })
                    .collect(),
            })
            .collect(),
        contexts: d
            .contexts
            .iter()
            .map(|c| PCtx {
                context_key: c.context_key.to_vec(),
                logical_context_key: c.logical_context_key.to_vec(),
                key_root: c.key_root.clone(),
                source_file: c.source_file.clone(),
                iquote: c.iquote.clone(),
                user: c.user.clone(),
                system: c.system.clone(),
                after: c.after.clone(),
                defines: c.defines.clone(),
                undefines: c.undefines.clone(),
                flags: c.flags.clone(),
                force_includes: c.force_includes.clone(),
                unknown_flags: c.unknown_flags.clone(),
                resolved_includes: c.resolved_includes.clone(),
                unresolved_includes: c.unresolved_includes.clone(),
                has_computed_includes: c.has_computed_includes,
                artifact_key: c.artifact_key.map(|k| k.to_vec()),
                last_file_hashes: c
                    .last_file_hashes
                    .iter()
                    .map(|(p, k)| PFileHash { path: p.clone(), hash: k.to_vec() })
                    .collect(),
                rustc_externs: c
                    .rustc_externs
                    .iter()
                    .map(|e| PExtern { name: e.name.clone(), path: e.path.clone() })
                    .collect(),
                rustc_env_deps: c
                    .rustc_env_deps
                    .iter()
                    .map(|e| PEnv { name: e.name.clone(), value_hash: e.value_hash.map(|k| k.to_vec()) })
                    .collect(),
                state: c.state.into(),
                last_accessed_unix_ms: c.last_accessed_unix_ms,
            })
            .collect(),
        stats: Some(PStats {
            saved_at_epoch_secs: d.stats.saved_at_epoch_secs,
            file_count: d.stats.file_count,
            context_count: d.stats.context_count,
        }),
    }
}
fn from_p_depgraph(p: PDepgraph) -> Depgraph {
    let s = p.stats.unwrap_or_default();
    Depgraph {
        files: p
            .files
            .into_iter()
            .map(|f| FileE {
                path: f.path,
                includes: f
                    .includes
                    .into_iter()
                    .map(|i| Inc { kind: i.kind as u8, path: i.path, line: i.line })
                    .collect(),
            })
            .collect(),
        contexts: p
            .contexts
            .into_iter()
            .map(|c| Ctx {
                context_key: h(&c.context_key),
                logical_context_key: h(&c.logical_context_key),
                key_root: c.key_root,
                source_file: c.source_file,
                iquote: c.iquote,
                user: c.user,
                system: c.system,
                after: c.after,
                defines: c.defines,
                undefines: c.undefines,
                flags: c.flags,
                force_includes: c.force_includes,
                unknown_flags: c.unknown_flags,
                resolved_includes: c.resolved_includes,
                unresolved_includes: c.unresolved_includes,
                has_computed_includes: c.has_computed_includes,
                artifact_key: c.artifact_key.as_deref().map(h),
                last_file_hashes: c.last_file_hashes.into_iter().map(|e| (e.path, h(&e.hash))).collect(),
                rustc_externs: c.rustc_externs.into_iter().map(|e| Extern { name: e.name, path: e.path }).collect(),
                rustc_env_deps: c
                    .rustc_env_deps
                    .into_iter()
                    .map(|e| EnvDep { name: e.name, value_hash: e.value_hash.as_deref().map(h) })
                    .collect(),
                state: c.state as u8,
                last_accessed_unix_ms: c.last_accessed_unix_ms,
            })
            .collect(),
        stats: Stats {
            saved_at_epoch_secs: s.saved_at_epoch_secs,
            file_count: s.file_count,
            context_count: s.context_count,
        },
    }
}

// --------------------------------------------------------------- artifact index

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize, Encode, Decode)]
struct Verdict {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: i32,
}
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize, Encode, Decode)]
struct ArtifactIndex {
    output_names: Vec<String>,
    output_sizes: Vec<u64>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: i32,
    total_size: u64,
    stored_at_secs: u64,
    rustc_verdicts: BTreeMap<String, Verdict>,
    output_modes: Vec<u32>,
}
type Index = Vec<(String, ArtifactIndex)>;

fn gen_index(n: u64) -> Index {
    let mut r = Rng(0x1234_5678_9ABC_DEF1);
    (0..n)
        .map(|_| {
            let key = r.hash().iter().map(|b| format!("{b:02x}")).collect::<String>();
            let outs = 1 + r.below(3);
            let sizes: Vec<u64> = (0..outs).map(|_| 1000 + r.below(5_000_000)).collect();
            let stderr = if r.below(10) == 0 { vec![b'w'; r.below(600) as usize] } else { vec![] };
            (
                key,
                ArtifactIndex {
                    output_names: (0..outs).map(|i| format!("libcrate_{:x}-{i}.rlib", r.next() as u32)).collect(),
                    total_size: sizes.iter().sum(),
                    output_sizes: sizes,
                    stdout: vec![],
                    stderr,
                    exit_code: 0,
                    stored_at_secs: 1_700_000_000 + r.below(10_000_000),
                    rustc_verdicts: if r.below(20) == 0 {
                        BTreeMap::from([("lint".to_string(), Verdict { stdout: vec![], stderr: b"diag".to_vec(), exit_code: 1 })])
                    } else {
                        BTreeMap::new()
                    },
                    output_modes: (0..outs).map(|_| 0o644).collect(),
                },
            )
        })
        .collect()
}

#[derive(Clone, PartialEq, Message)]
struct PVerdict {
    #[prost(bytes = "vec", tag = "1")]
    stdout: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    stderr: Vec<u8>,
    #[prost(int32, tag = "3")]
    exit_code: i32,
}
#[derive(Clone, PartialEq, Message)]
struct PArtifact {
    #[prost(string, tag = "1")]
    key: String,
    #[prost(string, repeated, tag = "2")]
    output_names: Vec<String>,
    #[prost(uint64, repeated, tag = "3")]
    output_sizes: Vec<u64>,
    #[prost(bytes = "vec", tag = "4")]
    stdout: Vec<u8>,
    #[prost(bytes = "vec", tag = "5")]
    stderr: Vec<u8>,
    #[prost(int32, tag = "6")]
    exit_code: i32,
    #[prost(uint64, tag = "7")]
    total_size: u64,
    #[prost(uint64, tag = "8")]
    stored_at_secs: u64,
    #[prost(btree_map = "string, message", tag = "9")]
    rustc_verdicts: BTreeMap<String, PVerdict>,
    #[prost(uint32, repeated, tag = "10")]
    output_modes: Vec<u32>,
}
#[derive(Clone, PartialEq, Message)]
struct PIndex {
    #[prost(message, repeated, tag = "1")]
    rows: Vec<PArtifact>,
}
fn to_p_index(i: &Index) -> PIndex {
    PIndex {
        rows: i
            .iter()
            .map(|(k, a)| PArtifact {
                key: k.clone(),
                output_names: a.output_names.clone(),
                output_sizes: a.output_sizes.clone(),
                stdout: a.stdout.clone(),
                stderr: a.stderr.clone(),
                exit_code: a.exit_code,
                total_size: a.total_size,
                stored_at_secs: a.stored_at_secs,
                rustc_verdicts: a
                    .rustc_verdicts
                    .iter()
                    .map(|(n, v)| (n.clone(), PVerdict { stdout: v.stdout.clone(), stderr: v.stderr.clone(), exit_code: v.exit_code }))
                    .collect(),
                output_modes: a.output_modes.clone(),
            })
            .collect(),
    }
}
fn from_p_index(p: PIndex) -> Index {
    p.rows
        .into_iter()
        .map(|a| {
            (
                a.key,
                ArtifactIndex {
                    output_names: a.output_names,
                    output_sizes: a.output_sizes,
                    stdout: a.stdout,
                    stderr: a.stderr,
                    exit_code: a.exit_code,
                    total_size: a.total_size,
                    stored_at_secs: a.stored_at_secs,
                    rustc_verdicts: a
                        .rustc_verdicts
                        .into_iter()
                        .map(|(n, v)| (n, Verdict { stdout: v.stdout, stderr: v.stderr, exit_code: v.exit_code }))
                        .collect(),
                    output_modes: a.output_modes,
                },
            )
        })
        .collect()
}

// ---------------------------------------------------------------------- fscache

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize, Encode, Decode)]
struct MetaEntry {
    path: String,
    mtime_secs: u64,
    mtime_nanos: u32,
    size: u64,
    content_hash: [u8; 32],
}
type Meta = Vec<MetaEntry>;
fn gen_meta(n: u64) -> Meta {
    let mut r = Rng(0xDEAD_BEEF_CAFE_F00D);
    (0..n)
        .map(|_| MetaEntry {
            path: r.path(5),
            mtime_secs: 1_700_000_000 + r.below(50_000_000),
            mtime_nanos: r.below(1_000_000_000) as u32,
            size: r.below(200_000),
            content_hash: r.hash(),
        })
        .collect()
}
#[derive(Clone, PartialEq, Message)]
struct PMetaEntry {
    #[prost(string, tag = "1")]
    path: String,
    #[prost(uint64, tag = "2")]
    mtime_secs: u64,
    #[prost(uint32, tag = "3")]
    mtime_nanos: u32,
    #[prost(uint64, tag = "4")]
    size: u64,
    #[prost(bytes = "vec", tag = "5")]
    content_hash: Vec<u8>,
}
#[derive(Clone, PartialEq, Message)]
struct PMeta {
    #[prost(message, repeated, tag = "1")]
    entries: Vec<PMetaEntry>,
}
fn to_p_meta(m: &Meta) -> PMeta {
    PMeta {
        entries: m
            .iter()
            .map(|e| PMetaEntry {
                path: e.path.clone(),
                mtime_secs: e.mtime_secs,
                mtime_nanos: e.mtime_nanos,
                size: e.size,
                content_hash: e.content_hash.to_vec(),
            })
            .collect(),
    }
}
fn from_p_meta(p: PMeta) -> Meta {
    p.entries
        .into_iter()
        .map(|e| MetaEntry {
            path: e.path,
            mtime_secs: e.mtime_secs,
            mtime_nanos: e.mtime_nanos,
            size: e.size,
            content_hash: h(&e.content_hash),
        })
        .collect()
}

// ---------------------------------------------------------------------- harness

/// CPU time consumed by the calling thread. The benchmark hosts are often
/// heavily oversubscribed, where wall-clock medians are dominated by
/// scheduling noise; on-CPU time is far steadier. Linux reads
/// `/proc/thread-self/schedstat` (first field: ns on CPU); elsewhere this
/// falls back to a monotonic wall clock.
struct Stopwatch {
    wall: Instant,
    cpu_ns: Option<u64>,
}
fn thread_cpu_ns() -> Option<u64> {
    std::fs::read_to_string("/proc/thread-self/schedstat")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}
impl Stopwatch {
    fn start() -> Self {
        Self { wall: Instant::now(), cpu_ns: thread_cpu_ns() }
    }
    fn elapsed(&self) -> Duration {
        match (self.cpu_ns, thread_cpu_ns()) {
            (Some(a), Some(b)) => Duration::from_nanos(b.saturating_sub(a)),
            _ => self.wall.elapsed(),
        }
    }
}

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}
fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

struct Row {
    codec: &'static str,
    enc: Duration,
    dec: Duration,
    size: usize,
}

fn run<T, W>(
    codec: &'static str,
    iters: usize,
    input: &T,
    encode: impl Fn(&T) -> Vec<u8>,
    decode: impl Fn(&[u8]) -> W,
    check: impl Fn(&W) -> bool,
) -> Row {
    let mut enc = Vec::new();
    let mut bytes = Vec::new();
    for _ in 0..iters {
        let t = Stopwatch::start();
        bytes = encode(input);
        enc.push(t.elapsed());
    }
    let mut dec = Vec::new();
    for _ in 0..iters {
        let t = Stopwatch::start();
        let out = decode(&bytes);
        dec.push(t.elapsed());
        assert!(check(&out), "{codec}: round trip mismatch");
        drop(out);
    }
    Row { codec, enc: median(enc), dec: median(dec), size: bytes.len() }
}

fn report(title: &str, rows: &[Row]) {
    let base = rows[0].dec;
    println!("\n### {title}\n");
    println!("| codec | encode ms (CPU) | decode ms (CPU) | size MiB | decode vs bincode |");
    println!("|---|---:|---:|---:|---:|");
    for r in rows {
        println!(
            "| {} | {:.1} | {:.1} | {:.1} | {:+.0}% |",
            r.codec,
            ms(r.enc),
            ms(r.dec),
            r.size as f64 / 1_048_576.0,
            (ms(r.dec) / ms(base) - 1.0) * 100.0
        );
    }
}

macro_rules! suite {
    ($title:expr, $iters:expr, $data:expr, $T:ty, $to_p:expr, $from_p:expr, $PT:ty) => {{
        let data: $T = $data;
        let eq = |x: &$T| *x == data;
        let mut rows = vec![
            run("bincode 1 (fixint)", $iters, &data,
                |d| bincode::serialize(d).unwrap(),
                |b| bincode::deserialize::<$T>(b).unwrap(), eq),
            run("prost (incl. domain conversion)", $iters, &data,
                |d| $to_p(d).encode_to_vec(),
                |b| $from_p(<$PT>::decode(b).unwrap()), eq),
        ];
        let wire = $to_p(&data);
        rows.push(run("prost (wire structs only)", $iters, &wire,
            |d: &$PT| d.encode_to_vec(),
            |b| <$PT>::decode(b).unwrap(), |x| *x == wire));
        rows.push(run("bitcode (derive)", $iters, &data,
            |d| bitcode::encode(d),
            |b| bitcode::decode::<$T>(b).unwrap(), eq));
        rows.push(run("postcard", $iters, &data,
            |d| postcard::to_allocvec(d).unwrap(),
            |b| postcard::from_bytes::<$T>(b).unwrap(), eq));
        report($title, &rows);
    }};
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let num = |i: usize, d: u64| a.get(i).and_then(|s| s.parse().ok()).unwrap_or(d);
    let iters = num(1, 5) as usize;
    let (files, ctxs, idx, meta) = (num(2, 200_000), num(3, 8_000), num(4, 300_000), num(5, 1_500_000));
    println!("iterations={iters} (medians); depgraph files={files} contexts={ctxs}; index entries={idx}; fscache entries={meta}");
    suite!("depgraph snapshot", iters, gen_depgraph(files, ctxs), Depgraph, to_p_depgraph, from_p_depgraph, PDepgraph);
    suite!("artifact index.bin", iters, gen_index(idx), Index, to_p_index, from_p_index, PIndex);
    suite!("fscache metadata snapshot", iters, gen_meta(meta), Meta, to_p_meta, from_p_meta, PMeta);
}
