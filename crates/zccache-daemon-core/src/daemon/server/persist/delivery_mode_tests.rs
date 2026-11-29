//! Layer B (resolution) and layer C (tier planner) of the #1683 test design.

use super::*;
use MaterializationMode::{Auto, Copy, Link, Reflink, ReflinkOrLinkOrCopy};

fn caps(reflink: bool, hardlink: bool) -> VolumeCaps {
    VolumeCaps {
        reflink,
        hardlink,
        readonly_enforced: hardlink,
        file_id: FileIdWidth::Bits64,
        hardlink_limit: 1000,
    }
}

const FULL: (bool, bool) = (true, true);
const HL: (bool, bool) = (false, true);
const RL: (bool, bool) = (true, false);
const NONE: (bool, bool) = (false, false);
const AT_LIMIT: u64 = 1000;

fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

#[test]
fn request_env_beats_service_default() {
    let request = env(&[("ZCCACHE_MODE", "COPY")]);
    assert_eq!(resolve_request_mode(Some(&request), Some(Link)), Ok(Copy));
}

#[test]
fn service_default_applies_without_a_request_value() {
    assert_eq!(resolve_request_mode(None, Some(Reflink)), Ok(Reflink));
    let unrelated = env(&[("PATH", "/bin")]);
    assert_eq!(resolve_request_mode(Some(&unrelated), Some(Link)), Ok(Link));
}

#[test]
fn no_value_anywhere_is_auto() {
    assert_eq!(resolve_request_mode(None, None), Ok(Auto));
}

#[test]
fn empty_request_value_falls_through() {
    let request = env(&[("ZCCACHE_MODE", "")]);
    assert_eq!(resolve_request_mode(Some(&request), Some(Copy)), Ok(Copy));
}

#[test]
fn invalid_request_value_is_a_hard_error() {
    // #1797: a non-empty unrecognised value never falls back to a default.
    let request = env(&[("ZCCACHE_MODE", "hardlink")]);
    for default in [Some(Copy), None] {
        let error = resolve_request_mode(Some(&request), default).expect_err("invalid mode");
        let message = error.to_string();
        assert!(message.contains("ZCCACHE_MODE"), "{message}");
        assert!(message.contains("\"hardlink\""), "{message}");
        assert!(
            message.contains("AUTO, REFLINK_OR_LINK_OR_COPY, LINK, COPY, REFLINK"),
            "{message}"
        );
    }
}

#[test]
fn whitespace_request_value_stays_unset() {
    let request = env(&[("ZCCACHE_MODE", "  ")]);
    assert_eq!(resolve_request_mode(Some(&request), Some(Copy)), Ok(Copy));
}

#[test]
fn two_requests_with_different_modes_share_one_default() {
    let default = MaterializationModeDefault::new(Some(Link));
    let copy = env(&[("ZCCACHE_MODE", "copy")]);
    let reflink = env(&[("ZCCACHE_MODE", "reflink")]);
    assert_eq!(resolve_request_mode(Some(&copy), default.get()), Ok(Copy));
    assert_eq!(
        resolve_request_mode(Some(&reflink), default.get()),
        Ok(Reflink)
    );
    assert_eq!(resolve_request_mode(None, default.get()), Ok(Link));
}

#[test]
fn service_default_round_trips_every_mode_and_unset() {
    let default = MaterializationModeDefault::new(None);
    assert_eq!(default.get(), None);
    for mode in MaterializationMode::ALL {
        default.set(Some(mode));
        assert_eq!(default.get(), Some(mode));
    }
    default.set(None);
    assert_eq!(default.get(), None);
}

/// (name, mode, policy-eligible, (reflink, hardlink) caps, link count,
/// expected reflink, expected hardlink)
type PlanRow = (
    &'static str,
    MaterializationMode,
    bool,
    (bool, bool),
    u64,
    bool,
    bool,
);

