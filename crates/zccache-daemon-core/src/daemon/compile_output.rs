//! Bounded live compiler-output plumbing for the embedded API (issue #937).

use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::protocol::Response;
use kernal_api::async_engine::{Receiver, Sender};

const DEFAULT_CAPTURE_LIMIT: usize = 1024 * 1024;
const CAPTURE_LIMIT_ENV: &str = "ZCCACHE_STREAM_CAPTURE_LIMIT_BYTES";

#[path = "compile_output_rustc.rs"]
mod rustc_capture;

#[derive(Debug)]
pub(crate) enum OutputChunk {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
}

#[derive(Debug)]
pub(crate) enum RawOutputChunk {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
}

/// Rewrites live compiler output before it leaves the daemon; `None` keeps
/// the bytes. Applied to whole lines only.
pub(crate) type OutputRewrite = Arc<dyn Fn(&[u8]) -> Option<Vec<u8>> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct OutputContext {
    sender: Sender<OutputChunk>,
    capture_limit: usize,
    live_compiler: Arc<AtomicBool>,
    /// Final-hop rewrite of live output only; the captured copy that is
    /// cached stays verbatim (zccache#2359 `OUT_DIR` remap destination).
    rewrite: Option<OutputRewrite>,
}

impl OutputContext {
    pub(crate) fn new(sender: Sender<OutputChunk>) -> Self {
        Self {
            sender,
            capture_limit: capture_limit(),
            live_compiler: Arc::new(AtomicBool::new(false)),
            rewrite: None,
        }
    }

    /// This context with `rewrite` applied to every live line it emits,
    /// before any rewrite the context already carries.
    pub(crate) fn with_rewrite(&self, rewrite: OutputRewrite) -> Self {
        let rewrite = match self.rewrite.clone() {
            None => rewrite,
            Some(outer) => Arc::new(move |bytes: &[u8]| {
                let inner = rewrite(bytes);
                outer(inner.as_deref().unwrap_or(bytes)).or(inner)
            }) as OutputRewrite,
        };
        Self {
            rewrite: Some(rewrite),
            ..self.clone()
        }
    }

    pub(crate) fn mark_live(&self) {
        self.live_compiler.store(true, Ordering::Release);
    }

    pub(crate) fn was_live(&self) -> bool {
        self.live_compiler.load(Ordering::Acquire)
    }

    pub(crate) fn redirect(&self, sender: Sender<OutputChunk>) -> Self {
        Self {
            sender,
            capture_limit: self.capture_limit,
            live_compiler: Arc::clone(&self.live_compiler),
            // The redirect target relays to this context, which rewrites.
            rewrite: None,
        }
    }

    /// Send whole lines (or a final unterminated tail) to the consumer.
    pub(crate) async fn send(&self, chunk: OutputChunk) -> io::Result<()> {
        send(&self.sender, self.rewritten(chunk)).await
    }

    fn rewritten(&self, chunk: OutputChunk) -> OutputChunk {
        let Some(rewrite) = self.rewrite.as_ref() else {
            return chunk;
        };
        match chunk {
            OutputChunk::Stdout(bytes) => OutputChunk::Stdout(rewrite(&bytes).unwrap_or(bytes)),
            OutputChunk::Stderr(bytes) => OutputChunk::Stderr(rewrite(&bytes).unwrap_or(bytes)),
        }
    }
}

/// Emits raw pipe chunks through [`OutputContext::send`], holding back a
/// partial line while a rewrite is active so a match cannot straddle chunks.
#[derive(Default)]
struct LiveLines {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl LiveLines {
    async fn emit(&mut self, context: &OutputContext, chunk: OutputChunk) -> io::Result<()> {
        if context.rewrite.is_none() {
            return send(&context.sender, chunk).await;
        }
        let (pending, bytes, stderr) = match chunk {
            OutputChunk::Stdout(bytes) => (&mut self.stdout, bytes, false),
            OutputChunk::Stderr(bytes) => (&mut self.stderr, bytes, true),
        };
        pending.extend_from_slice(&bytes);
        let Some(end) = pending.iter().rposition(|byte| *byte == b'\n') else {
            return Ok(());
        };
        let lines = pending.drain(..=end).collect::<Vec<_>>();
        context.send(stream_chunk(stderr, lines)).await
    }

