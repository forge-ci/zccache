"""Soldr-embedded mixed-language performance campaign for issue #1117."""

from __future__ import annotations

import hashlib
import re
import shutil
import statistics
import subprocess
import time
from dataclasses import dataclass, field, fields, replace
from enum import Enum
from pathlib import Path

from ci import perf_local, perf_standalone
from ci import typed_env as _env
from ci.perf_local_results import PerfLayout
from ci.perf_records import (
    FLATTEN,
    JsonObject,
    dump_record,
    parse_json_object,
)
from ci.perf_standalone_records import HostIdentity, parse_host_identity

REPO_ROOT = Path(__file__).resolve().parents[1]
FIXTURE_ROOT = REPO_ROOT / "perf/fixtures/embedded-mixed"
IMAGE = "zccache-perf-embedded-runner:1"
RESULTS_ROOT = REPO_ROOT / ".perf-local/results/embedded-mixed"
DOCKERFILE = REPO_ROOT / "ci/docker/embedded-perf.Dockerfile"
ENTRYPOINT = REPO_ROOT / "ci/docker/embedded_perf_entrypoint.sh"
SCENARIO = REPO_ROOT / "perf/scenarios/embedded-lifecycle/run.sh"
SOLDR_HOME_VOLUME = "zccache-perf-embedded-soldr-home"


class Language(Enum):
    RUST = "rust"
    C = "c"
    CPP = "cpp"
    EMSCRIPTEN = "emscripten"

    def to_wire(self) -> str:
        return self.value


class Lifecycle(Enum):
    """The phases every sample runs, in this order."""

    DAEMON_START = "daemon-start"
    DAEMON_COLD = "daemon-cold"
    LOCAL_HIT = "local-hit"
    SIBLING_HIT = "sibling-hit"
    TARGET_NOOP = "target-noop"

    def to_wire(self) -> str:
        return self.value


LANGUAGES = tuple(Language)
LIFECYCLES = tuple(Lifecycle)


@dataclass(frozen=True, slots=True)
class SourceIdentity:
    """What a sample measured; every sample of a campaign must agree on it."""

    zccache_sha: str
    soldr_sha: str
    image_digest: str
    host_fingerprint: str
    fixture_sha256: str


@dataclass(frozen=True, slots=True)
class CampaignIdentity:
    source: SourceIdentity = field(metadata={FLATTEN: True})
    repeat: int
    languages: list[Language]


@dataclass(frozen=True, slots=True)
class CampaignSample:
    language: Language
    sample: int
    path: str
    elapsed_seconds: float
    docker_command: list[str]


@dataclass(frozen=True, slots=True)
class CampaignCommands:
    image_build: list[str]


@dataclass(frozen=True, slots=True)
class Campaign:
    """`campaign.json`."""

    schema_version: int
    identity: CampaignIdentity
    host: HostIdentity
    commands: CampaignCommands
    samples: list[CampaignSample]


@dataclass(frozen=True, slots=True)
class SampleKey:
    language: Language
    sample: int


@dataclass(frozen=True, slots=True)
class PhaseTimes:
    wall_ms: int
    user_cpu_ms: int
    system_cpu_ms: int


@dataclass(frozen=True, slots=True)
class EmbeddedSample:
    """One validated `result.json`: the timings the repeat summary needs."""

    sample_dir: Path
    phases: dict[Lifecycle, PhaseTimes]


@dataclass(frozen=True, slots=True)
class SampleDistribution:
    count: int
    min: int
    median: float
    mad: float
    max: int


@dataclass(frozen=True, slots=True)
class PhaseDistributions:
    wall_ms: SampleDistribution
    user_cpu_ms: SampleDistribution
    system_cpu_ms: SampleDistribution


@dataclass(frozen=True, slots=True)
class FloorDossier:
    observed_floor_ms: int
    median_ms: float
    mad_ms: float
    required_work: str
    acceptance: str


@dataclass(frozen=True, slots=True)
class RepeatSummary:
    """`repeat-summary.json`."""

    schema_version: int
    language: Language
    samples: list[str]
    distributions: dict[Lifecycle, PhaseDistributions]
    floor_dossiers: dict[Lifecycle, FloorDossier]


