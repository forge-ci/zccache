"""Probe sccache 0.10.0 foreground ownership inside an isolated Linux container.

The internal startup protocol is version-specific. Keep logs, never address a
shared default endpoint, and terminate only subprocesses created by this probe.
"""

from __future__ import annotations

import os
import selectors
import signal
import socket
import struct
import subprocess
import tempfile
import time
import uuid
from pathlib import Path

EVIDENCE_BASE = Path("/target/sccache-ownership-proof")


class EndpointInUse(RuntimeError):
    """The isolated endpoint was already occupied."""


def read_exact(connection: socket.socket, size: int) -> bytes:
    result = bytearray()
    while len(result) < size:
        chunk = connection.recv(size - len(result))
        if not chunk:
            raise RuntimeError("startup notification ended early")
        result.extend(chunk)
    return bytes(result)


def start_server(
    root: Path, evidence: Path, name: str, endpoint_override: str | None = None
) -> tuple[subprocess.Popen, str]:
    endpoint = endpoint_override or r"\x00" + f"scc-owned-{uuid.uuid4().hex}-{name}"
    notification = root / f"{name}-notify.sock"
    home = evidence / f"{name}-home"
    cache = evidence / f"{name}-cache"
    home.mkdir()
    cache.mkdir()
    environment = {
        "PATH": os.environ["PATH"],
        "HOME": str(home),
        "SCCACHE_DIR": str(cache),
        "SCCACHE_SERVER_UDS": endpoint,
        "SCCACHE_STARTUP_NOTIFY": str(notification),
        "SCCACHE_START_SERVER": "1",
        "SCCACHE_NO_DAEMON": "1",
        "SCCACHE_IDLE_TIMEOUT": "60",
    }
    if len(endpoint) >= 100 or len(os.fsencode(notification)) >= 100:
        raise RuntimeError("socket path is too long for the isolated endpoint")
    listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    listener.settimeout(20)
    listener.bind(str(notification))
    listener.listen(1)
    log_file = (evidence / f"{name}.log").open("xb")
    child = subprocess.Popen(
        ["sccache"], env=environment, stdout=log_file, stderr=log_file
    )
    log_file.close()
    try:
        with listener:
            connection, _ = listener.accept()
            with connection:
                connection.settimeout(20)
                size = struct.unpack(">I", read_exact(connection, 4))[0]
                if size > 4096:
                    raise RuntimeError("startup notification exceeds limit")
                message = read_exact(connection, size)
        if len(message) < 4:
            raise RuntimeError(
                "foreground server returned a malformed startup notification"
            )
        variant = struct.unpack("<I", message[:4])[0]
        if variant == 1 and len(message) == 4:
            raise EndpointInUse("isolated endpoint is already occupied")
        if variant != 0 or len(message) < 12:
            raise RuntimeError("foreground server did not report successful startup")
        length = struct.unpack("<Q", message[4:12])[0]
        if length != len(message) - 12 or message[12:].decode("utf-8") != endpoint:
            raise RuntimeError("server reported an unexpected listening endpoint")
        if child.poll() is not None:
            raise RuntimeError("server exited after startup")
        return child, endpoint
    except BaseException:
        if not stop_child(child):
            raise RuntimeError(
                f"owned server cleanup unconfirmed; evidence: {evidence}"
            ) from None
        raise


def stop_child(child: subprocess.Popen) -> bool:
    if child.poll() is not None:
        return True
    try:
        child.terminate()
    except ProcessLookupError:
        pass
    except OSError:
        return False
    try:
        child.wait(timeout=10)
        return True
    except subprocess.TimeoutExpired:
        try:
            child.kill()
        except ProcessLookupError:
            pass
        except OSError:
            return False
        try:
            child.wait(timeout=10)
            return True
        except subprocess.TimeoutExpired:
            return False


def stop_children(children: list[subprocess.Popen]) -> list[int]:
    failed = []
    for child in reversed(children):
        try:
            if not stop_child(child):
                failed.append(child.pid)
        except Exception:  # noqa: BLE001 -- cleanup must still attempt every owned child
            failed.append(child.pid)
    return failed


def connect(endpoint: str) -> None:
    if not endpoint.startswith(r"\x00"):
        raise RuntimeError("expected an abstract Unix socket")
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
        client.settimeout(5)
        client.connect("\0" + endpoint[4:])


def check_version(evidence: Path) -> None:
    child = subprocess.Popen(
        ["sccache", "--version"], stdout=subprocess.PIPE, stderr=subprocess.STDOUT
    )
    output = bytearray()
    try:
        assert child.stdout is not None
        deadline = time.monotonic() + 10
        with selectors.DefaultSelector() as selector:
            selector.register(child.stdout, selectors.EVENT_READ)
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0 or not selector.select(remaining):
                    raise RuntimeError("sccache version probe timed out")
                chunk = os.read(child.stdout.fileno(), 129 - len(output))
                if not chunk:
                    break
                output.extend(chunk)
                if len(output) > 128:
                    raise RuntimeError("sccache version output exceeds limit")
        if child.wait(timeout=max(0.01, deadline - time.monotonic())) != 0:
            raise RuntimeError("sccache version probe failed")
        if output.decode("utf-8").strip() != "sccache 0.10.0":
            raise RuntimeError("foreground probe requires exactly sccache 0.10.0")
    finally:
        try:
            with (evidence / "version.log").open("xb") as stream:
                stream.write(output)
        finally:
            if not stop_child(child):
                raise RuntimeError(
                    f"version probe cleanup unconfirmed; evidence: {evidence}"
                )


def main() -> int:
    evidence = EVIDENCE_BASE / uuid.uuid4().hex
    evidence.mkdir(parents=True)
    print(f"Probe evidence: {evidence}", flush=True)

    def cancelled(_signum: int, _frame: object) -> None:
        raise SystemExit("probe interrupted; owned children are being stopped")

    signal.signal(signal.SIGTERM, cancelled)
    check_version(evidence)
    root = Path(tempfile.mkdtemp(prefix="scc-owned-", dir="/tmp"))
    children: list[subprocess.Popen] = []
    try:
        first, first_endpoint = start_server(root, evidence, "first")
        children.append(first)
        try:
            unexpected, _ = start_server(root, evidence, "collision", first_endpoint)
        except EndpointInUse:
            connect(first_endpoint)
        else:
            children.append(unexpected)
            raise RuntimeError("server unexpectedly acquired an occupied endpoint")
        second, second_endpoint = start_server(root, evidence, "second")
        children.append(second)
        connect(first_endpoint)
        connect(second_endpoint)
        if not stop_child(second):
            raise RuntimeError("second owned server did not stop")
        connect(first_endpoint)
        print(f"Owned foreground server isolation passed; evidence: {evidence}")
        return 0
    finally:
        failed = stop_children(children)
        if failed:
            raise RuntimeError(
                f"owned server cleanup unconfirmed for {failed}; evidence: {evidence}"
            )


if __name__ == "__main__":
    raise SystemExit(main())
