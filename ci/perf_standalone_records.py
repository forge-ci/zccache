"""Typed records of a standalone campaign: identity, provenance and samples."""

from __future__ import annotations

from dataclasses import dataclass, field
from enum import Enum

from ci.perf_records import FLATTEN, JSON_KEY, OMIT_NONE, JsonObject, to_json


@dataclass(frozen=True, slots=True)
class BenchmarkTest:
    """One registered benchmark test of one language."""

    language: str
    test: str

    def to_wire(self) -> list[str]:
        return [self.language, self.test]


@dataclass(frozen=True, slots=True)
class DockerIdentity:
    """The `docker info` facts that do not change while a campaign runs."""

    id: str | None = field(metadata={JSON_KEY: "ID"})
    name: str | None = field(metadata={JSON_KEY: "Name"})
    server_version: str | None = field(metadata={JSON_KEY: "ServerVersion"})
    driver: str | None = field(metadata={JSON_KEY: "Driver"})
    operating_system: str | None = field(metadata={JSON_KEY: "OperatingSystem"})
    os_type: str | None = field(metadata={JSON_KEY: "OSType"})
    architecture: str | None = field(metadata={JSON_KEY: "Architecture"})
    ncpu: int | None = field(metadata={JSON_KEY: "NCPU"})
    mem_total: int | None = field(metadata={JSON_KEY: "MemTotal"})
    docker_root_dir: str | None = field(metadata={JSON_KEY: "DockerRootDir"})
    kernel_version: str | None = field(metadata={JSON_KEY: "KernelVersion"})


def parse_docker_identity(info: JsonObject) -> DockerIdentity:
    return DockerIdentity(
        id=info.text("ID"),
        name=info.text("Name"),
        server_version=info.text("ServerVersion"),
        driver=info.text("Driver"),
        operating_system=info.text("OperatingSystem"),
        os_type=info.text("OSType"),
        architecture=info.text("Architecture"),
        ncpu=info.integer("NCPU"),
        mem_total=info.integer("MemTotal"),
        docker_root_dir=info.text("DockerRootDir"),
        kernel_version=info.text("KernelVersion"),
    )


@dataclass(frozen=True, slots=True)
class HostFacts:
    node: str
    platform: str
    machine: str
    processor: str
    cpu_count: int | None
    docker: DockerIdentity


@dataclass(frozen=True, slots=True)
class HostIdentity:
    facts: HostFacts = field(metadata={FLATTEN: True})
    fingerprint: str


def parse_host_identity(host: JsonObject) -> HostIdentity:
    return HostIdentity(
        facts=HostFacts(
            node=host.need_text("node"),
            platform=host.need_text("platform"),
            machine=host.need_text("machine"),
            processor=host.need_text("processor"),
            cpu_count=host.integer("cpu_count"),
            docker=parse_docker_identity(host.need_child("docker")),
        ),
        fingerprint=host.need_text("fingerprint"),
    )


@dataclass(frozen=True, slots=True)
class ToolVersions:
    rustc: str
    clang: str
    sccache: str
    emscripten: str
    soldr: str


def parse_tool_versions(versions: JsonObject) -> ToolVersions:
    return ToolVersions(
        rustc=versions.need_text("rustc"),
        clang=versions.need_text("clang"),
        sccache=versions.need_text("sccache"),
        emscripten=versions.need_text("emscripten"),
        soldr=versions.need_text("soldr"),
    )


@dataclass(frozen=True, slots=True)
class FixtureHashes:
    """SHA-256 of each prebuilt executable the timed samples reuse."""

    perf_bench_test: str
    zccache_ci: str = field(metadata={JSON_KEY: "zccache-ci"})


@dataclass(frozen=True, slots=True)
class Fixture:
    artifacts: FixtureHashes


@dataclass(frozen=True, slots=True)
class VerifiedTools:
    """Output of the container's `verify` step, and the command that ran it."""

    versions: ToolVersions
    fixture_hashes: FixtureHashes
    command: list[str]


