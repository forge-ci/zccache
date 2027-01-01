import json
import os
import shlex
import subprocess
from argparse import Namespace
from dataclasses import replace

import pytest

from ci import benchmark_stats, perf_sample_monitor, perf_standalone
from ci.perf_records import JsonObject, JsonValue, dump_record, parse_json_object
from ci.perf_sample_monitor import ContainerActivity, HostProcess
from ci.perf_standalone import ProcessCpu
from ci.perf_standalone_records import (
    RESUME_FIELDS,
    BenchmarkTest,
    CachePhase,
    CacheTelemetry,
    CacheTelemetryRow,
    Campaign,
    CampaignCommands,
    CampaignIdentity,
    Fixture,
    FixtureHashes,
    HostFacts,
    SampleArtifacts,
    SampleResult,
    ToolVersions,
    VerifiedTools,
    parse_campaign,
    parse_docker_identity,
    parse_sample_artifacts,
)

HASHES = FixtureHashes("b" * 64, "c" * 64)
NO_TELEMETRY = CacheTelemetry(0, 0, 0, [])
IDENTITY = CampaignIdentity(
    commit="a" * 40,
    ref="main",
    dirty=False,
    image_digest="sha256:image",
    host_fingerprint="host-a",
    inventory=[["c", "perf_c_zccache_vs_bare"]],
    attempts=5,
    fixture=Fixture(HASHES),
)


def _host(docker_id: str):
    docker = parse_docker_identity(JsonObject({"ID": docker_id, "NCPU": 8}))
    return perf_standalone.fingerprint_host(
        HostFacts("node", "linux", "x86_64", "cpu", 8, docker)
    )


def _sample(language: str, test: str, *, passed: bool | None) -> SampleResult:
    prefix = f"{language}/{test}"
    return SampleResult(
        language=language,
        test=test,
        passed=passed,
        peak_rss_bytes=None,
        command=["docker", "run"],
        cache_telemetry=NO_TELEMETRY,
        artifacts=SampleArtifacts(
            summary_json=f"{prefix}/perf-guard-summary.json",
            summary_markdown=f"{prefix}/perf-guard-summary.md",
            result_file=f"{prefix}/perf-guard-result.txt",
            resource_usage=f"{prefix}/resource-usage.txt",
            raw_logs=[f"{prefix}/attempt-1.log"],
            attempt_json=[f"{prefix}/attempt-1.json"],
        ),
        failure="below the floor" if passed is False else None,
    )


@pytest.mark.skipif(
    os.name != "posix" or os.geteuid() == 0,
    reason="POSIX non-root permissions are required to reproduce the handoff",
)
def test_host_enriches_a_container_summary_without_file_write_permission(tmp_path):
    summary_path = tmp_path / "perf-guard-summary.json"
    summary_path.write_text(json.dumps({"passed": False, "statuses": []}))
    summary_path.chmod(0o444)
    # The Linux Docker runner produces a root-owned 0644 file in a directory
    # owned by the invoking user. A non-root caller likewise cannot open this
    # fixture for writing, but owns the directory and can replace the entry.
    with pytest.raises(PermissionError):
        with summary_path.open("w"):
            pass
    enriched = perf_standalone._enrich_summary(
        summary_path, 0, IDENTITY, ["docker", "run"], NO_TELEMETRY, []
    )
    assert enriched.flag("passed") is False, "handoff must retain a failed perf floor"
    written = summary_path.read_text()
    assert json.loads(written)["metadata"]["git_sha"] == IDENTITY.commit
    assert written == dump_record(enriched)


def test_campaign_inventory_matches_registered_benchmarks():
    expected = [
        BenchmarkTest(language, test_name)
        for language in benchmark_stats.LANGUAGES
        for test_name in benchmark_stats.BENCHMARK_TESTS_BY_LANGUAGE[language]
    ]

    assert perf_standalone.campaign_inventory() == expected


def test_default_campaign_paths_separate_diagnostics_and_attempt_counts():
    diagnostic = perf_standalone.default_campaign_dir(
        "abcdef1234567890", "c++", "perf_response_file", 1
    )
    full = perf_standalone.default_campaign_dir("abcdef1234567890", None, None, 5)

    assert diagnostic.name == "abcdef123456-c-perf-response-file-a1"
    assert full.name == "abcdef123456-full-a5"


def test_docker_recipe_hash_covers_every_image_input():
    original = perf_standalone.recipe_sha256()
    assert len(original) == 64
    command = perf_standalone.docker_build_command()

    assert "--build-arg" in command
    assert f"CAMPAIGN_RECIPE_SHA={original}" in command
    assert set(perf_standalone.RECIPE_FILES) == {
        perf_standalone.DOCKERFILE,
        perf_standalone.REPO_ROOT / "ci/docker/standalone_perf_entrypoint.sh",
        perf_standalone.REPO_ROOT / "rust-toolchain.toml",
    }


