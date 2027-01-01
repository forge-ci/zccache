from collections.abc import Callable
from typing import Any

def default_endpoint() -> str: ...
def exec_cached(
    name: str,
    input_files: list[str],
    input_env: list[tuple[str, str]],
    extra_key: bytes,
    runner: Callable[[], bytes],
) -> bytes: ...

class NativeInoConvertResult:
    cache_hit: bool
    skipped_write: bool

def convert_ino(
    input: str,
    output: str,
    clang_args: list[str],
    inject_arduino_include: bool,
) -> NativeInoConvertResult: ...

class NativeDaemonStatus:
    version: str
    artifact_count: int
    cache_size_bytes: int
    metadata_entries: int
    uptime_secs: int
    cache_hits: int
    cache_misses: int
    total_compilations: int
    non_cacheable: int
    compile_errors: int
    time_saved_ms: int
    total_links: int
    link_hits: int
    link_misses: int
    link_non_cacheable: int
    dep_graph_contexts: int
    dep_graph_files: int
    sessions_total: int
    sessions_active: int
    cache_dir: str
    dep_graph_version: int
    dep_graph_disk_size: int

class NativeSessionStats:
    duration_ms: int
    compilations: int
    hits: int
    misses: int
    non_cacheable: int
    errors: int
    time_saved_ms: int
    unique_sources: int
    bytes_read: int
    bytes_written: int

class NativeFingerprintResult:
    decision: str
    reason: str | None
    changed_files: list[str]

class NativeDownloadStatus:
    phase: str
    total_bytes: int | None
    downloaded_bytes: int
    percentage: float | None
    active_clients: int
    destination: str
    source_url: str
    error: str | None

class NativeDownloadDaemonStatus:
    version: str
    active_downloads: int
    connected_clients: int
    uptime_secs: int
    endpoint: str

class NativeFetchResult:
    status: str
    cache_path: str
    expanded_path: str | None
    bytes: int | None
    sha256: str

class NativeFetchState:
    kind: str
    cache_path: str
    expanded_path: str | None
    bytes: int | None
    sha256: str | None
    reason: str | None

class NativeDownloadHandle:
    initiator: bool
    download_id: str
    def status(self) -> NativeDownloadStatus: ...
    def wait(self, timeout_ms: int) -> NativeDownloadStatus: ...
    def cancel(self) -> NativeDownloadStatus: ...
    def close(self) -> None: ...

class NativeDownloadApi:
    def __init__(self, endpoint: str | None = None) -> None: ...
    def start(self) -> None: ...
    def stop(self) -> bool: ...
    def status(self) -> NativeDownloadDaemonStatus: ...
    def daemon_status(self) -> NativeDownloadDaemonStatus: ...
    def download(self, *args: Any, **kwargs: Any) -> NativeDownloadHandle: ...
    def fetch(self, *args: Any, **kwargs: Any) -> NativeFetchResult: ...
    def exists(self, *args: Any, **kwargs: Any) -> NativeFetchState: ...

class NativeClient:
    def __init__(self, endpoint: str | None = None) -> None: ...
    def start(self) -> None: ...
    def stop(self) -> bool: ...
    def status(self) -> NativeDaemonStatus: ...
    def download(self, *args: Any, **kwargs: Any) -> Any: ...
    def fetch(self, *args: Any, **kwargs: Any) -> NativeFetchResult: ...
    def exists(self, *args: Any, **kwargs: Any) -> NativeFetchState: ...
    def download_exists(self, *args: Any, **kwargs: Any) -> NativeFetchState: ...
    def session_start(self, *args: Any, **kwargs: Any) -> Any: ...
    def session_end(self, session_id: str) -> NativeSessionStats | None: ...
    def session_stats(self, session_id: str) -> NativeSessionStats | None: ...
    def clear(self) -> Any: ...
    def fingerprint_check(
        self,
        cache_file: str,
        cache_type: str,
        root: str,
        ext: list[str],
        include: list[str],
        exclude: list[str],
    ) -> NativeFingerprintResult: ...
    def fingerprint_mark_success(self, cache_file: str) -> None: ...
    def fingerprint_mark_failure(self, cache_file: str) -> None: ...
    def fingerprint_invalidate(self, cache_file: str) -> None: ...