@dataclass(frozen=True, slots=True)
class CampaignIdentity:
    commit: str
    ref: str
    dirty: bool
    image_digest: str
    host_fingerprint: str
    inventory: list[list[str]]
    attempts: int
    fixture: Fixture


# `dirty` is absent: a campaign only starts from a clean checkout.
RESUME_FIELDS = (
    "commit",
    "ref",
    "image_digest",
    "host_fingerprint",
    "inventory",
    "attempts",
    "fixture",
)


def validate_resume_identity(existing: JsonObject, current: CampaignIdentity) -> None:
    for name in RESUME_FIELDS:
        recorded = existing.value(name)
        wanted = to_json(getattr(current, name))
        if recorded != wanted:
            raise ValueError(
                f"resume identity mismatch for {name}: {recorded!r} != {wanted!r}"
            )


def parse_campaign_identity(identity: JsonObject) -> CampaignIdentity:
    artifacts = identity.need_child("fixture").need_child("artifacts")
    return CampaignIdentity(
        commit=identity.need_text("commit"),
        ref=identity.need_text("ref"),
        dirty=identity.need_flag("dirty"),
        image_digest=identity.need_text("image_digest"),
        host_fingerprint=identity.need_text("host_fingerprint"),
        inventory=[
            [item for item in entry if isinstance(item, str)]
            for entry in identity.items("inventory") or []
            if isinstance(entry, list)
        ],
        attempts=identity.need_integer("attempts"),
        fixture=Fixture(
            FixtureHashes(
                perf_bench_test=artifacts.need_text("perf_bench_test"),
                zccache_ci=artifacts.need_text("zccache-ci"),
            )
        ),
    )


class CachePhase(Enum):
    """Which cache path a measured row exercised."""

    WARM_HIT = "warm-hit-path"
    COLD_MISS = "cold-miss-path"
    UNKNOWN = "unknown"


def parse_cache_phase(value: str | None) -> CachePhase:
    try:
        return CachePhase(value)
    except ValueError:
        return CachePhase.UNKNOWN


@dataclass(frozen=True, slots=True)
class CacheTelemetryRow:
    attempt: int | None
    benchmark: str | None
    scenario: str | None
    cache_phase: CachePhase
    cache_bytes_reported: bool | None
    bare_cache_bytes: int | None
    sccache_cache_bytes: int | None
    zccache_cache_bytes: int | None


@dataclass(frozen=True, slots=True)
class CacheTelemetry:
    warm_hit_path_rows: int
    cold_miss_path_rows: int
    fallback_count: int
    rows: list[CacheTelemetryRow]


def parse_cache_telemetry(telemetry: JsonObject) -> CacheTelemetry:
    return CacheTelemetry(
        warm_hit_path_rows=telemetry.need_integer("warm_hit_path_rows"),
        cold_miss_path_rows=telemetry.need_integer("cold_miss_path_rows"),
        fallback_count=telemetry.need_integer("fallback_count"),
        rows=[
            CacheTelemetryRow(
                attempt=row.integer("attempt"),
                benchmark=row.text("benchmark"),
                scenario=row.text("scenario"),
                cache_phase=parse_cache_phase(row.text("cache_phase")),
                cache_bytes_reported=row.flag("cache_bytes_reported"),
                bare_cache_bytes=row.integer("bare_cache_bytes"),
                sccache_cache_bytes=row.integer("sccache_cache_bytes"),
                zccache_cache_bytes=row.integer("zccache_cache_bytes"),
            )
            for row in telemetry.need_children("rows")
        ],
    )


@dataclass(frozen=True, slots=True)
class SampleArtifacts:
    """Evidence of one sample, as paths relative to the campaign directory."""

    summary_json: str
    summary_markdown: str
    result_file: str = field(metadata={JSON_KEY: "result"})
    resource_usage: str
    raw_logs: list[str]
    attempt_json: list[str]

    def paths(self) -> list[str]:
        return [
            self.summary_json,
            self.summary_markdown,
            self.result_file,
            self.resource_usage,
            *self.raw_logs,
            *self.attempt_json,
        ]