def test_docker_command_uses_read_only_source_and_named_build_volumes(tmp_path):
    command = perf_standalone.docker_run_command(
        repo_root=tmp_path / "source",
        results_dir=tmp_path / "results",
        container_name="campaign-test",
        entrypoint_args=["verify"],
    )
    joined = shlex.join(command)

    assert f"type=bind,src={tmp_path / 'source'},dst=/src,readonly" in joined
    assert f"type=bind,src={tmp_path / 'results'},dst=/results" in joined
    assert (
        f"type=bind,src={tmp_path / 'results' / 'fixture'},dst=/artifacts,readonly"
        in joined
    )
    for volume, destination in perf_standalone.BUILD_VOLUMES.items():
        assert f"type=volume,src={volume},dst={destination}" in joined
    assert "zccache-standalone-artifacts" not in joined

    build = " ".join(perf_standalone._benchmark_build_command(tmp_path / "results"))
    fixture_mount = f"type=bind,src={tmp_path / 'results' / 'fixture'},dst=/artifacts"
    assert fixture_mount in build
    assert f"{fixture_mount},readonly" not in build


def test_pinned_tool_versions_are_required():
    versions = {
        "rustc": "rustc 1.102.0-nightly (fake)",
        "clang": "Ubuntu clang version 14.0.0",
        "sccache": "sccache 0.10.0",
        "emscripten": "emcc 3.1.74",
        "soldr": "soldr 0.8.16",
    }

    perf_standalone.validate_tool_versions(JsonObject(versions))

    for tool in versions:
        broken = dict(versions)
        broken[tool] = "missing or wrong"
        with pytest.raises(ValueError, match=tool):
            perf_standalone.validate_tool_versions(JsonObject(broken))


def test_resume_identity_rejects_commit_image_host_or_inventory_changes():
    recorded = json.loads(dump_record(IDENTITY))

    perf_standalone.validate_resume_identity(JsonObject(recorded), IDENTITY)

    for field in RESUME_FIELDS:
        changed = JsonObject({**recorded, field: "different"})
        with pytest.raises(ValueError, match=field):
            perf_standalone.validate_resume_identity(changed, IDENTITY)


def test_resume_mismatch_reports_both_recorded_json_values():
    recorded = json.loads(dump_record(replace(IDENTITY, inventory=[["c", "old"]])))

    with pytest.raises(ValueError) as error:
        perf_standalone.validate_resume_identity(JsonObject(recorded), IDENTITY)

    assert str(error.value) == (
        "resume identity mismatch for inventory: "
        "[['c', 'old']] != [['c', 'perf_c_zccache_vs_bare']]"
    )


def test_resume_reuses_recorded_fixture_without_rebuilding(tmp_path, monkeypatch):
    commit = "a" * 40
    versions = ToolVersions("pinned", "clang", "sccache", "emcc", "soldr")
    host = _host("docker-a")
    identity = replace(
        IDENTITY,
        commit=commit,
        ref="fix/perf-resume",
        host_fingerprint=host.fingerprint,
        inventory=[],
    )
    (tmp_path / "campaign-identity.json").write_text(
        dump_record(identity), encoding="utf-8"
    )

    monkeypatch.setattr(perf_standalone, "_ensure_clean_checkout", lambda: commit)
    monkeypatch.setattr(perf_standalone, "_selected_inventory", lambda *_: [])
    monkeypatch.setattr(perf_standalone, "_build_image", lambda *_: None)
    monkeypatch.setattr(perf_standalone, "_ensure_volumes", lambda: None)
    monkeypatch.setattr(
        perf_standalone,
        "_build_benchmark",
        lambda *_: pytest.fail("resume rebuilt the recorded benchmark fixture"),
    )
    monkeypatch.setattr(
        perf_standalone,
        "_tool_versions",
        lambda *_: VerifiedTools(versions, HASHES, ["docker", "verify"]),
    )
    monkeypatch.setattr(
        perf_standalone,
        "_host_identity",
        lambda: host,
    )
    monkeypatch.setattr(perf_standalone, "_image_digest", lambda: "sha256:image")
    monkeypatch.setattr(perf_standalone, "_git_output", lambda *_: "fix/perf-resume")

    result = perf_standalone.run_campaign(
        Namespace(
            language=None,
            test=None,
            attempts=5,
            output_dir=tmp_path,
            resume=True,
            rebuild_image=False,
        )
    )

    assert result == tmp_path

    tampered_hashes = replace(HASHES, zccache_ci="d" * 64)
    monkeypatch.setattr(
        perf_standalone,
        "_tool_versions",
        lambda *_: VerifiedTools(versions, tampered_hashes, ["docker", "verify"]),
    )
    monkeypatch.setattr(
        perf_standalone,
        "_run_sample",
        lambda *_: pytest.fail("resume sampled with a tampered fixture"),
    )

    with pytest.raises(ValueError, match="resume identity mismatch for fixture"):
        perf_standalone.run_campaign(
            Namespace(
                language=None,
                test=None,
                attempts=5,
                output_dir=tmp_path,
                resume=True,
                rebuild_image=False,
            )
        )