    async fn flush(&mut self, context: &OutputContext) -> io::Result<()> {
        for (stderr, pending) in [(false, &mut self.stdout), (true, &mut self.stderr)] {
            if !pending.is_empty() {
                context
                    .send(stream_chunk(stderr, std::mem::take(pending)))
                    .await?;
            }
        }
        Ok(())
    }
}

fn stream_chunk(stderr: bool, bytes: Vec<u8>) -> OutputChunk {
    if stderr {
        OutputChunk::Stderr(bytes)
    } else {
        OutputChunk::Stdout(bytes)
    }
}

kernal_api::task_local! {
    static OUTPUT_CONTEXT: OutputContext = OUTPUT_CONTEXT_TLS;
}

pub(crate) async fn scope<F: Future>(context: OutputContext, future: F) -> F::Output {
    OUTPUT_CONTEXT.scope(context, future).await
}

/// Run a compile with `rewrite` applied to its live output and to the output
/// its response carries.
pub(crate) async fn with_output_rewrite(
    rewrite: OutputRewrite,
    compile: impl Future<Output = Response>,
) -> Response {
    let mut response = match current() {
        Some(context) => scope(context.with_rewrite(Arc::clone(&rewrite)), compile).await,
        None => compile.await,
    };
    if let Response::CompileResult { stdout, stderr, .. } = &mut response {
        for stream in [stdout, stderr] {
            if let Some(bytes) = rewrite(stream) {
                *stream = Arc::new(bytes);
            }
        }
    }
    response
}

pub(crate) fn current() -> Option<OutputContext> {
    OUTPUT_CONTEXT.try_with(Clone::clone).ok()
}

/// Which compiler stream the dependency scanner reads, and whether its lines
/// are ours to remove.
///
/// `clang -H` writes its trace to **stderr**. MSVC / clang-cl `/showIncludes`
/// writes `Note: including file:` to **stdout** (issue #1530 — the daemon used
/// to scan stderr for it, found nothing, and recorded zero dependencies, which
/// turned every subsequent MSVC compile into a stale cache hit after a header
/// edit).
pub(crate) enum OutputFilter<'a> {
    None,
    ShowIncludes {
        source: &'a Path,
        cwd: &'a Path,
        /// True when the daemon added `/showIncludes` itself, so the notes are
        /// its own bookkeeping and must not reach the caller. False when the
        /// caller passed the flag — CMake + Ninja MSVC builds parse those notes
        /// into their own depfiles, so they are scanned but passed through.
        injected: bool,
    },
    HeaderTrace {
        source: &'a Path,
        cwd: &'a Path,
    },
}

impl OutputFilter<'_> {
    /// The stream the parser attaches to. Everything except `/showIncludes`
    /// reads stderr.
    fn reads_stdout(&self) -> bool {
        matches!(self, Self::ShowIncludes { .. })
    }

    /// Whether the scanned lines are removed from the stream the caller sees.
    fn strips_scanned_lines(&self) -> bool {
        match self {
            Self::None => false,
            Self::ShowIncludes { injected, .. } => *injected,
            Self::HeaderTrace { .. } => true,
        }
    }
}

pub(crate) struct CapturedOutput {
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) dependency_scan: Option<crate::depgraph::ScanResult>,
}

enum DependencyParser {
    ShowIncludes(crate::depgraph::show_includes::ShowIncludesParser),
    HeaderTrace(crate::depgraph::header_trace::HeaderTraceParser),
}

impl DependencyParser {
    fn push(&mut self, bytes: &[u8], output: &mut Vec<u8>) {
        match self {
            Self::ShowIncludes(parser) => parser.push(bytes, output),
            Self::HeaderTrace(parser) => parser.push(bytes, output),
        }
    }

    fn finish(self, output: &mut Vec<u8>) -> crate::depgraph::ScanResult {
        match self {
            Self::ShowIncludes(parser) => parser.finish(output),
            Self::HeaderTrace(parser) => parser.finish(output),
        }
    }
}

pub(crate) async fn consume(
    receiver: Receiver<RawOutputChunk>,
    context: OutputContext,
    output_filter: OutputFilter<'_>,
) -> io::Result<CapturedOutput> {
    consume_inner(receiver, context, output_filter, false).await
}