/// The #1683 truth table. `eligible` is whether the output's delivery policy
/// allows sharing an inode.
#[test]
fn plan_tiers_truth_table() {
    let rows: &[PlanRow] = &[
        // #1792: AUTO is reflink-else-copy; it never shares an inode.
        ("AUTO eligible FULL", Auto, true, FULL, 1, true, false),
        ("AUTO eligible HL (copies)", Auto, true, HL, 1, false, false),
        ("AUTO independent FULL", Auto, false, FULL, 1, true, false),
        // REFLINK_OR_LINK_OR_COPY is the pre-#1792 AUTO.
        (
            "RLC eligible FULL",
            ReflinkOrLinkOrCopy,
            true,
            FULL,
            1,
            true,
            true,
        ),
        (
            "RLC eligible HL",
            ReflinkOrLinkOrCopy,
            true,
            HL,
            1,
            false,
            true,
        ),
        (
            "RLC eligible HL at limit",
            ReflinkOrLinkOrCopy,
            true,
            HL,
            AT_LIMIT,
            false,
            false,
        ),
        (
            "RLC independent FULL",
            ReflinkOrLinkOrCopy,
            false,
            FULL,
            1,
            true,
            false,
        ),
        (
            "RLC eligible NONE",
            ReflinkOrLinkOrCopy,
            true,
            NONE,
            1,
            false,
            false,
        ),
        ("AUTO eligible NONE", Auto, true, NONE, 1, false, false),
        ("AUTO independent NONE", Auto, false, NONE, 1, false, false),
        ("LINK eligible FULL", Link, true, FULL, 1, false, true),
        (
            "LINK independent FULL (demoted)",
            Link,
            false,
            FULL,
            1,
            true,
            false,
        ),
        ("LINK eligible RL", Link, true, RL, 1, false, false),
        (
            "LINK eligible HL at limit",
            Link,
            true,
            HL,
            AT_LIMIT,
            false,
            false,
        ),
        ("COPY eligible FULL", Copy, true, FULL, 1, false, false),
        ("COPY independent FULL", Copy, false, FULL, 1, false, false),
        ("REFLINK eligible FULL", Reflink, true, FULL, 1, true, false),
        ("REFLINK independent RL", Reflink, false, RL, 1, true, false),
        ("REFLINK eligible HL", Reflink, true, HL, 1, false, false),
        (
            "REFLINK eligible NONE",
            Reflink,
            true,
            NONE,
            1,
            false,
            false,
        ),
    ];
    for &(name, mode, eligible, (reflink, hardlink), links, want_reflink, want_hardlink) in rows {
        let plan = plan_tiers(mode, eligible, caps(reflink, hardlink), links);
        assert_eq!(
            plan,
            TierPlan {
                reflink: want_reflink,
                hardlink: want_hardlink
            },
            "{name}"
        );
    }
}

/// Every mode x eligibility x capability x link-count combination.
fn every_case() -> impl Iterator<Item = (MaterializationMode, bool, VolumeCaps, u64, TierPlan)> {
    MaterializationMode::ALL.into_iter().flat_map(|mode| {
        [true, false].into_iter().flat_map(move |eligible| {
            [FULL, HL, RL, NONE]
                .into_iter()
                .flat_map(move |(reflink, hardlink)| {
                    [0, AT_LIMIT - 1, AT_LIMIT].into_iter().map(move |links| {
                        let caps = caps(reflink, hardlink);
                        (
                            mode,
                            eligible,
                            caps,
                            links,
                            plan_tiers(mode, eligible, caps, links),
                        )
                    })
                })
        })
    })
}

#[test]
fn plan_never_hardlinks_an_output_its_policy_keeps_independent() {
    for (mode, eligible, _, _, plan) in every_case() {
        if plan.hardlink {
            assert!(eligible, "{mode}: hardlinked an independent-only output");
            assert!(
                matches!(mode, Link | ReflinkOrLinkOrCopy),
                "{mode} hardlinked"
            );
        }
    }
}

#[test]
fn plan_copy_mode_is_copy_only() {
    for (mode, _, _, _, plan) in every_case() {
        if mode == Copy {
            assert_eq!(
                plan,
                TierPlan {
                    reflink: false,
                    hardlink: false
                }
            );
        }
    }
}

#[test]
fn plan_reflink_mode_output_is_always_independent() {
    for (mode, _, _, _, plan) in every_case() {
        if mode == Reflink {
            assert!(!plan.hardlink);
        }
    }
}

#[test]
fn plan_respects_probed_capabilities_and_link_limit() {
    for (mode, _, caps, links, plan) in every_case() {
        assert!(
            !plan.reflink || caps.reflink,
            "{mode}: reflink without capability"
        );
        assert!(
            !plan.hardlink || caps.hardlink,
            "{mode}: hardlink without capability"
        );
        assert!(
            !plan.hardlink || links < caps.hardlink_limit,
            "{mode}: past link limit"
        );
    }
}

/// The executor plans the reflink tier before reading the cache file's link
/// count, so the reflink decision must not depend on it.
#[test]
fn plan_reflink_decision_ignores_the_link_count() {
    for (mode, eligible, caps, links, plan) in every_case() {
        assert_eq!(
            plan.reflink,
            plan_tiers(mode, eligible, caps, 0).reflink,
            "{mode} at {links} links"
        );
    }
}

#[test]
fn hardlink_permission_matches_the_plan_without_a_probe() {
    for (mode, eligible, caps, links, plan) in every_case() {
        if caps.hardlink && links < caps.hardlink_limit {
            assert_eq!(plan.hardlink, hardlink_permitted(mode, eligible), "{mode}");
        }
    }
}

/// Only COPY narrows the probed caps; `ZCCACHE_MODE=COPY` is the one way to
/// opt out of cloning (the old `ZCCACHE_DISABLE_REFLINK` switch is gone).
#[test]
fn only_copy_mode_narrows_probed_caps() {
    let probed = caps(true, true);
    for mode in MaterializationMode::ALL {
        let planned = caps_for_mode(mode, probed);
        assert_eq!(planned.reflink, mode != Copy, "{mode} reflink capability");
        assert_eq!(planned.hardlink, mode != Copy, "{mode} hardlink capability");
    }
}