def test_verify_requires_hashes_for_every_reused_executable(tmp_path, monkeypatch):
    valid_versions = {
        "rustc": "rustc 1.102.0-nightly (fake)",
        "clang": "Ubuntu clang version 14.0.0",
        "sccache": "sccache 0.10.0",
        "emscripten": "emcc 3.1.74",
        "soldr": "soldr 0.8.16",
        "benchmark_sha256": "a" * 64,
        "zccache_ci_sha256": "b" * 64,
    }

    monkeypatch.setattr(
        perf_standalone,
        "_run",
        lambda *_args, **_kwargs: Namespace(stdout=json.dumps(valid_versions)),
    )
    tools = perf_standalone._tool_versions(tmp_path)
    command = tools.command

    assert set(json.loads(dump_record(tools.versions))) == set(
        perf_standalone.TOOL_VERSION_MARKERS
    )
    assert json.loads(dump_record(tools.fixture_hashes)) == {
        "perf_bench_test": "a" * 64,
        "zccache-ci": "b" * 64,
    }
    assert (
        f"type=bind,src={tmp_path / 'fixture'},dst=/artifacts,readonly"
        in shlex.join(command)
    )
    assert f"type=bind,src={tmp_path},dst=/results,readonly" in shlex.join(command)

    for artifact, missing_field in perf_standalone.FIXTURE_HASH_FIELDS.items():
        incomplete = dict(valid_versions)
        incomplete[missing_field] = ""
        monkeypatch.setattr(
            perf_standalone,
            "_run",
            lambda *_args, payload=incomplete, **_kwargs: Namespace(
                stdout=json.dumps(payload)
            ),
        )

        with pytest.raises(ValueError, match=artifact):
            perf_standalone._tool_versions(tmp_path)


def test_resume_requires_recorded_identity_before_container_work(tmp_path, monkeypatch):
    monkeypatch.setattr(perf_standalone, "_ensure_clean_checkout", lambda: "a" * 40)
    monkeypatch.setattr(perf_standalone, "_selected_inventory", lambda *_: [])
    monkeypatch.setattr(
        perf_standalone,
        "_build_image",
        lambda *_: pytest.fail("resume touched Docker without recorded identity"),
    )

    with pytest.raises(RuntimeError, match="cannot resume campaign without"):
        perf_standalone.run_campaign(
            Namespace(
                language=None,
                test=None,
                attempts=5,
                output_dir=tmp_path,
                resume=True,
                rebuild_image=False,
            )
        )


def test_invalid_or_fallback_sample_cannot_enter_campaign():
    valid = {
        "passed": True,
        "attempt_policy": "all-required",
        "attempt_count": 5,
        "command_failures": [],
        "missing_requirements": [],
        "infrastructure": {
            "valid": True,
            "invalid_reasons": [],
            "fallback_count": 0,
            "cache_telemetry": {
                "fallback_count": 0,
                "rows": [
                    {
                        "cache_phase": "warm-hit-path",
                        "cache_bytes_reported": True,
                        "bare_cache_bytes": 0,
                        "sccache_cache_bytes": 1024,
                        "zccache_cache_bytes": 512,
                    }
                ],
            },
        },
        "statuses": [
            {
                "samples": [
                    {
                        "attempt": attempt,
                        "attempt_json": f"attempt-{attempt}.json",
                        "raw_log": f"attempt-{attempt}.log",
                    }
                    for attempt in range(1, 6)
                ]
            }
        ],
    }

    perf_standalone.validate_sample_summary(JsonObject(valid), expected_attempts=5)

    cases = []
    for field, value in (
        ("passed", False),
        ("attempt_count", 4),
        ("command_failures", [2]),
        ("missing_requirements", ["emscripten warm"]),
    ):
        sample = json.loads(json.dumps(valid))
        sample[field] = value
        cases.append(sample)
    fallback = json.loads(json.dumps(valid))
    fallback["infrastructure"]["fallback_count"] = 1
    cases.append(fallback)
    missing_telemetry = json.loads(json.dumps(valid))
    missing_telemetry["infrastructure"].pop("cache_telemetry")
    cases.append(missing_telemetry)
    incomplete = json.loads(json.dumps(valid))
    incomplete["statuses"][0]["samples"].pop()
    cases.append(incomplete)

    for sample in cases:
        with pytest.raises(ValueError):
            perf_standalone.validate_sample_summary(
                JsonObject(sample), expected_attempts=5
            )