def parse_sample_artifacts(artifacts: JsonObject | None) -> SampleArtifacts:
    if artifacts is None:
        raise ValueError("completed campaign result has no artifact index")
    if artifacts.items("raw_logs") is None or artifacts.items("attempt_json") is None:
        raise ValueError("completed campaign result has invalid sample artifacts")
    summary_json = artifacts.text("summary_json")
    summary_markdown = artifacts.text("summary_markdown")
    result_file = artifacts.text("result")
    resource_usage = artifacts.text("resource_usage")
    raw_logs = artifacts.texts("raw_logs")
    attempt_json = artifacts.texts("attempt_json")
    if (
        summary_json is None
        or summary_markdown is None
        or result_file is None
        or resource_usage is None
        or raw_logs is None
        or attempt_json is None
    ):
        raise ValueError("completed campaign result has an invalid artifact path")
    return SampleArtifacts(
        summary_json=summary_json,
        summary_markdown=summary_markdown,
        result_file=result_file,
        resource_usage=resource_usage,
        raw_logs=raw_logs,
        attempt_json=attempt_json,
    )


@dataclass(frozen=True, slots=True)
class SampleResult:
    """One recorded sample of the campaign index."""

    language: str
    test: str
    # None in campaign files from before #1458, which only recorded successes.
    passed: bool | None = field(metadata={OMIT_NONE: True})
    peak_rss_bytes: int | None
    command: list[str]
    cache_telemetry: CacheTelemetry
    artifacts: SampleArtifacts
    failure: str | None = field(default=None, metadata={OMIT_NONE: True})

    @property
    def test_key(self) -> BenchmarkTest:
        return BenchmarkTest(self.language, self.test)

    @property
    def met_floor(self) -> bool:
        return self.passed is not False


def parse_sample_result(item: JsonObject) -> SampleResult:
    return SampleResult(
        language=item.need_text("language"),
        test=item.need_text("test"),
        passed=item.flag("passed"),
        peak_rss_bytes=item.integer("peak_rss_bytes"),
        command=item.need_texts("command"),
        cache_telemetry=parse_cache_telemetry(item.need_child("cache_telemetry")),
        artifacts=parse_sample_artifacts(item.child("artifacts")),
        failure=item.text("failure"),
    )


@dataclass(frozen=True, slots=True)
class CampaignCommands:
    image_build: list[str]
    benchmark_build: list[str]
    verify: list[str]


@dataclass(frozen=True, slots=True)
class Campaign:
    """`campaign.json`."""

    schema_version: int
    identity: CampaignIdentity
    host: HostIdentity
    tool_versions: ToolVersions
    commands: CampaignCommands
    results: list[SampleResult]


def parse_campaign(document: JsonObject) -> Campaign:
    commands = document.need_child("commands")
    return Campaign(
        schema_version=document.need_integer("schema_version"),
        identity=parse_campaign_identity(document.need_child("identity")),
        host=parse_host_identity(document.need_child("host")),
        tool_versions=parse_tool_versions(document.need_child("tool_versions")),
        commands=CampaignCommands(
            image_build=commands.need_texts("image_build"),
            benchmark_build=commands.need_texts("benchmark_build"),
            verify=commands.need_texts("verify"),
        ),
        results=[
            parse_sample_result(item) for item in document.need_children("results")
        ],
    )


@dataclass(frozen=True, slots=True)
class SampleInvalidity:
    """`infrastructure-invalid.json`: why a timed sample was thrown away."""

    valid: bool
    invalid_reasons: list[str]


@dataclass(frozen=True, slots=True)
class SampleInfrastructure:
    """The `infrastructure` section the host adds to a sample's guard summary."""

    valid: bool
    invalid_reasons: list[str]
    fallback_count: int
    cache_telemetry: CacheTelemetry
    fallback_contract: str


@dataclass(frozen=True, slots=True)
class SampleProvenance:
    """The host-side facts merged into a guard summary's `metadata`."""

    git_sha: str
    git_ref: str
    dirty: bool
    image_digest: str
    host_fingerprint: str
    docker_command: list[str]