pub(crate) async fn consume_rustc(
    receiver: Receiver<RawOutputChunk>,
    context: OutputContext,
    output_filter: OutputFilter<'_>,
) -> io::Result<CapturedOutput> {
    consume_inner(receiver, context, output_filter, true).await
}

async fn consume_inner(
    mut receiver: Receiver<RawOutputChunk>,
    context: OutputContext,
    output_filter: OutputFilter<'_>,
    rustc: bool,
) -> io::Result<CapturedOutput> {
    context.mark_live();
    let mut live = LiveLines::default();
    let mut stdout = rustc_capture::StreamCapture::new(context.capture_limit, "stdout", false);
    let mut stderr = rustc_capture::StreamCapture::new(context.capture_limit, "stderr", rustc);
    let parser_reads_stdout = output_filter.reads_stdout();
    let strips_scanned_lines = output_filter.strips_scanned_lines();
    let mut dependency_parser = match output_filter {
        OutputFilter::None => None,
        OutputFilter::ShowIncludes { source, cwd, .. } => Some(DependencyParser::ShowIncludes(
            crate::depgraph::show_includes::ShowIncludesParser::new(source, cwd),
        )),
        OutputFilter::HeaderTrace { source, cwd } => Some(DependencyParser::HeaderTrace(
            crate::depgraph::header_trace::HeaderTraceParser::new(source, cwd),
        )),
    };

    // Run `bytes` through the dependency parser and return what the caller
    // should see: the parser's residue when we own the scanned lines, the
    // original bytes when the caller asked for them itself. `residue` is
    // reused across chunks so the no-strip path does not allocate per chunk
    // just to throw the buffer away.
    let mut residue = Vec::new();
    fn scan_chunk(
        parser: &mut Option<DependencyParser>,
        strip: bool,
        residue: &mut Vec<u8>,
        bytes: Vec<u8>,
    ) -> Vec<u8> {
        let Some(parser) = parser.as_mut() else {
            return bytes;
        };
        residue.clear();
        parser.push(&bytes, residue);
        if strip {
            std::mem::take(residue)
        } else {
            bytes
        }
    }

    loop {
        let chunk = match receiver
            .recv_within(zccache_core::wait::LIFECYCLE_POLL)
            .await
        {
            Ok(chunk) => chunk,
            Err(kernal_api::async_engine::RecvTimeoutError::Disconnected) => break,
            Err(kernal_api::async_engine::RecvTimeoutError::TimedOut) => {
                if context.sender.is_closed() {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "compile output consumer disconnected",
                    ));
                }
                continue;
            }
        };
        match chunk {
            RawOutputChunk::Stdout(bytes) => {
                let bytes = if parser_reads_stdout {
                    scan_chunk(
                        &mut dependency_parser,
                        strips_scanned_lines,
                        &mut residue,
                        bytes,
                    )
                } else {
                    bytes
                };
                for bytes in stdout.push(&bytes)? {
                    live.emit(&context, OutputChunk::Stdout(bytes)).await?;
                }
            }
            RawOutputChunk::Stderr(bytes) => {
                let bytes = if parser_reads_stdout {
                    bytes
                } else {
                    scan_chunk(
                        &mut dependency_parser,
                        strips_scanned_lines,
                        &mut residue,
                        bytes,
                    )
                };
                for bytes in stderr.push(&bytes)? {
                    live.emit(&context, OutputChunk::Stderr(bytes)).await?;
                }
            }
        }
    }

    let dependency_scan = if let Some(parser) = dependency_parser {
        // Flush whatever the line splitter is still holding. When we are not
        // stripping, that tail already went through verbatim, so the residue
        // is dropped rather than duplicated.
        residue.clear();
        let scan = parser.finish(&mut residue);
        if strips_scanned_lines {
            let capture = if parser_reads_stdout {
                &mut stdout
            } else {
                &mut stderr
            };
            for bytes in capture.push(&residue)? {
                let chunk = if parser_reads_stdout {
                    OutputChunk::Stdout(bytes)
                } else {
                    OutputChunk::Stderr(bytes)
                };
                live.emit(&context, chunk).await?;
            }
        }
        Some(scan)
    } else {
        None
    };

    for bytes in stdout.finish() {
        live.emit(&context, OutputChunk::Stdout(bytes)).await?;
    }
    for bytes in stderr.finish() {
        live.emit(&context, OutputChunk::Stderr(bytes)).await?;
    }
    live.flush(&context).await?;

    Ok(CapturedOutput {
        stdout: stdout.into_bytes(),
        stderr: stderr.into_bytes(),
        dependency_scan,
    })
}