def test_busy_host_detection_uses_competing_container_cpu_and_process_names():
    assert perf_standalone.HOST_PROCESS_ENUMERATION_TIMEOUT_SECONDS >= 30

    assert not perf_standalone.busy_reasons(
        containers=[ContainerActivity("soldr-perf-local", 0.02)],
        process_names=[],
    )
    assert perf_standalone.busy_reasons(
        containers=[ContainerActivity("soldr-perf-local", 12.5)],
        process_names=[],
    ) == ["container soldr-perf-local is using 12.50% CPU"]
    assert perf_standalone.busy_reasons(
        containers=[],
        process_names=["perf_bench_test"],
    ) == ["host process perf_bench_test is active"]


def test_windows_process_activity_ignores_only_idle_orphan_rustc():
    first = {
        10: ProcessCpu("rustc", 20.0),
        20: ProcessCpu("unrelated", 5.0),
    }
    second = dict(first)

    assert perf_standalone.active_windows_process_names(first, second) == []

    second[10] = ProcessCpu("rustc", 20.5)
    assert perf_standalone.active_windows_process_names(first, second, 1.0) == []

    second[10] = ProcessCpu("rustc", 21.0)
    assert perf_standalone.active_windows_process_names(first, second, 1.0) == ["rustc"]

    second[10] = ProcessCpu("rustc", 20.0)
    second[30] = ProcessCpu("cargo", 2.0)
    assert perf_standalone.active_windows_process_names(first, second) == [
        "rustc",
        "cargo",
    ]


def test_sample_monitor_rejects_activity_that_starts_after_launch():
    class Process:
        waits = 0

        def wait(self, timeout):
            assert timeout == perf_sample_monitor.SAMPLE_MONITOR_INTERVAL_SECONDS
            self.waits += 1
            if self.waits == 1:
                raise subprocess.TimeoutExpired("sample", timeout)
            return 0

    process_samples = iter([[], ["perf_bench_test"]])
    sample = perf_sample_monitor.monitor_sample_process(
        Process(),  # pyright: ignore[reportArgumentType]
        "zccache-standalone-own-sample",
        lambda _finished: next(process_samples),
        lambda: [ContainerActivity("zccache-standalone-own-sample", 90.0)],
        perf_standalone.busy_reasons,
    )

    assert sample.returncode == 0
    assert sample.contamination == ["host process perf_bench_test is active"]


def test_linux_monitor_excludes_the_sample_container_process_tree():
    processes = [
        HostProcess(101, 1, "perf_bench_test"),
        HostProcess(102, 101, "em++"),
        HostProcess(103, 102, "clang"),
        HostProcess(201, 1, "sccache"),
    ]

    assert perf_sample_monitor.process_names_outside_container(
        processes, {101}, {101}
    ) == ["sccache"]


def test_sample_monitor_records_probe_failure_and_reaps_process():
    class Process:
        waits = 0

        def wait(self, timeout):
            self.waits += 1
            if self.waits == 1:
                raise subprocess.TimeoutExpired("sample", timeout)
            return 0

    process = Process()

    def failed_probe(_finished):
        raise RuntimeError("process enumeration unavailable")

    sample = perf_sample_monitor.monitor_sample_process(
        process,  # pyright: ignore[reportArgumentType]
        "zccache-standalone-own-sample",
        failed_probe,
        lambda: [],
        perf_standalone.busy_reasons,
    )

    assert sample.returncode == 0
    assert process.waits == 2
    assert sample.contamination == [
        "host process monitor failed: process enumeration unavailable"
    ]


def test_no_summary_contamination_is_quarantined_before_retry(tmp_path):
    sample_dir = tmp_path / "sample"
    sample_dir.mkdir()
    evidence = sample_dir / "attempt-1.log"
    evidence.write_bytes(b"contaminated evidence")

    with pytest.raises(RuntimeError, match="evidence retained"):
        perf_standalone._reject_contaminated_sample(
            sample_dir, ["host process perf_bench_test is active"]
        )
    (quarantine,) = tmp_path.glob("sample.contaminated-*")
    sample_dir.mkdir()
    (sample_dir / "attempt-1.log").write_bytes(b"clean retry")

    assert (quarantine / "attempt-1.log").read_bytes() == b"contaminated evidence"
    invalid = json.loads(
        (quarantine / "infrastructure-invalid.json").read_text(encoding="utf-8")
    )
    assert invalid["valid"] is False
    assert evidence.read_bytes() == b"clean retry"


def test_host_fingerprint_input_ignores_dynamic_docker_state():
    first: dict[str, JsonValue] = {
        "ID": "host-id",
        "Name": "docker-desktop",
        "ServerVersion": "28.5.1",
        "NCPU": 8,
        "MemTotal": 8_000_000,
        "ContainersRunning": 1,
        "SystemTime": "first",
    }
    second: dict[str, JsonValue] = {
        **first,
        "ContainersRunning": 9,
        "SystemTime": "second",
    }

    assert parse_docker_identity(JsonObject(first)) == parse_docker_identity(
        JsonObject(second)
    )

    second["NCPU"] = 16
    assert parse_docker_identity(JsonObject(first)) != parse_docker_identity(
        JsonObject(second)
    )