def fixture_sha256(root: Path = FIXTURE_ROOT) -> str:
    """Hash fixture paths and bytes while excluding generated state."""
    digest = hashlib.sha256()
    for path in sorted(item for item in root.rglob("*") if item.is_file()):
        relative = path.relative_to(root)
        if any(part in {".git", "target"} for part in relative.parts):
            continue
        digest.update(relative.as_posix().encode("utf-8"))
        digest.update(b"\0")
        digest.update(path.read_bytes())
        digest.update(b"\0")
    return digest.hexdigest()


def validate_resume_identity(existing: JsonObject, current: CampaignIdentity) -> None:
    wanted = parse_json_object(dump_record(current))
    for name in (
        "zccache_sha",
        "soldr_sha",
        "image_digest",
        "host_fingerprint",
        "fixture_sha256",
        "repeat",
        "languages",
    ):
        if existing.value(name) != wanted.value(name):
            raise ValueError(
                f"embedded campaign resume identity mismatch for {name}: {existing.value(name)!r} != {wanted.value(name)!r}"
            )


def _is_nonnegative_int(value: int | None) -> bool:
    return value is not None and value >= 0


def _is_hex(value: str | None, length: int) -> bool:
    return (
        value is not None and re.fullmatch(rf"[0-9a-f]{{{length}}}", value) is not None
    )


def _validate_phase(
    phase_name: str, phase: JsonObject | None, results_dir: Path
) -> list[str]:
    if phase is None:
        return [f"{phase_name} phase is not an object"]
    failures: list[str] = []
    required_nonnegative = (
        "wall_ms",
        "user_cpu_ms",
        "system_cpu_ms",
        "ttfb_ms",
        "output_bytes",
        "peak_command_rss_bytes",
        "cache_bytes",
        "artifact_count",
        "artifact_bytes",
        "compilations",
        "hits",
        "misses",
        "non_cacheable",
    )
    for name in required_nonnegative:
        if not _is_nonnegative_int(phase.integer(name)):
            failures.append(f"{phase_name} has invalid {name}")
    if phase.value("name") != phase_name:
        failures.append(f"{phase_name} phase name does not match its key")
    wall_ms = phase.integer("wall_ms")
    ttfb_ms = phase.integer("ttfb_ms")
    if wall_ms == 0:
        failures.append(f"{phase_name} wall time is zero")
    if phase.integer("peak_command_rss_bytes") == 0:
        failures.append(f"{phase_name} command RSS is zero")
    if wall_ms is not None and ttfb_ms is not None and ttfb_ms > wall_ms >= 0:
        failures.append(f"{phase_name} TTFB exceeds wall time")
    if phase.texts("command") is None:
        failures.append(f"{phase_name} exact command is missing")
    if phase.text("working_directory") is None:
        failures.append(f"{phase_name} working directory is missing")
    if phase.child("phase_profile") is None:
        failures.append(f"{phase_name} phase profile is missing")
    if not _is_hex(phase.text("artifact_sha256"), 64):
        failures.append(f"{phase_name} artifact SHA-256 is invalid")
    artifacts = phase.child("artifacts")
    if artifacts is None:
        failures.append(f"{phase_name} artifact index is missing")
    else:
        required_artifacts = {
            "command_log",
            "resource_usage",
            "cache_report",
            "output_manifest",
        }
        if artifacts.keys() != required_artifacts:
            failures.append(f"{phase_name} artifact index is incomplete")
        for relative in artifacts.members.values():
            if not isinstance(relative, str) or not (results_dir / relative).is_file():
                failures.append(f"{phase_name} evidence is missing: {relative!r}")
    return failures


def _phase(phases: JsonObject, lifecycle: Lifecycle) -> JsonObject | None:
    """The recorded phase: empty when absent, None when it is not an object."""
    name = lifecycle.to_wire()
    return phases.child(name) if phases.has(name) else JsonObject({})