async fn send(sender: &Sender<OutputChunk>, chunk: OutputChunk) -> io::Result<()> {
    sender
        .send_within(chunk, zccache_core::wait::PROBE)
        .await
        .map_err(|error| match error {
            kernal_api::async_engine::SendTimeoutError::Closed(_) => io::Error::new(
                io::ErrorKind::BrokenPipe,
                "embedded compile output receiver disconnected",
            ),
            kernal_api::async_engine::SendTimeoutError::TimedOut(_) => io::Error::new(
                io::ErrorKind::TimedOut,
                "embedded compile output send timed out",
            ),
        })
}

/// Retains a live-emitted head and a ring-buffered tail so truncation keeps
/// both early context and the final diagnostic lines.
struct BoundedCapture {
    bytes: Vec<u8>,
    limit: usize,
    head_limit: usize,
    tail: VecDeque<u8>,
    total: usize,
    stream: &'static str,
    retained_diagnostics: usize,
    tail_capacity: usize,
    control_bytes: usize,
}

impl BoundedCapture {
    fn new(limit: usize, stream: &'static str) -> Self {
        let head_limit = limit.div_ceil(2);
        Self {
            bytes: Vec::with_capacity(limit.min(64 * 1024)),
            limit,
            head_limit,
            tail: VecDeque::new(),
            total: 0,
            stream,
            retained_diagnostics: 0,
            tail_capacity: limit - head_limit,
            control_bytes: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Option<Vec<u8>> {
        if bytes.is_empty() {
            return None;
        }
        self.total = self.total.saturating_add(bytes.len());
        let head_remaining = self.head_limit.saturating_sub(self.bytes.len());
        let immediate_len = head_remaining.min(bytes.len());
        let immediate = if immediate_len > 0 {
            self.bytes.extend_from_slice(&bytes[..immediate_len]);
            self.retained_diagnostics += immediate_len;
            Some(bytes[..immediate_len].to_vec())
        } else {
            None
        };

        let tail_capacity = self.tail_capacity;
        if tail_capacity > 0 {
            self.tail.extend(&bytes[immediate_len..]);
            let excess = self.tail.len().saturating_sub(tail_capacity);
            self.tail.drain(..excess);
        }
        immediate
    }

    fn finish(&mut self) -> Option<Vec<u8>> {
        if self.tail.is_empty() {
            return None;
        }
        let marker = (self.total > self.limit).then(|| self.truncation_marker());
        let mut emitted = Vec::with_capacity(
            self.tail.len() + marker.as_ref().map_or(0, std::string::String::len),
        );
        if let Some(marker) = marker {
            emitted.extend_from_slice(marker.as_bytes());
        }
        emitted.extend(self.tail.drain(..));
        self.bytes.extend_from_slice(&emitted);
        Some(emitted)
    }

    fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    fn truncation_marker(&self) -> String {
        format!(
            "\n[zccache: {} truncated to {} bytes; set {} to change the limit]\n",
            self.stream, self.limit, CAPTURE_LIMIT_ENV
        )
    }
}

fn capture_limit() -> usize {
    zccache_core::config::EnvKey::ZccacheStreamCaptureLimitBytes
        .var()
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|limit| *limit > 0)
        .unwrap_or(DEFAULT_CAPTURE_LIMIT)
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "#2027: test fixtures spawn helper processes, not compilers"
)]
mod tests {
    use super::*;
    use crate::daemon::process::CompilePriority;
    use kernal_api::async_engine;

    #[test]
    fn bounded_capture_emits_and_stores_the_same_truncation_marker() {
        let mut capture = BoundedCapture::new(4, "stderr");
        let mut emitted = capture.push(b"abcdef").expect("emitted head");
        emitted.extend(capture.finish().expect("emitted tail"));
        assert_eq!(emitted, capture.into_bytes());
        assert!(String::from_utf8_lossy(&emitted).contains("truncated to 4 bytes"));
        assert!(emitted.ends_with(b"ef"));
    }