def test_dockerfile_pins_all_campaign_tools():
    dockerfile = (
        perf_standalone.REPO_ROOT / "ci/docker/standalone-perf.Dockerfile"
    ).read_text(encoding="utf-8")

    assert "emscripten/emsdk:3.1.74@sha256:" in dockerfile
    assert "SOLDR_VERSION=0.8.16" in dockerfile
    assert "SCCACHE_VERSION=0.10.0" in dockerfile
    assert "RUST_VERSION=1.102.0-nightly" in dockerfile
    assert "clang-14" in dockerfile
    assert 'org.zccache.campaign.recipe="${CAMPAIGN_RECIPE_SHA}"' in dockerfile
    assert "SOLDR_COMMAND_OUTPUT_TIMEOUT_SECS=600" in dockerfile
    assert "HOME=/opt/soldr-seed soldr toolchain prepare" in dockerfile
    assert "SOLDR_HOME=" not in dockerfile
    assert "https://sh.rustup.rs" not in dockerfile
    assert "/opt/rust" not in dockerfile


def test_runtime_rust_state_is_owned_and_seeded_by_soldr():
    assert (
        perf_standalone.BUILD_VOLUMES["zccache-standalone-soldr-home"] == "/root/.soldr"
    )
    assert all(
        destination not in {"/cargo-home", "/rustup-home"}
        for destination in perf_standalone.BUILD_VOLUMES.values()
    )

    entrypoint = (
        perf_standalone.REPO_ROOT / "ci/docker/standalone_perf_entrypoint.sh"
    ).read_text(encoding="utf-8")
    assert "cp -a /opt/soldr-seed/.soldr/." in entrypoint
    assert ".standalone-toolchain-${SOLDR_VERSION}-${RUST_VERSION}" in entrypoint
    assert 'find "${soldr_root}" -mindepth 1 -maxdepth 1' in entrypoint
    assert entrypoint.index("cp -a /opt/soldr-seed/.soldr/.") < entrypoint.index(
        'touch "${soldr_root}/${sentinel}"'
    )
    assert 'export CARGO_HOME="${soldr_root}/cargo"' in entrypoint
    assert 'export RUSTUP_HOME="${soldr_root}/rustup"' in entrypoint
    assert 'export PATH="${CARGO_HOME}/bin:${PATH}"' in entrypoint
    run_entrypoint = entrypoint.split("    run)\n", 1)[1]
    assert run_entrypoint.index("seed_soldr_home") < run_entrypoint.index(
        "rustc --version"
    )
    assert "/opt/rust" not in entrypoint


def test_standalone_run_builds_and_wires_log_auditor():
    entrypoint = (
        perf_standalone.REPO_ROOT / "ci/docker/standalone_perf_entrypoint.sh"
    ).read_text(encoding="utf-8")

    assert (
        "soldr cargo build -p zccache --features ci-bin --bin zccache-ci --release"
        in entrypoint
    )
    assert (
        "install -m 0755 /target/release/zccache-ci /artifacts/zccache-ci" in entrypoint
    )
    assert "require_mount /artifacts/zccache-ci" in entrypoint
    assert "export ZCCACHE_CI_BIN=/artifacts/zccache-ci" in entrypoint


def test_campaign_artifact_paths_are_relative_and_complete(tmp_path):
    sample_dir = tmp_path / "c" / "perf_c_zccache_vs_bare"
    sample_dir.mkdir(parents=True)
    for name in (
        "perf-guard-summary.json",
        "perf-guard-summary.md",
        "perf-guard-result.txt",
        "resource-usage.txt",
        "attempt-1.json",
        "attempt-1.log",
    ):
        (sample_dir / name).touch()

    paths = perf_standalone.artifact_paths(tmp_path, sample_dir)

    assert paths.summary_json == "c/perf_c_zccache_vs_bare/perf-guard-summary.json"
    assert paths.raw_logs == ["c/perf_c_zccache_vs_bare/attempt-1.log"]
    assert paths.attempt_json == ["c/perf_c_zccache_vs_bare/attempt-1.json"]


def test_sample_telemetry_retains_cache_phase_and_byte_counts(tmp_path):
    attempt = {
        "attempt": 1,
        "rows": [
            {
                "benchmark": "c",
                "scenario": "cold compile",
                "mode": "cold",
                "cache_bytes_reported": True,
                "bare_cache_bytes": 0,
                "sccache_cache_bytes": 1024,
                "zccache_cache_bytes": 512,
            },
            {
                "benchmark": "c",
                "scenario": "warm compile",
                "mode": "warm",
                "cache_bytes_reported": True,
                "bare_cache_bytes": 0,
                "sccache_cache_bytes": 1024,
                "zccache_cache_bytes": 512,
            },
        ],
    }
    (tmp_path / "attempt-1.json").write_text(json.dumps(attempt), encoding="utf-8")

    telemetry = perf_standalone._sample_cache_telemetry(tmp_path)

    assert telemetry.cold_miss_path_rows == 1
    assert telemetry.warm_hit_path_rows == 1
    assert telemetry.fallback_count == 0
    assert telemetry.rows[1] == CacheTelemetryRow(
        attempt=1,
        benchmark="c",
        scenario="warm compile",
        cache_phase=CachePhase.WARM_HIT,
        cache_bytes_reported=True,
        bare_cache_bytes=0,
        sccache_cache_bytes=1024,
        zccache_cache_bytes=512,
    )