def _validate_cache_semantics(phases: JsonObject) -> list[str]:
    """Check that the phases did the cache work their lifecycle stands for."""
    failures: list[str] = []
    cold = _phase(phases, Lifecycle.DAEMON_COLD)
    noop = _phase(phases, Lifecycle.TARGET_NOOP)
    cold_misses = None if cold is None else cold.integer("misses")
    if cold is not None and (
        cold_misses is None or cold_misses <= 0 or cold.integer("hits") != 0
    ):
        failures.append("daemon-cold did not record a pure cache miss")
    for lifecycle in (Lifecycle.LOCAL_HIT, Lifecycle.SIBLING_HIT):
        phase = _phase(phases, lifecycle)
        if phase is not None and (
            phase.integer("hits") != cold_misses or phase.integer("misses") != 0
        ):
            failures.append(
                f"{lifecycle.to_wire()} did not replay every cold miss as a cache hit"
            )
    if noop is not None and any(
        noop.integer(name) != 0
        for name in ("compilations", "hits", "misses", "non_cacheable")
    ):
        failures.append("target-noop performed compiler or cache work")
    comparable: list[str | None] = []
    for lifecycle in (
        Lifecycle.DAEMON_COLD,
        Lifecycle.LOCAL_HIT,
        Lifecycle.SIBLING_HIT,
        Lifecycle.TARGET_NOOP,
    ):
        phase = _phase(phases, lifecycle)
        if phase is None:
            continue
        comparable.append(phase.text("artifact_sha256"))
        if (phase.integer("artifact_count") or 0) <= 0 or (
            phase.integer("artifact_bytes") or 0
        ) <= 0:
            failures.append(f"{lifecycle.to_wire()} recorded no build artifacts")
    if len(set(comparable)) > 1:
        failures.append("artifact hashes differ across lifecycle phases")
    return failures


def parse_language(value: str | None) -> Language | None:
    try:
        return Language(value)
    except ValueError:
        return None


def validate_embedded_result(result: JsonObject, results_dir: Path) -> list[str]:
    """Return every hard-gate failure for one language sample."""
    failures: list[str] = []
    if result.integer("schema_version") != 1:
        failures.append("unsupported embedded result schema")
    language = parse_language(result.text("language"))
    if language is None:
        failures.append(f"unknown embedded language {result.value('language')!r}")
    try:
        perf_local.validate_infrastructure_result(result, results_dir)
    except ValueError as error:
        failures.append(str(error))

    if language is not Language.RUST and "zccache-soldr" not in (
        result.text("compiler_command") or ""
    ):
        failures.append("compiler command bypassed zccache-soldr")
    if result.flag("embedded_zccache_observed") is not True:
        failures.append("fixture did not prove an embedded zccache invocation")

    if not _is_hex(result.text("fixture_sha256"), 64):
        failures.append("invalid fixture_sha256")
    if not _is_hex(result.text("host_fingerprint"), 64):
        failures.append("invalid host_fingerprint")
    if not _is_hex(result.text("soldr_sha"), 40):
        failures.append("invalid soldr_sha")
    if not _is_hex(result.text("zccache_sha"), 40):
        failures.append("invalid zccache_sha")
    image_digest = result.text("image_digest") or ""
    if not image_digest.startswith("sha256:") or not _is_hex(
        image_digest.removeprefix("sha256:"), 64
    ):
        failures.append("invalid image_digest")
    versions = result.child("tool_versions") or JsonObject({})
    if not all(
        (versions.text(tool) or "").strip()
        for tool in ("soldr", "rustc", "clang", "emscripten")
    ):
        failures.append("tool version provenance is incomplete")
    for name in ("peak_daemon_rss_bytes", "peak_compile_rss_bytes"):
        if (result.integer(name) or 0) <= 0:
            failures.append(f"invalid {name}")

    recorded = result.child("phases")
    phases = recorded or JsonObject({})
    if recorded is None or recorded.keys() != {item.to_wire() for item in LIFECYCLES}:
        failures.append("embedded lifecycle inventory is incomplete")
    for lifecycle in LIFECYCLES:
        name = lifecycle.to_wire()
        if phases.has(name):
            failures.extend(_validate_phase(name, phases.child(name), results_dir))
    failures.extend(_validate_cache_semantics(phases))
    return failures


def _distribution(values: list[int]) -> SampleDistribution:
    ordered = sorted(values)
    median = statistics.median(ordered)
    return SampleDistribution(
        count=len(ordered),
        min=ordered[0],
        median=median,
        mad=statistics.median(abs(value - median) for value in ordered),
        max=ordered[-1],
    )