    #[test]
    fn capture_below_limit_is_delayed_but_not_truncated() {
        let mut capture = BoundedCapture::new(8, "stdout");
        let mut emitted = capture.push(b"abcdef").expect("emitted head");
        emitted.extend(capture.finish().expect("emitted suffix"));
        assert_eq!(emitted, b"abcdef");
        assert_eq!(emitted, capture.into_bytes());
    }

    #[tokio::test]
    async fn synthetic_large_diagnostic_is_bounded_and_replay_identical() {
        let (sender, mut chunks) = async_engine::channel(8);
        let context = OutputContext {
            sender,
            capture_limit: 1024,
            live_compiler: Arc::new(AtomicBool::new(false)),
            rewrite: None,
        };
        let (raw_sender, raw_receiver) = async_engine::channel(8);
        raw_sender
            .send_within(
                RawOutputChunk::Stderr(vec![b'x'; 2 * 1024 * 1024]),
                std::time::Duration::from_secs(10),
            )
            .await
            .expect("raw output receiver");
        drop(raw_sender);

        let captured = super::consume(raw_receiver, context, OutputFilter::None)
            .await
            .expect("capture");
        let mut emitted = Vec::new();
        while let Ok(chunk) = chunks.try_recv() {
            let OutputChunk::Stderr(bytes) = chunk else {
                panic!("expected stderr")
            };
            emitted.extend(bytes);
        }
        assert_eq!(emitted, captured.stderr);
        assert!(captured.stderr.len() < 2048);
        assert!(String::from_utf8_lossy(&captured.stderr).contains("truncated to 1024 bytes"));
        assert!(captured.stderr.ends_with(&vec![b'x'; 512]));
    }

    /// zccache#2359: the live rewrite sees whole lines even when the pipe
    /// splits a match across reads, while the captured (cached) copy stays
    /// verbatim so another checkout can map it to its own path.
    #[tokio::test]
    async fn live_rewrite_spans_split_chunks_and_leaves_capture_verbatim() {
        let (sender, mut chunks) = async_engine::channel(64);
        let rewrite: OutputRewrite = Arc::new(|bytes: &[u8]| {
            let text = String::from_utf8_lossy(bytes);
            text.contains("TOKEN")
                .then(|| text.replace("TOKEN", "/real").into_bytes())
        });
        let context = OutputContext::new(sender).with_rewrite(rewrite);
        let raw = b"a TOKEN/x.rs\nb TOKEN/y.rs";
        let (raw_sender, raw_receiver) = async_engine::channel(64);
        for bytes in raw.chunks(3) {
            raw_sender
                .send_within(
                    RawOutputChunk::Stderr(bytes.to_vec()),
                    std::time::Duration::from_secs(10),
                )
                .await
                .expect("raw output receiver");
        }
        drop(raw_sender);

        let captured = super::consume(raw_receiver, context, OutputFilter::None)
            .await
            .expect("capture");
        let mut emitted = Vec::new();
        while let Ok(chunk) = chunks.try_recv() {
            let OutputChunk::Stderr(bytes) = chunk else {
                panic!("expected stderr")
            };
            emitted.extend(bytes);
        }
        assert_eq!(emitted, b"a /real/x.rs\nb /real/y.rs");
        assert_eq!(captured.stderr, raw);
    }

    #[tokio::test]
    async fn header_trace_filter_streams_only_real_diagnostics() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let source = temp.path().join("main.c");
        let header = temp.path().join("header with spaces.h");
        std::fs::write(&source, "").expect("source");
        std::fs::write(&header, "").expect("header");
        let trace = format!(". {}\nwarning: retained\n", header.display());
        let (sender, mut chunks) = async_engine::channel(8);
        let context = OutputContext::new(sender);
        let (raw_sender, raw_receiver) = async_engine::channel(128);
        for bytes in trace.as_bytes().chunks(5) {
            raw_sender
                .send_within(
                    RawOutputChunk::Stderr(bytes.to_vec()),
                    std::time::Duration::from_secs(10),
                )
                .await
                .expect("raw receiver");
        }
        drop(raw_sender);

        let captured = super::consume(
            raw_receiver,
            context,
            OutputFilter::HeaderTrace {
                source: &source,
                cwd: temp.path(),
            },
        )
        .await
        .expect("capture");
        let scan = captured.dependency_scan.expect("header scan");
        let mut emitted = Vec::new();
        while let Ok(chunk) = chunks.try_recv() {
            let OutputChunk::Stderr(bytes) = chunk else {
                panic!("expected stderr")
            };
            emitted.extend(bytes);
        }