def test_summary_metadata_is_corrected_to_campaign_identity(tmp_path):
    summary_path = tmp_path / "perf-guard-summary.json"
    summary_path.write_text(
        json.dumps(
            {
                "schema_version": 2,
                "metadata": {"git_sha": None, "dirty": True, "extra": {"os": "x"}},
                "command_failures": [],
                "missing_requirements": [],
            }
        ),
        encoding="utf-8",
    )
    command = ["docker", "run", "image"]
    row = CacheTelemetryRow(1, "c", "s", CachePhase.WARM_HIT, True, 0, 1, 2)
    telemetry = CacheTelemetry(1, 0, 0, [row])

    perf_standalone._enrich_summary(
        summary_path, 3, IDENTITY, command, telemetry, ["x is active"]
    )

    # Keys the host does not own survive; the rest is the host's own evidence.
    assert json.loads(summary_path.read_text(encoding="utf-8")) == {
        "schema_version": 2,
        "command_failures": [],
        "missing_requirements": [],
        "metadata": {
            "extra": {"os": "x"},
            "git_sha": "a" * 40,
            "git_ref": "main",
            "dirty": False,
            "image_digest": "sha256:image",
            "host_fingerprint": "host-a",
            "docker_command": command,
        },
        "infrastructure": {
            "valid": False,
            "invalid_reasons": [
                "benchmark container exited with status 3",
                "timed sample overlapped x is active",
            ],
            "fallback_count": 0,
            "cache_telemetry": {
                "warm_hit_path_rows": 1,
                "cold_miss_path_rows": 0,
                "fallback_count": 0,
                "rows": [
                    {
                        "attempt": 1,
                        "benchmark": "c",
                        "scenario": "s",
                        "cache_phase": "warm-hit-path",
                        "cache_bytes_reported": True,
                        "bare_cache_bytes": 0,
                        "sccache_cache_bytes": 1,
                        "zccache_cache_bytes": 2,
                    }
                ],
            },
            "fallback_contract": (
                "timed phase executes the prebuilt perf_bench_test directly; "
                "soldr is absent from the timed command path"
            ),
        },
    }


def test_resume_revalidates_completed_sample_artifacts(tmp_path):
    sample_dir = tmp_path / "c" / "perf_c_zccache_vs_bare"
    sample_dir.mkdir(parents=True)
    valid = {
        "passed": True,
        "attempt_policy": "all-required",
        "attempt_count": 1,
        "command_failures": [],
        "missing_requirements": [],
        "infrastructure": {
            "valid": True,
            "invalid_reasons": [],
            "fallback_count": 0,
            "cache_telemetry": {
                "fallback_count": 0,
                "rows": [
                    {
                        "cache_phase": "warm-hit-path",
                        "cache_bytes_reported": True,
                        "bare_cache_bytes": 0,
                        "sccache_cache_bytes": 1,
                        "zccache_cache_bytes": 1,
                    }
                ],
            },
        },
        "statuses": [
            {
                "samples": [
                    {
                        "attempt_json": "attempt-1.json",
                        "raw_log": "attempt-1.log",
                    }
                ]
            }
        ],
    }
    files = {
        "perf-guard-summary.json": json.dumps(valid),
        "perf-guard-summary.md": "summary",
        "perf-guard-result.txt": "pass",
        "resource-usage.txt": "rss",
        "attempt-1.json": "{}",
        "attempt-1.log": "log",
    }
    for name, content in files.items():
        (sample_dir / name).write_text(content, encoding="utf-8")
    results = [
        replace(
            _sample("c", "perf_c_zccache_vs_bare", passed=True),
            artifacts=perf_standalone.artifact_paths(tmp_path, sample_dir),
        )
    ]

    perf_standalone.validate_completed_results(tmp_path, results, 1)

    (sample_dir / "attempt-1.log").unlink()
    with pytest.raises(ValueError, match="missing artifacts"):
        perf_standalone.validate_completed_results(tmp_path, results, 1)


# ── a failing sample is still evidence (#1116) ─────────────────────────────
#
# The campaign stops at the first row that misses its floor. That row ran,
# produced artifacts, and was measured -- dropping it from the index is
# backwards, and it left `campaign.json` with no record that the run reached
# emscripten at all.