def _floor_dossier(lifecycle: Lifecycle, wall: SampleDistribution) -> FloorDossier:
    return FloorDossier(
        observed_floor_ms=wall.min,
        median_ms=wall.median,
        mad_ms=wall.mad,
        required_work=(
            "compiler plus zccache miss pipeline"
            if lifecycle is Lifecycle.DAEMON_COLD
            else "soldr front door plus required cache/build-system work"
        ),
        acceptance="screening distribution; profile material excess before ratcheting",
    )


def build_repeat_summary(
    language: Language, base_dir: Path, samples: list[EmbeddedSample]
) -> RepeatSummary:
    if not samples:
        raise ValueError("embedded repeat summary requires at least one sample")
    distributions: dict[Lifecycle, PhaseDistributions] = {}
    for lifecycle in LIFECYCLES:
        phases = [sample.phases[lifecycle] for sample in samples]
        distributions[lifecycle] = PhaseDistributions(
            wall_ms=_distribution([phase.wall_ms for phase in phases]),
            user_cpu_ms=_distribution([phase.user_cpu_ms for phase in phases]),
            system_cpu_ms=_distribution([phase.system_cpu_ms for phase in phases]),
        )
    return RepeatSummary(
        schema_version=1,
        language=language,
        samples=[
            sample.sample_dir.relative_to(base_dir).as_posix() for sample in samples
        ],
        distributions=distributions,
        floor_dossiers={
            lifecycle: _floor_dossier(lifecycle, distribution.wall_ms)
            for lifecycle, distribution in distributions.items()
        },
    )


def write_json(path: Path, payload: object) -> None:
    path.write_text(dump_record(payload), encoding="utf-8")


def recipe_sha256() -> str:
    digest = hashlib.sha256()
    for path in (DOCKERFILE, ENTRYPOINT, SCENARIO):
        digest.update(path.relative_to(REPO_ROOT).as_posix().encode())
        digest.update(b"\0")
        digest.update(path.read_bytes())
        digest.update(b"\0")
    return digest.hexdigest()


def _image_digest(image: str = IMAGE) -> str:
    return subprocess.run(
        ["docker", "image", "inspect", "--format", "{{.Id}}", image],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=True,
    ).stdout.strip()