        assert_eq!(
            scan.resolved,
            vec![crate::depgraph::depfile::canonicalize_path(
                &header,
                temp.path()
            )]
        );
        assert_eq!(captured.stderr, b"warning: retained\n");
        assert_eq!(emitted, captured.stderr);
    }

    // ── Issue #1530: /showIncludes lives on stdout ──────────────────────

    /// Feed a `/showIncludes` transcript in on one stream and return
    /// `(scan, stdout, stderr)`.
    async fn run_show_includes(
        transcript_on_stdout: bool,
        injected: bool,
        source: &Path,
        cwd: &Path,
        transcript: &str,
    ) -> (Option<crate::depgraph::ScanResult>, Vec<u8>, Vec<u8>) {
        let (sender, _chunks) = async_engine::channel(256);
        let context = OutputContext::new(sender);
        let (raw_sender, raw_receiver) = async_engine::channel(256);
        // Chunk it finely so the line splitter has to reassemble across
        // boundaries, the way a real pipe delivers it.
        for bytes in transcript.as_bytes().chunks(7) {
            let chunk = if transcript_on_stdout {
                RawOutputChunk::Stdout(bytes.to_vec())
            } else {
                RawOutputChunk::Stderr(bytes.to_vec())
            };
            raw_sender
                .send_within(chunk, std::time::Duration::from_secs(10))
                .await
                .expect("raw receiver");
        }
        drop(raw_sender);
        let captured = super::consume(
            raw_receiver,
            context,
            OutputFilter::ShowIncludes {
                source,
                cwd,
                injected,
            },
        )
        .await
        .expect("capture");
        (captured.dependency_scan, captured.stdout, captured.stderr)
    }

    #[tokio::test]
    async fn show_includes_is_scanned_from_stdout_and_stripped_when_injected() {
        // The regression: cl.exe prints these notes on stdout. Scanning
        // stderr recorded zero dependencies, so a header edit did not
        // invalidate the cached object.
        let temp = tempfile::TempDir::new().expect("tempdir");
        let source = temp.path().join("main.c");
        let header = temp.path().join("dep.h");
        std::fs::write(&source, "").expect("source");
        std::fs::write(&header, "").expect("header");
        let transcript = format!("main.c\r\nNote: including file: {}\r\n", header.display());

        let (scan, stdout, stderr) =
            run_show_includes(true, true, &source, temp.path(), &transcript).await;
        let scan = scan.expect("show-includes scan");
        assert_eq!(
            scan.resolved,
            vec![crate::depgraph::depfile::canonicalize_path(
                &header,
                temp.path()
            )]
        );
        assert_eq!(stdout, b"main.c\r\n");
        assert!(stderr.is_empty());
    }

    #[tokio::test]
    async fn show_includes_notes_survive_when_the_caller_asked_for_them() {
        // CMake + Ninja MSVC builds pass /showIncludes themselves and parse
        // the notes into their own depfiles. Stripping them would break the
        // build system's dependency tracking.
        let temp = tempfile::TempDir::new().expect("tempdir");
        let source = temp.path().join("main.c");
        let header = temp.path().join("dep.h");
        std::fs::write(&source, "").expect("source");
        std::fs::write(&header, "").expect("header");
        let transcript = format!("main.c\r\nNote: including file: {}\r\n", header.display());

        let (scan, stdout, _stderr) =
            run_show_includes(true, false, &source, temp.path(), &transcript).await;
        assert_eq!(
            scan.expect("show-includes scan").resolved,
            vec![crate::depgraph::depfile::canonicalize_path(
                &header,
                temp.path()
            )]
        );
        assert_eq!(stdout, transcript.as_bytes());
    }

    #[tokio::test]
    async fn show_includes_leaves_stderr_untouched() {
        // Real diagnostics go to stderr and must pass through whole even
        // though the dependency parser is attached to stdout.
        let temp = tempfile::TempDir::new().expect("tempdir");
        let source = temp.path().join("main.c");
        std::fs::write(&source, "").expect("source");
        let (sender, _chunks) = async_engine::channel(64);
        let context = OutputContext::new(sender);
        let (raw_sender, raw_receiver) = async_engine::channel(64);
        raw_sender
            .send_within(
                RawOutputChunk::Stderr(b"main.c(1): warning C4101: unreferenced\r\n".to_vec()),
                std::time::Duration::from_secs(10),
            )
            .await
            .expect("raw receiver");
        drop(raw_sender);
        let captured = super::consume(
            raw_receiver,
            context,
            OutputFilter::ShowIncludes {
                source: &source,
                cwd: temp.path(),
                injected: true,
            },
        )
        .await
        .expect("capture");
        assert_eq!(
            captured.stderr,
            b"main.c(1): warning C4101: unreferenced\r\n"
        );
    }

    #[tokio::test]
    async fn first_chunk_arrives_while_child_is_still_running() {
        use zccache_core::wait::PROBE;

        if crate::platform::host::is_windows() {
            return;
        }

        // The child holds its second line until the test creates this file, so
        // the first chunk can only arrive while the child is still running.
        let temp = tempfile::tempdir().expect("tempdir");
        let gate_path = temp.path().join("release");

        let (sender, mut chunks) = async_engine::channel(8);
        let context = OutputContext::new(sender);
        let (raw_sender, raw_receiver) = async_engine::channel(8);
        let command = kernal_api::SpawnSpec::new("sh")
            .args([
                "-c",
                r#"printf 'first\n' >&2; while [ ! -e "$1" ]; do sleep 0.01; done; printf 'second\n' >&2"#,
                "streaming-fixture",
            ])
            .arg(&gate_path);

        let process = crate::daemon::process::async_builder_output_with_priority_stdin(
            command,
            CompilePriority::Normal,
            None,
            Some(raw_sender),
            "streaming fixture".to_string(),
            crate::daemon::process::ProcessLiveness::configured(),
        );
        let consume = super::consume(raw_receiver, context, OutputFilter::None);
        let operation = async {
            let (process, capture) = tokio::join!(process, consume);
            (
                process.expect("child process"),
                capture.expect("captured output"),
            )
        };
        tokio::pin!(operation);

        let first = tokio::select! {
            chunk = chunks.recv_within(PROBE) => chunk.expect("first output chunk"),
            _ = &mut operation => panic!("child exited before first output callback"),
        };
        assert!(matches!(first, OutputChunk::Stderr(bytes) if bytes == b"first\n"));

        std::fs::write(&gate_path, b"release").expect("release child");
        let (process, capture) = tokio::time::timeout(PROBE, operation)
            .await
            .expect("child did not finish after release");
        assert!(process.status.success());
        assert_eq!(capture.stderr, b"first\nsecond\n");
    }

    #[tokio::test]
    async fn dropping_streaming_operation_kills_and_reaps_child() {
        if !crate::platform::host::is_linux() {
            return;
        }
        let temp = tempfile::TempDir::new().expect("tempdir");
        let pid_path = temp.path().join("child.pid");
        let script = format!(
            "echo $$ > '{}'; printf 'started\\n' >&2; exec sleep 30",
            pid_path.display()
        );
        let (sender, mut chunks) = async_engine::channel(8);
        let context = OutputContext::new(sender);
        let operation = async move {
            let (raw_sender, raw_receiver) = async_engine::channel(8);
            let command = kernal_api::SpawnSpec::new("sh").args(["-c", &script]);
            let process = crate::daemon::process::async_builder_output_with_priority_stdin(
                command,
                CompilePriority::Normal,
                None,
                Some(raw_sender),
                "stream cancellation fixture".to_string(),
                crate::daemon::process::ProcessLiveness::configured(),
            );
            let consume = super::consume(raw_receiver, context, OutputFilter::None);
            tokio::join!(process, consume)
        };
        let mut operation = Box::pin(operation);

        let first = tokio::select! {
            chunk = chunks.recv_within(std::time::Duration::from_secs(10)) => chunk.expect("startup output"),
            _ = &mut operation => panic!("child exited before cancellation"),
        };
        assert!(matches!(first, OutputChunk::Stderr(bytes) if bytes == b"started\n"));
        let pid: u32 = std::fs::read_to_string(&pid_path)
            .expect("pid file")
            .trim()
            .parse()
            .expect("pid");

        drop(operation);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while std::path::Path::new(&format!("/proc/{pid}")).exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("cancelled child should be reaped");
    }
}