def _guard_failure_item() -> SampleResult:
    return _sample("emscripten", "perf_emcc_link", passed=False)


def test_sample_guard_failure_carries_the_recorded_item():
    """The exception exists to keep the evidence, not just to signal."""
    item = _guard_failure_item()
    error = perf_standalone.SampleGuardFailure(item, ValueError("below floor"))

    assert error.item is item
    assert error.item.passed is False
    assert "below floor" in str(error)


def test_markdown_reports_a_failed_sample_as_failed():
    """The status column was the literal string PASS, so a campaign index
    could not represent the failure it stopped on."""
    markdown = perf_standalone._render_markdown(IDENTITY, [_guard_failure_item()])

    assert "| FAIL |" in markdown, markdown
    assert "| PASS |" not in markdown


def test_markdown_still_reports_a_passing_sample_as_passing():
    item = _sample("c", "perf_c_archive_link", passed=True)

    assert "| PASS |" in perf_standalone._render_markdown(IDENTITY, [item])


# ── --keep-going: coverage without pretending the run passed (#1116) ───────


def test_failed_rows_reads_the_campaign_index():
    results = [
        _sample("c", "perf_c_archive_link", passed=True),
        _sample("emscripten", "perf_emcc_link", passed=False),
        _sample("rust", "perf_rustc_zccache_vs_sccache", passed=None),
    ]

    assert perf_standalone.failed_rows(results) == [
        BenchmarkTest("emscripten", "perf_emcc_link")
    ]


def test_failed_rows_treats_a_missing_flag_as_passing():
    """Pre-#1458 campaign files have no `passed` key; they only ever recorded
    successes, so absence means pass."""
    legacy = _sample("c", "t", passed=None)

    assert "passed" not in json.loads(dump_record(legacy))
    assert perf_standalone.failed_rows([legacy]) == []


def test_failed_rows_is_empty_for_a_clean_campaign():
    assert perf_standalone.failed_rows([_sample("c", "t", passed=True)]) == []


def test_campaign_index_survives_a_resume_unchanged():
    """`--resume` reads `campaign.json` into records and writes it back."""
    host = _host("docker-a")
    row = CacheTelemetryRow(1, "c", "s", CachePhase.COLD_MISS, True, 0, 1, 2)
    campaign = Campaign(
        schema_version=1,
        identity=IDENTITY,
        host=host,
        tool_versions=ToolVersions("r", "c", "s", "e", "o"),
        commands=CampaignCommands(["build"], ["bench"], ["verify"]),
        results=[
            replace(
                _sample("c", "t", passed=True),
                peak_rss_bytes=4096,
                cache_telemetry=CacheTelemetry(0, 1, 0, [row]),
            ),
            _guard_failure_item(),
            _sample("rust", "legacy", passed=None),
        ],
    )
    text = dump_record(campaign)

    assert dump_record(parse_campaign(parse_json_object(text))) == text
    document = json.loads(text)
    assert document["host"]["docker"]["ID"] == "docker-a"
    assert document["host"]["docker"]["KernelVersion"] is None
    assert document["host"]["fingerprint"] == host.fingerprint
    assert document["identity"]["fixture"] == {
        "artifacts": {"perf_bench_test": "b" * 64, "zccache-ci": "c" * 64}
    }
    assert set(document["results"][0]["artifacts"]) == {
        "summary_json",
        "summary_markdown",
        "result",
        "resource_usage",
        "raw_logs",
        "attempt_json",
    }


@pytest.mark.parametrize(
    ("artifacts", "message"),
    [
        (None, "no artifact index"),
        (JsonObject({"raw_logs": []}), "invalid sample artifacts"),
        (JsonObject({"raw_logs": [], "attempt_json": []}), "invalid artifact path"),
    ],
)
def test_malformed_recorded_artifacts_are_rejected(artifacts, message):
    with pytest.raises(ValueError, match=message):
        parse_sample_artifacts(artifacts)


def test_keep_going_is_off_by_default():
    """Fail-fast stays the default: --keep-going only exists so a campaign can
    gather four-language coverage when a row is failing for structural reasons
    (#1437), and it still exits non-zero."""
    parser = perf_standalone.build_arg_parser()

    assert parser.parse_args([]).keep_going is False
    assert parser.parse_args(["--keep-going"]).keep_going is True


# ── idle orphans must not mark the host busy ───────────────────────────────
#
# Hit for real: a cargo left behind by an earlier build sat at 1s of CPU over
# 9 minutes and blocked every campaign, because presence alone counted as
# busy for everything except rustc.


def test_an_idle_orphan_cargo_is_not_active():
    first = {10: ProcessCpu("cargo", 1.0)}
    second = {10: ProcessCpu("cargo", 1.0)}

    assert perf_standalone.active_windows_process_names(first, second) == []


def test_a_working_cargo_is_active():
    first = {10: ProcessCpu("cargo", 1.0)}
    second = {10: ProcessCpu("cargo", 3.5)}

    assert perf_standalone.active_windows_process_names(first, second) == ["cargo"]