def build_images(*, rebuild: bool) -> list[str]:
    """Ensure the prepared standalone base and embedded runner are current."""
    perf_standalone._build_image(rebuild)
    standalone_digest = _image_digest(perf_standalone.IMAGE)
    inspected = subprocess.run(
        [
            "docker",
            "image",
            "inspect",
            "--format",
            "{{json .Config.Labels}}",
            IMAGE,
        ],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    try:
        labels = parse_json_object(
            inspected.stdout if inspected.returncode == 0 else "{}"
        )
    except ValueError:
        labels = JsonObject({})
    recipe = recipe_sha256()
    command = [
        "docker",
        "build",
        "--build-arg",
        f"EMBEDDED_RECIPE_SHA={recipe}",
        "--build-arg",
        f"STANDALONE_IMAGE_DIGEST={standalone_digest}",
        "--file",
        str(DOCKERFILE),
        "--tag",
        IMAGE,
        str(REPO_ROOT),
    ]
    if (
        rebuild
        or labels.value("org.zccache.embedded-perf.recipe") != recipe
        or labels.value("org.zccache.embedded-perf.standalone-image")
        != standalone_digest
    ):
        perf_local.run(command)
    return command


def default_campaign_dir(
    zccache_sha: str, soldr_sha: str, repeat: int, language: Language | None
) -> Path:
    selection = "all" if language is None else language.to_wire()
    return RESULTS_ROOT / (f"{zccache_sha[:12]}-{soldr_sha[:12]}-{selection}-r{repeat}")


def _docker_command(
    *,
    layout: PerfLayout,
    results_dir: Path,
    language: Language,
    identity: SourceIdentity,
    jobs: int,
    sample_index: int,
) -> list[str]:
    soldr_binary = layout.bin_soldr / "soldr"
    command = [
        "docker",
        "run",
        "--rm",
        "--network",
        "none",
        "--name",
        f"zccache-embedded-{language.to_wire()}-{sample_index:02d}",
        "-v",
        perf_local.host_volume(soldr_binary, "/usr/local/bin/soldr", "ro"),
        "-v",
        perf_local.host_volume(REPO_ROOT, "/zccache-src", "ro"),
        "-v",
        perf_local.host_volume(results_dir, "/results"),
        "-v",
        f"{SOLDR_HOME_VOLUME}:/root/.soldr",
        "-e",
        f"EMBEDDED_LANGUAGE={language.to_wire()}",
        "-e",
        f"FIXTURE_SHA256={identity.fixture_sha256}",
        "-e",
        f"SOLDR_SHA={identity.soldr_sha}",
        "-e",
        f"ZCCACHE_SHA={identity.zccache_sha}",
        "-e",
        f"IMAGE_DIGEST={identity.image_digest}",
        "-e",
        f"HOST_FINGERPRINT={identity.host_fingerprint}",
        "-e",
        f"CARGO_BUILD_JOBS={jobs}",
        "-e",
        "SOLDR_DAEMON_REQUIRED=1",
    ]
    for name, value in _env.snapshot().items():
        if name.startswith("ZCCACHE_"):
            command.extend(["-e", f"{name}={value}"])
    command.append(IMAGE)
    return command


def _read_result(sample_dir: Path) -> JsonObject:
    result_path = sample_dir / "result.json"
    if not result_path.is_file():
        raise RuntimeError(f"embedded sample did not produce {result_path}")
    result = parse_json_object(result_path.read_text(encoding="utf-8"))
    failures = validate_embedded_result(result, sample_dir)
    if failures:
        raise ValueError("invalid embedded sample: " + "; ".join(failures))
    return result


def _load_sample(sample_dir: Path) -> EmbeddedSample:
    phases = _read_result(sample_dir).need_child("phases")
    times: dict[Lifecycle, PhaseTimes] = {}
    for lifecycle in LIFECYCLES:
        phase = phases.need_child(lifecycle.to_wire())
        times[lifecycle] = PhaseTimes(
            wall_ms=phase.need_integer("wall_ms"),
            user_cpu_ms=phase.need_integer("user_cpu_ms"),
            system_cpu_ms=phase.need_integer("system_cpu_ms"),
        )
    return EmbeddedSample(sample_dir=sample_dir, phases=times)


def _sample_path(key: SampleKey) -> str:
    return f"{key.language.to_wire()}/sample-{key.sample:02d}"


def validate_completed_samples(campaign_dir: Path, campaign: JsonObject) -> None:
    identity = campaign.child("identity")
    if campaign.integer("schema_version") != 1 or identity is None:
        raise ValueError("embedded campaign metadata is malformed")
    seen: set[SampleKey] = set()
    for item in campaign.children("samples") or []:
        language = parse_language(item.text("language"))
        sample = item.integer("sample")
        if language is None or sample is None or sample < 1:
            raise ValueError("completed embedded sample metadata is malformed")
        key = SampleKey(language, sample)
        if item.value("path") != _sample_path(key):
            raise ValueError("completed embedded sample has no relative path")
        if key in seen:
            raise ValueError("completed embedded sample is duplicated")
        seen.add(key)
        result = _read_result(campaign_dir / _sample_path(key))
        if parse_language(result.text("language")) is not language:
            raise ValueError("completed embedded sample language drifted")
        for recorded in fields(SourceIdentity):
            if result.value(recorded.name) != identity.value(recorded.name):
                raise ValueError(f"completed embedded sample {recorded.name} drifted")


def parse_campaign(document: JsonObject, identity: CampaignIdentity) -> Campaign:
    """A validated campaign file, whose identity already matched `identity`."""
    return Campaign(
        schema_version=document.need_integer("schema_version"),
        identity=identity,
        host=parse_host_identity(document.need_child("host")),
        commands=CampaignCommands(
            document.need_child("commands").need_texts("image_build")
        ),
        samples=[
            CampaignSample(
                language=Language(item.need_text("language")),
                sample=item.need_integer("sample"),
                path=item.need_text("path"),
                elapsed_seconds=item.need_number("elapsed_seconds"),
                docker_command=item.need_texts("docker_command"),
            )
            for item in document.need_children("samples")
        ],
    )


def _render_markdown(campaign: Campaign) -> str:
    source = campaign.identity.source
    lines = [
        "# Soldr-embedded Linux Docker performance campaign",
        "",
        f"- zccache: `{source.zccache_sha}`",
        f"- soldr: `{source.soldr_sha}`",
        f"- image: `{source.image_digest}`",
        f"- samples per language: {campaign.identity.repeat}",
        "- runtime network: disabled",
        "",
        "| Language | Sample | Result |",
        "|---|---:|---|",
    ]
    for item in campaign.samples:
        lines.append(
            f"| {item.language.to_wire()} | {item.sample} | [{item.path}/result.json]({item.path}/result.json) |"
        )
    return "\n".join(lines) + "\n"


def run_embedded_campaign(
    layout: PerfLayout,
    *,
    jobs: int,
    repeat: int,
    rebuild_images: bool,
    resume: bool,
    language: Language | None,
) -> Path:
    zccache_sha = perf_standalone._ensure_clean_checkout()
    soldr_sha = perf_local.git_head(layout.soldr_src)
    soldr_binary = layout.bin_soldr / "soldr"
    if not soldr_binary.is_file():
        raise FileNotFoundError(f"soldr binary missing at {soldr_binary}")
    build_command = build_images(rebuild=rebuild_images)
    subprocess.run(
        ["docker", "volume", "create", SOLDR_HOME_VOLUME],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=True,
    )
    host = perf_standalone._host_identity()
    selected = LANGUAGES if language is None else (language,)
    identity = CampaignIdentity(
        source=SourceIdentity(
            zccache_sha=zccache_sha,
            soldr_sha=soldr_sha,
            image_digest=_image_digest(),
            host_fingerprint=host.fingerprint,
            fixture_sha256=fixture_sha256(),
        ),
        repeat=repeat,
        languages=list(selected),
    )
    campaign_dir = default_campaign_dir(zccache_sha, soldr_sha, repeat, language)
    campaign_dir.mkdir(parents=True, exist_ok=True)
    identity_path = campaign_dir / "campaign-identity.json"
    if identity_path.exists():
        if not resume:
            raise RuntimeError(
                f"campaign already exists: {campaign_dir}; pass --resume"
            )
        validate_resume_identity(
            parse_json_object(identity_path.read_text(encoding="utf-8")), identity
        )
    else:
        write_json(identity_path, identity)

    campaign_path = campaign_dir / "campaign.json"
    if resume and campaign_path.exists():
        document = parse_json_object(campaign_path.read_text(encoding="utf-8"))
        validate_resume_identity(document.child("identity") or JsonObject({}), identity)
        validate_completed_samples(campaign_dir, document)
        campaign = parse_campaign(document, identity)
    else:
        campaign = Campaign(
            schema_version=1,
            identity=identity,
            host=host,
            commands=CampaignCommands(build_command),
            samples=[],
        )
    completed = {SampleKey(item.language, item.sample) for item in campaign.samples}
    for selected_language in selected:
        samples: list[EmbeddedSample] = []
        for sample_index in range(1, repeat + 1):
            key = SampleKey(selected_language, sample_index)
            sample_dir = campaign_dir / _sample_path(key)
            if key in completed:
                samples.append(_load_sample(sample_dir))
                continue
            perf_standalone._require_quiet_host()
            if sample_dir.exists():
                shutil.rmtree(sample_dir)
            sample_dir.mkdir(parents=True, exist_ok=False)
            command = _docker_command(
                layout=layout,
                results_dir=sample_dir,
                language=selected_language,
                identity=identity.source,
                jobs=jobs,
                sample_index=sample_index,
            )
            started = time.monotonic()
            completed_run = subprocess.run(command, check=False)
            if completed_run.returncode != 0:
                raise RuntimeError(
                    f"embedded {selected_language.to_wire()} sample {sample_index} failed with status {completed_run.returncode}"
                )
            samples.append(_load_sample(sample_dir))
            finished = CampaignSample(
                language=selected_language,
                sample=sample_index,
                path=_sample_path(key),
                elapsed_seconds=round(time.monotonic() - started, 3),
                docker_command=command,
            )
            campaign = replace(campaign, samples=[*campaign.samples, finished])
            write_json(campaign_path, campaign)
            (campaign_dir / "README.md").write_text(
                _render_markdown(campaign), encoding="utf-8"
            )
        write_json(
            campaign_dir / selected_language.to_wire() / "repeat-summary.json",
            build_repeat_summary(selected_language, campaign_dir, samples),
        )
    return campaign_dir