#[test]
fn copy_mode_plans_against_copy_only_caps_without_probing() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache.bin");
    std::fs::write(&cache, b"x").unwrap();
    let caps = delivery_caps(Copy, &cache, &dir.path().join("out.bin"));
    assert!(!caps.reflink && !caps.hardlink);
    assert_eq!(probes_under(dir.path()), 0);
}

/// #1792: the standalone default must never hand out an output that shares
/// the cache blob's inode, whatever the volume supports.
#[test]
fn plan_auto_never_hardlinks() {
    for (mode, _, _, _, plan) in every_case() {
        if mode == Auto {
            assert!(!plan.hardlink, "AUTO planned a hardlink");
        }
    }
}

/// #1792: only rustc outputs get AUTO's never-share rule; every other
/// compiler's or tool's outputs keep the full chain under AUTO.
#[test]
fn non_rustc_outputs_keep_the_full_chain_under_auto() {
    assert_eq!(for_non_rustc_outputs(Auto), ReflinkOrLinkOrCopy);
    for mode in [ReflinkOrLinkOrCopy, Link, Copy, Reflink] {
        assert_eq!(
            for_non_rustc_outputs(mode),
            mode,
            "{mode} must pass through"
        );
    }
}

/// #1764: only LINK promotes an `AtomicReplaceOnly` native output; the rest of
/// the table (depfiles, executables, unknown names) is independent everywhere.
#[test]
fn native_output_delivery_only_promotes_atomic_replace_outputs_under_link() {
    use crate::compiler::DeliveryPolicy::{HardlinkEligible, IndependentOnly};
    for name in ["a.o", "a.obj", "a.pch", "a.gch", "a.pcm"] {
        for mode in MaterializationMode::ALL {
            let expected = if mode == Link {
                HardlinkEligible
            } else {
                IndependentOnly
            };
            assert_eq!(
                native_output_delivery(mode, Path::new(name)),
                expected,
                "{name} under {mode:?}"
            );
        }
    }
    for name in ["a.d", "a.exe", "a.so", "a", "a.rlib"] {
        for mode in MaterializationMode::ALL {
            assert_eq!(
                native_output_delivery(mode, Path::new(name)),
                IndependentOnly,
                "{name} under {mode:?}"
            );
        }
    }
}

/// soldr#4382 guard: no requested mode can make a rustc request hardlink,
/// neither on delivery (any delivery policy, any volume, any link count)
/// nor on the store direction. Reflink stays available wherever the mode
/// and volume allow it.
#[test]
fn rustc_requests_never_hardlink_in_any_mode() {
    for requested in MaterializationMode::ALL {
        let mode = for_rustc_outputs(requested);
        assert!(
            !plan_store_tiers(mode).hardlink,
            "{requested}: rustc store must not hardlink the target/ output"
        );
        for eligible in [false, true] {
            assert!(!hardlink_permitted(mode, eligible), "{requested}");
            for (reflink, hardlink) in [FULL, HL, RL, NONE] {
                let plan = plan_tiers(mode, eligible, caps(reflink, hardlink), 0);
                assert!(!plan.hardlink, "{requested} eligible={eligible}");
                assert_eq!(
                    plan.reflink,
                    reflink && requested != Copy,
                    "{requested}: reflink must stay the first tier where possible"
                );
            }
        }
    }
}

/// soldr#4382 guard: a `hard_link(` call may appear in zccache's
/// production sources only where a documented, explicit non-rustc opt-in
/// owns it. A new call site (for example in `zccache warm`, which restores
/// rustc outputs into `target/`) fails here until it is reviewed.
#[test]
fn hard_link_call_sites_are_allowlisted() {
    const ALLOWED: &[&str] = &[
        // Native (C/C++) delivery under explicit ZCCACHE_MODE=LINK only.
        "zccache-daemon-core/src/daemon/server/persist/write_cached.rs",
        // Native store direction under LINK / REFLINK_OR_LINK_OR_COPY only.
        "zccache-daemon-core/src/daemon/server/persist/artifact_io.rs",
        // Capability probe on a scratch file it creates and removes.
        "zccache-daemon-core/src/daemon/server/persist/fs_caps.rs",
    ];
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf();
    let mut offenders = Vec::new();
    let mut stack = vec![crates.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                if !matches!(name.as_str(), "tests" | "benches" | "target" | "examples") {
                    stack.push(path);
                }
                continue;
            }
            if !name.ends_with(".rs") || name.contains("test") {
                continue;
            }
            let rel = path
                .strip_prefix(&crates)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&path).unwrap();
            let calls = text
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .any(|line| line.contains("::hard_link(") || line.contains(" hard_link("));
            if calls && !ALLOWED.contains(&rel.as_str()) {
                offenders.push(rel);
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "soldr#4382: unreviewed std::fs::hard_link call sites: {offenders:?}"
    );
}