def test_an_idle_orphan_cargo_does_not_promote_an_idle_rustc():
    """The cargo->rustc linkage exists because a *working* cargo is about to
    spawn rustc. An idle cargo implies nothing."""
    first = {10: ProcessCpu("rustc", 20.0), 20: ProcessCpu("cargo", 1.0)}
    second = {10: ProcessCpu("rustc", 20.0), 20: ProcessCpu("cargo", 1.0)}

    assert perf_standalone.active_windows_process_names(first, second) == []


def test_a_working_cargo_still_promotes_an_idle_rustc():
    """Preserved deliberately: rustc children may not have burned measurable
    CPU yet when cargo is actively driving them."""
    first = {10: ProcessCpu("rustc", 20.0), 20: ProcessCpu("cargo", 1.0)}
    second = {10: ProcessCpu("rustc", 20.0), 20: ProcessCpu("cargo", 4.0)}

    assert perf_standalone.active_windows_process_names(first, second) == [
        "rustc",
        "cargo",
    ]


def test_an_idle_orphan_clang_is_not_active():
    """Generalized beyond cargo: the same reasoning applies to every
    competing process, not just the two Rust ones."""
    first = {10: ProcessCpu("clang", 2.0)}
    second = {10: ProcessCpu("clang", 2.0)}

    assert perf_standalone.active_windows_process_names(first, second) == []


def test_a_newly_appeared_process_is_active_without_a_baseline():
    """No previous sample means no evidence of idleness; assume it is about to
    work rather than silently admitting a contaminated sample."""
    assert perf_standalone.active_windows_process_names(
        {}, {10: ProcessCpu("clang", 0.0)}
    ) == ["clang"]


def test_active_process_names_samples_whenever_anything_competes(monkeypatch):
    """The CPU-progress filter has to be *reached*, not just correct.

    `_active_process_names` used to short-circuit unless rustc was the only
    competing process type, so with a cargo present it reported presence and
    never sampled. That made the idle-orphan fix unreachable in exactly the
    case that motivated it.
    """
    monkeypatch.setattr(perf_standalone.os, "name", "nt", raising=False)
    monkeypatch.setattr(perf_standalone, "_process_names", lambda: ["cargo.exe"])

    sampled = {"count": 0}
    idle = {4242: ProcessCpu("cargo.exe", 1.14)}

    def snapshot():
        sampled["count"] += 1
        return idle

    monkeypatch.setattr(perf_standalone, "_windows_process_snapshot", snapshot)
    monkeypatch.setattr(perf_standalone.time, "sleep", lambda _s: None)

    result = perf_standalone._active_process_names()

    assert sampled["count"] == 2, "must take a before/after snapshot, not short-circuit"
    assert result == [], "an idle cargo with no CPU progress is not competing"


def test_active_process_names_survives_a_zero_length_sample_gap(monkeypatch):
    """A stopped clock must not make every idle process look busy.

    The CPU-progress threshold is derived from the measured gap between the
    two snapshots: `elapsed * cpus * BUSY_CPU_PERCENT / 100`. On a coarse
    monotonic clock -- Windows' default tick is ~15.6ms -- a fast sample can
    report that gap as exactly 0.0, collapsing the threshold to zero. The
    progress test is `delta >= threshold`, so a process that burned *no* CPU
    (delta 0.0) then clears it, and `_require_quiet_host` refuses to benchmark
    on a host that is in fact idle.

    Pinning monotonic to a constant reproduces that deterministically instead
    of leaving it to clock resolution -- it previously failed on 3.11/3.12 and
    passed on 3.13 for exactly this reason.
    """
    monkeypatch.setattr(perf_standalone.os, "name", "nt", raising=False)
    monkeypatch.setattr(perf_standalone, "_process_names", lambda: ["cargo.exe"])
    monkeypatch.setattr(perf_standalone.time, "sleep", lambda _s: None)
    monkeypatch.setattr(perf_standalone.time, "monotonic", lambda: 1234.5)

    idle = {4242: ProcessCpu("cargo.exe", 1.14)}
    monkeypatch.setattr(perf_standalone, "_windows_process_snapshot", lambda: idle)

    assert perf_standalone._active_process_names() == [], (
        "a zero-length sample gap must not mark an idle process as competing"
    )


def test_active_process_names_reports_presence_when_snapshots_fail(monkeypatch):
    """No snapshot means no evidence of idleness. Refusing to time is safer
    than timing under unknown load."""
    monkeypatch.setattr(perf_standalone.os, "name", "nt", raising=False)
    monkeypatch.setattr(perf_standalone, "_process_names", lambda: ["cargo.exe"])
    monkeypatch.setattr(perf_standalone, "_windows_process_snapshot", lambda: None)

    assert perf_standalone._active_process_names() == ["cargo.exe"]
