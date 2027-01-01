import json

from ci import perf_history


def manifest(minimum_speedup, touch_ms):
    return perf_history.parse_manifest(
        json.dumps(
            {"minimum_speedup": minimum_speedup, "maximum_warm_ms": {"touch": touch_ms}}
        )
    )


def test_manifest_tightening_is_allowed():
    old = manifest(4.5, 10_000)
    new = manifest(5.0, 9_000)

    assert perf_history.manifest_relaxations(old, new) == []
    assert perf_history.validate_ratchet(old, new, None) == []


def test_manifest_relaxation_requires_evidence():
    old = manifest(4.5, 10_000)
    new = manifest(4.0, 11_000)

    assert perf_history.manifest_relaxations(old, new) == [
        perf_history.Relaxation("maximum_warm_ms.touch", 10_000, 11_000),
        perf_history.Relaxation("minimum_speedup", 4.5, 4.0),
    ]
    assert perf_history.validate_ratchet(old, new, None)
    assert (
        perf_history.validate_ratchet(
            old,
            new,
            perf_history.parse_evidence(
                json.dumps(
                    {
                        "issue": "#1093",
                        "samples": ["run-1", "run-2"],
                        "rationale": "runner variance",
                    }
                )
            ),
        )
        == []
    )
    assert perf_history.validate_ratchet(
        old, new, perf_history.parse_evidence('{"issue": "#1093", "samples": []}')
    ) == ["threshold relaxation evidence missing: samples, rationale"]


def test_tracked_paths_cover_the_hosted_perf_guard_ratio_floors():
    # #1773: the release-profile ratchet lives in ci/perf_guard.py /
    # ci/perf_floor.py, not the local-matrix manifest this module originally
    # tracked. Those files must get the same git-log provenance trail so
    # `ci/perf_threshold_history.json` records who ratcheted a hosted floor
    # and why.
    assert "ci/perf_guard.py" in perf_history.TRACKED_PATHS
    assert "ci/perf_floor.py" in perf_history.TRACKED_PATHS
    assert "WARM_RATIO_FLOORS" in perf_history.RELAXATION_KEYS


def test_history_inventory_uses_tracked_surfaces(monkeypatch, tmp_path):
    calls = []

    def fake_git(_repo, *args):
        calls.append(args)
        if args[0] == "log":
            return "abc\x00threshold change\nPERF.md\n"
        return "+ minimum_speedup: 4.5"

    monkeypatch.setattr(perf_history, "_git", fake_git)
    rows = perf_history.history_inventory(tmp_path)

    assert rows == [
        perf_history.HistoryCommit(
            commit="abc",
            subject="threshold change",
            paths=("PERF.md",),
            threshold_lines=("+ minimum_speedup: 4.5",),
        )
    ]
    assert any(
        ".github/workflows/perf-rust-cluster.yml" in args
        for call in calls
        for args in call
    )


def test_regenerating_the_inventory_keeps_hand_recorded_provenance(tmp_path):
    # #1807: sample provenance lives beside the git-log rows and must survive
    # `perf_history.py --output ci/perf_threshold_history.json`.
    path = tmp_path / "history.json"
    path.write_text(
        '[{"kind": "warm-floor-provenance", "issue": 1807}, {"commit": "abc", "subject": "x"}]'
    )

    assert perf_history.curated_entries(path) == [
        {"kind": "warm-floor-provenance", "issue": 1807}
    ]
    assert perf_history.curated_entries(tmp_path / "missing.json") == []
    path.write_text("not json")
    assert perf_history.curated_entries(path) == []


def test_inventory_output_format(monkeypatch, tmp_path, capsys):
    commit = perf_history.HistoryCommit(
        commit="abc", subject="s", paths=("PERF.md",), threshold_lines=("+ x",)
    )
    monkeypatch.setattr(perf_history, "history_inventory", lambda _repo: [commit])
    monkeypatch.setattr("sys.argv", ["perf_history.py", "--repo", str(tmp_path)])

    assert perf_history.main() == 0
    assert (
        capsys.readouterr().out
        == json.dumps(
            [
                {
                    "commit": "abc",
                    "paths": ["PERF.md"],
                    "subject": "s",
                    "threshold_lines": ["+ x"],
                }
            ],
            indent=2,
        )
        + "\n"
    )
