//! Adversarial planner and reverse-map tests for immutable staged outputs.
use super::*;
use crate::daemon::server::tests::staged_env::StagedArtifactsEnvGuard;
use tempfile::tempdir;

impl<T> StagedPlanOutcome<T> {
    fn unwrap(self) -> Option<T> {
        match self {
            Self::Enabled(value) => Some(value),
            Self::Unsupported(_) => None,
            Self::Error(error) => panic!("planner failed: {:?}: {}", error.reason, error.source),
        }
    }
}

fn enable_staged_tests() -> StagedArtifactsEnvGuard {
    // A presence check can observe a sibling test's Rust-only or disabled lane.
    // Hold the shared env lock and enable every lane these planner tests assert.
    let guard = StagedArtifactsEnvGuard::set("all");
    assert!(staged_lane_enabled(crate::compiler::CompilerFamily::Rustc));
    assert!(staged_lane_enabled(crate::compiler::CompilerFamily::Clang));
    guard
}

/// Limit for one trivial fixture compile (#2098). It normally takes 0.3-5.5 s
/// under load; the slowest ever seen ran past 25 s, so this is over ten times
/// that outlier and only a wedged compiler or soldr shim should reach it.
const FIXTURE_RUSTC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5 * 60);

#[test]
fn rust_plan_rewrites_output_before_spawn() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let output: NormalizedPath = temp.path().join("target/libx.rlib").into();
    let plan = StagedCompilePlan::rustc_for_paths(
        temp.path(),
        &[
            "--crate-type=rlib".into(),
            "-o".into(),
            output.to_string_lossy().into_owned(),
        ],
        &output,
        std::slice::from_ref(&output),
        temp.path(),
    )
    .unwrap()
    .unwrap();
    assert!(!plan
        .rewritten_args
        .contains(&output.to_string_lossy().into_owned()));
    assert!(plan.primary_staged().as_path().starts_with(temp.path()));
    plan.cleanup().unwrap();
}

#[test]
fn rust_staging_paths_do_not_change_published_output_bytes() {
    let Some(rustc) = crate::test_support::find_rustc() else {
        return;
    };
    let temp = tempdir().unwrap();
    let source = temp.path().join("fixture.rs");
    std::fs::write(&source, "pub fn answer() -> u32 { 42 }\n").unwrap();

    let build = |label: &str| {
        let logical_dir = temp.path().join(format!("target-{label}"));
        let primary: NormalizedPath = logical_dir.join("libfixture-fixed.rlib").into();
        let expected: Vec<NormalizedPath> = [
            logical_dir.join("libfixture-fixed.rlib"),
            logical_dir.join("libfixture-fixed.rmeta"),
            logical_dir.join("fixture-fixed.d"),
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        let args = vec![
            "--crate-name".into(),
            "fixture".into(),
            "--edition=2021".into(),
            "--crate-type=rlib".into(),
            "--emit=dep-info,metadata,link".into(),
            "-C".into(),
            "metadata=fixed".into(),
            "-C".into(),
            "extra-filename=-fixed".into(),
            "--out-dir".into(),
            logical_dir.to_string_lossy().into_owned(),
            source.to_string_lossy().into_owned(),
        ];
        let plan = {
            // Only planning reads the process-global staged-lane policy (#2098).
            let _staged = enable_staged_tests();
            StagedCompilePlan::rustc_for_paths(
                &temp.path().join(format!("staging-{label}")),
                &args,
                &primary,
                &expected,
                temp.path(),
            )
            .unwrap()
            .unwrap()
        };
        let output = zccache_core::wait::output_for(
            crate::daemon::server::compiler_spawn::user_compile_spawn(
                rustc.as_path(),
                temp.path(),
                &plan.rewritten_args,
                None,
            ),
            FIXTURE_RUSTC_TIMEOUT,
        )
        .expect("fixture rustc compile must finish within FIXTURE_RUSTC_TIMEOUT");
        assert_eq!(
            output.exit.raw_code(),
            0,
            "rustc failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        plan.rewrite_logical_side_outputs().unwrap();
        plan
    };

    let first = build("one path # $");
    let second = build("two path # $");
    for first_output in &first.outputs {
        let name = first_output.staged.file_name().unwrap();
        let second_output = second
            .outputs
            .iter()
            .find(|output| output.staged.file_name() == Some(name))
            .unwrap();
        assert_eq!(
            std::fs::read(first_output.staged.as_path()).unwrap(),
            std::fs::read(second_output.staged.as_path()).unwrap(),
            "staged path changed output bytes for {}",
            name.to_string_lossy()
        );
    }
    for plan in [&first, &second] {
        let depfile = plan
            .outputs
            .iter()
            .find(|output| output.role == StagedOutputRole::Depfile)
            .unwrap()
            .requested
            .clone();
        plan.materialize(MaterializationMode::Auto).unwrap();
        let depfile_text = std::fs::read_to_string(&depfile).unwrap();
        assert!(!depfile_text.contains(STAGED_OUTPUT_REMAP_ROOT));
        let requested_parent = depfile.parent().unwrap().to_string_lossy();
        let quoted_parent =
            super::super::staged_paths::quote_make_depfile_path(requested_parent.as_bytes());
        assert!(
            depfile_text
                .as_bytes()
                .windows(quoted_parent.len())
                .any(|window| window == quoted_parent),
            "rustc dep-info must retain a Make-escaped requested target: {depfile_text}"
        );
        assert!(
            !depfile_text.contains(requested_parent.as_ref()),
            "special requested parent must not be emitted as an unescaped Make token: {depfile_text}"
        );
    }
}

#[test]
fn explicit_emit_destination_is_staged_and_mapped() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let output: NormalizedPath = temp.path().join("x.rlib").into();
    let plan = StagedCompilePlan::rustc_for_paths(
        temp.path(),
        &["--emit=link,dep-info=custom.mk".into()],
        &output,
        std::slice::from_ref(&output),
        temp.path(),
    )
    .unwrap()
    .unwrap();
    assert!(plan.outputs.iter().any(|output| {
        output.requested.file_name().and_then(|name| name.to_str()) == Some("custom.mk")
            && output.role == StagedOutputRole::Depfile
    }));
    assert!(plan
        .rewritten_args
        .iter()
        .any(|arg| arg.contains("dep-info=") && arg.contains(".compile-")));
    plan.cleanup().unwrap();
}

#[test]
fn logical_depfile_rewrite_failure_is_propagated_before_publication() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("private");
    std::fs::create_dir_all(&root).unwrap();
    let requested: NormalizedPath = temp.path().join("requested/deps.mk").into();
    let staged: NormalizedPath = root.join("deps.mk").into();
    let original = format!("{}: source.rs\n", staged.display()).into_bytes();
    std::fs::write(&staged, &original).unwrap();
    let plan = StagedCompilePlan::for_test(
        root,
        vec![StagedOutputPlan {
            requested,
            staged: staged.clone(),
            role: StagedOutputRole::Depfile,
        }],
    );
    let fault = StagedFaultGuard::arm(temp.path(), [StagedFaultPoint::LogicalDepfileRewrite(0)]);

    plan.rewrite_logical_side_outputs()
        .expect_err("rewrite failure must propagate");
    assert_eq!(std::fs::read(&staged).unwrap(), original);
    fault.assert_all_consumed();
}

#[test]
fn deferred_materialization_keeps_staged_source_for_durable_publication() {
    let temp = tempdir().unwrap();
    let root: NormalizedPath = temp.path().join("private").into();
    std::fs::create_dir_all(root.as_path()).unwrap();
    let requested: NormalizedPath = temp.path().join("requested/libfixture.rlib").into();
    let staged: NormalizedPath = root.join("libfixture.rlib");
    std::fs::write(staged.as_path(), b"compiled artifact").unwrap();
    let plan = StagedCompilePlan::for_test(
        root.clone(),
        vec![StagedOutputPlan {
            requested: requested.clone(),
            staged: staged.clone(),
            role: StagedOutputRole::Regular,
        }],
    );

    plan.materialize_without_cleanup(MaterializationMode::Auto)
        .unwrap();

    assert_eq!(
        std::fs::read(requested.as_path()).unwrap(),
        b"compiled artifact"
    );
    assert!(
        staged.exists(),
        "publisher must retain access to the staged source"
    );
    assert!(
        root.exists(),
        "staging root must outlive response materialization"
    );

    plan.cleanup().unwrap();
    assert!(
        !root.exists(),
        "publisher cleanup must reclaim the private staging root"
    );
}

#[test]
fn observed_output_name_updates_tracked_requested_destination() {
    let temp = tempdir().unwrap();
    let root: NormalizedPath = temp.path().join("private").into();
    std::fs::create_dir_all(root.as_path()).unwrap();
    let requested: NormalizedPath = temp.path().join("target/wasm_restore").into();
    let staged: NormalizedPath = root.join("wasm_restore");
    let observed: NormalizedPath = root.join("wasm_restore.wasm");
    std::fs::write(observed.as_path(), b"wasm artifact").unwrap();
    let mut plan = StagedCompilePlan::for_test(
        root,
        vec![StagedOutputPlan {
            requested,
            staged,
            role: StagedOutputRole::Regular,
        }],
    );

    plan.observe_compiler_output_names().unwrap();

    assert_eq!(
        plan.requested_output_paths(),
        vec![NormalizedPath::from(
            temp.path().join("target/wasm_restore.wasm"),
        )],
        "watcher invalidation must target the compiler-observed public filename"
    );
    plan.cleanup().unwrap();
}

#[test]
fn cc_custom_mf_destination_is_classified_as_a_depfile() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let output: NormalizedPath = temp.path().join("hello.o").into();
    let depfile: NormalizedPath = temp.path().join("deps.mk").into();
    let plan = StagedCompilePlan::cc(
        temp.path(),
        crate::compiler::CompilerFamily::Clang,
        &[
            "-c".into(),
            "hello.cpp".into(),
            "-o".into(),
            output.to_string_lossy().into_owned(),
            "-MD".into(),
            "-MF".into(),
            depfile.to_string_lossy().into_owned(),
        ],
        &output,
        temp.path(),
        &crate::depgraph::UserDepFlags {
            has_md: true,
            mf_path: Some(depfile.clone()),
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap();
    assert!(plan
        .outputs
        .iter()
        .any(|output| { output.requested == depfile && output.role == StagedOutputRole::Depfile }));
    plan.cleanup().unwrap();
}

#[test]
fn cc_plan_rewrites_concatenated_output_flag() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let output: NormalizedPath = temp.path().join("hello.o").into();
    let plan = StagedCompilePlan::cc(
        temp.path(),
        crate::compiler::CompilerFamily::Clang,
        &["-c".into(), "hello.cpp".into(), "-ohello.o".into()],
        &output,
        temp.path(),
        &crate::depgraph::UserDepFlags::default(),
    )
    .unwrap()
    .unwrap();
    assert!(plan
        .rewritten_args
        .iter()
        .any(|arg| arg.starts_with("-o") && arg.contains(".compile-")));
    plan.cleanup().unwrap();
}

#[test]
fn cc_plan_stages_user_depfile_without_leaking_private_path() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let output: NormalizedPath = temp.path().join("hello.o").into();
    let depfile: NormalizedPath = temp.path().join("deps/hello.d").into();
    let dep_flags = crate::depgraph::UserDepFlags {
        has_md: true,
        has_mmd: false,
        mf_path: Some(depfile.clone()),
        depfile_to_stdout: false,
    };
    let plan = StagedCompilePlan::cc(
        temp.path(),
        crate::compiler::CompilerFamily::Clang,
        &[
            "-c".into(),
            "hello.cpp".into(),
            "-o".into(),
            "hello.o".into(),
            "-MD".into(),
            "-MF".into(),
            depfile.to_string_lossy().into_owned(),
        ],
        &output,
        temp.path(),
        &dep_flags,
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.outputs.len(), 2);
    assert!(plan
        .rewritten_args
        .windows(2)
        .any(|args| args[0] == "-MF" && args[1].contains(".compile-")));
    let rewritten =
        plan.rewrite_depfile_strategy(crate::depgraph::DepfileStrategy::UserSpecified {
            path: depfile,
            augment_system_headers: false,
        });
    assert!(matches!(
        rewritten,
        crate::depgraph::DepfileStrategy::UserSpecified { path, .. }
            if path.as_path().starts_with(temp.path())
    ));
    plan.cleanup().unwrap();
}

#[test]
fn cc_plan_stages_single_precompiled_header_output() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let output: NormalizedPath = temp.path().join("header.pch").into();
    let plan = StagedCompilePlan::cc(
        temp.path(),
        crate::compiler::CompilerFamily::Clang,
        &[
            "-x".into(),
            "c-header".into(),
            "header.h".into(),
            "-o".into(),
            output.to_string_lossy().into_owned(),
        ],
        &output,
        temp.path(),
        &crate::depgraph::UserDepFlags::default(),
    )
    .unwrap()
    .unwrap();
    let stage_root = plan
        .primary_staged()
        .parent()
        .and_then(Path::parent)
        .unwrap();
    let compile_dir = plan.primary_staged().parent().unwrap();
    assert_eq!(stage_root, temp.path());
    assert!(compile_dir
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with(".compile-")));
    plan.cleanup().unwrap();
}

#[test]
fn msvc_plan_rewrites_fo_without_inventing_gcc_flags() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let output: NormalizedPath = temp.path().join("hello.obj").into();
    let plan = StagedCompilePlan::cc(
        temp.path(),
        crate::compiler::CompilerFamily::Msvc,
        &["/c".into(), "hello.cpp".into(), "/Fo:hello.obj".into()],
        &output,
        temp.path(),
        &crate::depgraph::UserDepFlags::default(),
    )
    .unwrap()
    .unwrap();
    assert!(plan
        .rewritten_args
        .iter()
        .any(|arg| arg.to_ascii_lowercase().starts_with("/fo")));
    assert!(!plan.rewritten_args.iter().any(|arg| arg == "-o"));
    plan.cleanup().unwrap();
}

#[test]
fn archive_plan_rewrites_exact_output_token() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let output: NormalizedPath = temp.path().join("libhello.a").into();
    let plan = StagedCompilePlan::archive(
        temp.path(),
        &["rcs".into(), "libhello.a".into(), "hello.o".into()],
        &output,
        temp.path(),
    )
    .unwrap()
    .unwrap();
    assert!(plan
        .rewritten_args
        .iter()
        .any(|arg| arg.contains(".compile-")));
    plan.cleanup().unwrap();
}

#[test]
fn link_plan_rewrites_primary_and_declared_secondary_outputs() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let primary: NormalizedPath = temp.path().join("app.exe").into();
    let import: NormalizedPath = temp.path().join("app.lib").into();
    let plan = StagedCompilePlan::link(
        temp.path(),
        &[
            "-o".into(),
            "app.exe".into(),
            "-Wl,--out-implib,app.lib".into(),
        ],
        &primary,
        std::slice::from_ref(&import),
        temp.path(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.outputs.len(), 2);
    assert!(plan
        .rewritten_args
        .iter()
        .any(|arg| arg.contains(".link-") && arg.contains("app.exe")));
    assert!(plan
        .rewritten_args
        .iter()
        .any(|arg| arg.contains(".link-") && arg.contains("app.lib")));
    std::fs::write(
        plan.primary_staged().parent().unwrap().join("implicit.pdb"),
        b"debug",
    )
    .unwrap();
    assert_eq!(plan.unexpected_staged_entries().unwrap().len(), 1);
    plan.cleanup().unwrap();
}

#[test]
fn link_plan_rewrites_absolute_output_once_and_ignores_substrings() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let primary: NormalizedPath = temp.path().join("app.exe").into();
    let absolute = primary.to_string_lossy().into_owned();
    let plan = StagedCompilePlan::link(
        temp.path(),
        &[
            "-o".into(),
            absolute,
            "--trace-symbol=app.exe.helper".into(),
        ],
        &primary,
        &[],
        temp.path(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        plan.rewritten_args[1],
        plan.primary_staged().to_string_lossy()
    );
    assert_eq!(plan.rewritten_args[2], "--trace-symbol=app.exe.helper");
    plan.cleanup().unwrap();
}

#[test]
fn link_plan_rejects_ambiguous_output_token() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let primary: NormalizedPath = temp.path().join("app.exe").into();
    let plan = StagedCompilePlan::link(
        temp.path(),
        &["-Wl,-Map,app.exe,app.exe".into()],
        &primary,
        &[],
        temp.path(),
    );
    assert!(matches!(
        plan,
        StagedPlanOutcome::Unsupported(StagedPlanReason::AmbiguousOutputArgument)
    ));
}

#[test]
fn link_plan_stages_explicit_msvc_debug_output_set() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let primary: NormalizedPath = temp.path().join("app.exe").into();
    let pdb: NormalizedPath = temp.path().join("app.pdb").into();
    let ilk: NormalizedPath = temp.path().join("app.ilk").into();
    let map: NormalizedPath = temp.path().join("app.map").into();
    let args = [
        format!("/OUT:{}", primary.display()),
        format!("/PDB:{}", pdb.display()),
        format!("/ILK:{}", ilk.display()),
        format!("/MAP:{}", map.display()),
    ];
    let plan = StagedCompilePlan::link(temp.path(), &args, &primary, &[pdb, ilk, map], temp.path())
        .unwrap()
        .unwrap();
    assert_eq!(plan.outputs.len(), 4);
    assert!(plan.rewritten_args.iter().all(|arg| arg.contains(".link-")));
    plan.cleanup().unwrap();
}

#[test]
fn link_plan_redirects_implicit_msvc_side_output_before_spawn() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let primary: NormalizedPath = temp.path().join("app.exe").into();
    let implicit_pdb: NormalizedPath = temp.path().join("app.pdb").into();
    let plan = StagedCompilePlan::link(
        temp.path(),
        &["/DEBUG".into(), format!("/OUT:{}", primary.display())],
        &primary,
        &[implicit_pdb],
        temp.path(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.outputs.len(), 2);
    assert!(plan
        .rewritten_args
        .iter()
        .any(|arg| arg.starts_with("/PDB:") && arg.contains(".link-")));
    plan.cleanup().unwrap();
}

#[test]
fn link_plan_rejects_semantic_gnu_map_destination() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let primary: NormalizedPath = temp.path().join("app").into();
    let semantic_map: NormalizedPath = temp.path().join("%.map").into();
    let plan = StagedCompilePlan::link(
        temp.path(),
        &[
            "-o".into(),
            primary.to_string_lossy().into_owned(),
            format!("-Map={}", semantic_map.display()),
        ],
        &primary,
        &[semantic_map],
        temp.path(),
    );
    assert!(matches!(
        plan,
        StagedPlanOutcome::Unsupported(StagedPlanReason::UnsupportedOutputPath)
    ));
}

#[test]
fn link_plan_rejects_unmodeled_output_option_before_spawn() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let primary: NormalizedPath = temp.path().join("app.exe").into();
    let plan = StagedCompilePlan::link(
        temp.path(),
        &[
            format!("/OUT:{}", primary.display()),
            "/IDLOUT:generated/app.idl".into(),
        ],
        &primary,
        &[],
        temp.path(),
    );
    assert!(matches!(
        plan,
        StagedPlanOutcome::Unsupported(StagedPlanReason::UnmodeledSideOutput)
    ));
}

#[test]
fn implicit_msvc_outputs_receive_explicit_staged_destinations() {
    let requested = Path::new("bin/app.pgd");
    let staged = Path::new("staging/app.pgd");
    assert_eq!(
        implicit_msvc_output_option(&["/GENPROFILE".into()], requested, staged),
        Some(format!("/PGD:{}", staged.display()))
    );

    let requested = Path::new("bin/app.iobj");
    let staged = Path::new("staging/app.iobj");
    assert_eq!(
        implicit_msvc_output_option(&["/LTCG:INCREMENTAL".into()], requested, staged),
        Some(format!("/LTCGOUT:{}", staged.display()))
    );

    let requested = Path::new("bin/app.winmd");
    let staged = Path::new("staging/app.winmd");
    assert_eq!(
        implicit_msvc_output_option(&["/WINMD".into()], requested, staged),
        Some(format!("/WINMDFILE:{}", staged.display()))
    );
}

#[test]
fn planner_reason_ids_are_bounded_and_non_sensitive() {
    let profiler = crate::daemon::staged_stats::StagedProfiler::new();
    let mut ids = std::collections::HashSet::new();
    for reason in StagedPlanReason::ALL {
        let id = reason.id();
        assert!(!id.is_empty());
        assert!(id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'_'));
        assert!(!id.contains('/') && !id.contains('\\') && !id.contains(':'));
        assert!(ids.insert(id), "duplicate planner reason ID: {id}");
        profiler.failure(reason.failure());
    }
    let failures = profiler.snapshot().failures;
    for id in ids {
        assert_eq!(failures[&format!("plan_{id}")], 1);
    }
}

#[test]
fn compile_and_archive_rejections_keep_precise_reasons() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let output: NormalizedPath = temp.path().join("hello.o").into();
    assert!(matches!(
        StagedCompilePlan::rustc_for_paths(
            temp.path(),
            &["--emit=link=-".into()],
            &output,
            std::slice::from_ref(&output),
            temp.path(),
        ),
        StagedPlanOutcome::Unsupported(StagedPlanReason::OutputToStdout)
    ));
    assert!(matches!(
        StagedCompilePlan::rustc_for_paths(
            temp.path(),
            &["-o".into()],
            &output,
            std::slice::from_ref(&output),
            temp.path(),
        ),
        StagedPlanOutcome::Unsupported(StagedPlanReason::MissingOptionValue)
    ));
    let duplicate_a: NormalizedPath = temp.path().join("one/same.rlib").into();
    let duplicate_b: NormalizedPath = temp.path().join("two/same.rlib").into();
    assert!(matches!(
        StagedCompilePlan::rustc_for_paths(
            temp.path(),
            &["--out-dir".into(), temp.path().display().to_string()],
            &duplicate_a,
            &[duplicate_a.clone(), duplicate_b],
            temp.path(),
        ),
        StagedPlanOutcome::Unsupported(StagedPlanReason::OutputNameCollision)
    ));
    assert!(matches!(
        StagedCompilePlan::cc(
            temp.path(),
            crate::compiler::CompilerFamily::Clang,
            &["-c".into(), "hello.cpp".into(), "-fmodules".into()],
            &output,
            temp.path(),
            &crate::depgraph::UserDepFlags::default(),
        ),
        StagedPlanOutcome::Unsupported(StagedPlanReason::UnmodeledSideOutput)
    ));
    let executable: NormalizedPath = temp.path().join("hello.exe").into();
    assert!(matches!(
        StagedCompilePlan::cc(
            temp.path(),
            crate::compiler::CompilerFamily::Clang,
            &["-o".into(), "hello.exe".into()],
            &executable,
            temp.path(),
            &crate::depgraph::UserDepFlags::default(),
        ),
        StagedPlanOutcome::Unsupported(StagedPlanReason::UnsupportedOutputRole)
    ));
    assert!(matches!(
        StagedCompilePlan::cc(
            temp.path(),
            crate::compiler::CompilerFamily::Msvc,
            &["/c".into(), "hello.cpp".into()],
            &output,
            temp.path(),
            &crate::depgraph::UserDepFlags::default(),
        ),
        StagedPlanOutcome::Unsupported(StagedPlanReason::MissingRequiredOutputFlag)
    ));
    assert!(matches!(
        StagedCompilePlan::cc(
            temp.path(),
            crate::compiler::CompilerFamily::Clang,
            &["-o".into()],
            &output,
            temp.path(),
            &crate::depgraph::UserDepFlags::default(),
        ),
        StagedPlanOutcome::Unsupported(StagedPlanReason::MissingOptionValue)
    ));
    let archive: NormalizedPath = temp.path().join("libhello.a").into();
    assert!(matches!(
        StagedCompilePlan::archive(
            temp.path(),
            &["rcs".into(), "different.a".into()],
            &archive,
            temp.path(),
        ),
        StagedPlanOutcome::Unsupported(StagedPlanReason::OutputNotInArguments)
    ));
}

#[test]
fn planner_errors_keep_precise_reasons() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let output: NormalizedPath = temp.path().join("hello.rlib").into();
    let blocked_root = temp.path().join("not-a-directory");
    std::fs::write(&blocked_root, b"file").unwrap();
    assert!(matches!(
        StagedCompilePlan::rustc_for_paths(
            &blocked_root,
            &["-o".into(), "hello.rlib".into()],
            &output,
            std::slice::from_ref(&output),
            temp.path(),
        ),
        StagedPlanOutcome::Error(StagedPlanError {
            reason: StagedPlanReason::StagingDirectoryCreate,
            ..
        })
    ));

    let root_output: NormalizedPath = Path::new(std::path::MAIN_SEPARATOR_STR).into();
    assert!(matches!(
        StagedCompilePlan::rustc_for_paths(
            temp.path(),
            &["-o".into(), root_output.to_string_lossy().into_owned()],
            &root_output,
            std::slice::from_ref(&root_output),
            temp.path(),
        ),
        StagedPlanOutcome::Error(StagedPlanError {
            reason: StagedPlanReason::OutputMissingFilename,
            ..
        })
    ));
}

#[test]
fn output_fault_stops_partial_salvage_before_completion() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let archive: NormalizedPath = temp.path().join("target/libx.rlib").into();
    let metadata: NormalizedPath = temp.path().join("target/libx.rmeta").into();
    let plan = StagedCompilePlan::rustc_for_paths(
        temp.path(),
        &["--out-dir".into(), temp.path().display().to_string()],
        &archive,
        &[archive.clone(), metadata.clone()],
        temp.path(),
    )
    .unwrap()
    .unwrap();
    for (index, staged) in plan.output_paths().iter().enumerate() {
        std::fs::write(staged, format!("complete output {index}")).unwrap();
    }
    let fault = StagedFaultGuard::arm(temp.path(), [StagedFaultPoint::MaterializeOutput(1)]);
    let error = plan.materialize(MaterializationMode::Auto).unwrap_err();
    let progress = materialization_error_progress(&error);
    assert_eq!(progress.reflink_count + progress.copy_count, 1);
    assert!(progress.copy_bytes == 0 || progress.copy_bytes == 17);
    assert_eq!(std::fs::read(&archive).unwrap(), b"complete output 0");
    assert!(!metadata.exists());
    fault.assert_all_consumed();
}

#[test]
fn link_plan_accepts_case_sensitive_gnu_map_option() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let primary: NormalizedPath = temp.path().join("app").into();
    let map: NormalizedPath = temp.path().join("app.map").into();
    let plan = StagedCompilePlan::link(
        temp.path(),
        &[
            "-o".into(),
            primary.to_string_lossy().into_owned(),
            "-Map".into(),
            map.to_string_lossy().into_owned(),
        ],
        &primary,
        &[map],
        temp.path(),
    )
    .unwrap();
    assert!(plan.is_some());
}

/// A joined `-MF<path>` must be rewritten once. The planner runs on a helper
/// thread so a regression fails this test instead of wedging the test run.
#[test]
fn cc_plan_rewrites_joined_mf_flag_without_hanging() {
    let _staged = crate::daemon::server::tests::staged_env::StagedArtifactsEnvGuard::set("c-cpp");
    let temp = tempdir().unwrap();
    let cwd = temp.path().to_path_buf();
    let output: NormalizedPath = cwd.join("hello.o").into();
    let depfile: NormalizedPath = cwd.join("deps/hello.d").into();
    let args: Vec<String> = vec![
        "-c".into(),
        "hello.cpp".into(),
        "-o".into(),
        "hello.o".into(),
        "-MD".into(),
        format!("-MF{}", depfile.display()),
        "-DAFTER_MF".into(),
    ];
    let dep_flags = crate::depgraph::UserDepFlags {
        has_md: true,
        mf_path: Some(depfile),
        ..Default::default()
    };
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let plan = StagedCompilePlan::cc(
            &cwd,
            crate::compiler::CompilerFamily::Clang,
            &args,
            &output,
            &cwd,
            &dep_flags,
        );
        let _ = sender.send(plan.unwrap());
    });
    let plan = receiver
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("planner did not finish: joined -MF<path> loops forever")
        .unwrap();
    let mf_args: Vec<&String> = plan
        .rewritten_args
        .iter()
        .filter(|arg| arg.starts_with("-MF"))
        .collect();
    assert_eq!(mf_args.len(), 1);
    assert!(mf_args[0].contains(".compile-") && mf_args[0].ends_with("hello.d"));
    assert_eq!(plan.rewritten_args.last().unwrap(), "-DAFTER_MF");
    assert_eq!(plan.outputs.len(), 2);
    plan.cleanup().unwrap();
}

/// Regression test for #2239: MSVC `.pdb` sidecars are declared so they stage
/// and replay when emitted, but compiles that emit no `.pdb` (e.g. debuginfo
/// disabled or windows-gnu host) must not fail materialization with NotFound.
#[test]
fn rustc_optional_pdb_sidecar_skips_missing_and_materializes_present() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let staging = temp.path().join("staging");
    let out_dir = temp.path().join("rustc-output");
    let primary: NormalizedPath = out_dir.join("doc_demo.exe").into();
    let depfile: NormalizedPath = out_dir.join("doc_demo.d").into();
    let pdb: NormalizedPath = out_dir.join("doc_demo.pdb").into();
    let args: Vec<String> = vec![
        "--crate-name".into(),
        "doc_demo".into(),
        "--emit=dep-info,link".into(),
        "--out-dir".into(),
        out_dir.to_string_lossy().into_owned(),
        "lib.rs".into(),
    ];
    let expected = vec![primary.clone(), depfile.clone(), pdb.clone()];

    // Case 1: compiler produced exe + depfile, but no pdb.
    let plan =
        StagedCompilePlan::rustc_for_paths(&staging, &args, &primary, &expected, temp.path())
            .unwrap()
            .unwrap();
    assert_eq!(
        plan.outputs
            .iter()
            .find(|output| output.requested == pdb)
            .map(|output| output.role),
        Some(StagedOutputRole::OptionalSidecar)
    );
    std::fs::write(
        plan.staged_for_requested(primary.as_path()).unwrap(),
        b"exe",
    )
    .unwrap();
    std::fs::write(
        plan.staged_for_requested(depfile.as_path()).unwrap(),
        b"doc_demo.exe: lib.rs\n",
    )
    .unwrap();
    plan.materialize_without_cleanup(MaterializationMode::Auto)
        .expect("missing optional pdb must not fail materialization");
    assert_eq!(std::fs::read(primary.as_path()).unwrap(), b"exe");
    assert!(depfile.exists());
    assert!(!pdb.exists());
    plan.cleanup().unwrap();

    // Case 2: compiler DID emit the pdb; it must be materialized too.
    let plan =
        StagedCompilePlan::rustc_for_paths(&staging, &args, &primary, &expected, temp.path())
            .unwrap()
            .unwrap();
    std::fs::write(
        plan.staged_for_requested(primary.as_path()).unwrap(),
        b"exe2",
    )
    .unwrap();
    std::fs::write(
        plan.staged_for_requested(depfile.as_path()).unwrap(),
        b"doc_demo.exe: lib.rs\n",
    )
    .unwrap();
    std::fs::write(
        plan.staged_for_requested(pdb.as_path()).unwrap(),
        b"pdb-bytes",
    )
    .unwrap();
    plan.materialize_without_cleanup(MaterializationMode::Auto)
        .expect("present optional pdb must materialize");
    assert_eq!(std::fs::read(primary.as_path()).unwrap(), b"exe2");
    assert_eq!(std::fs::read(pdb.as_path()).unwrap(), b"pdb-bytes");
    plan.cleanup().unwrap();
}

/// Regression test for dylint-link 6.6.0 vs 6.2.0 under
/// `DYLINT_BUILDING_LIBRARIES=1`: the `@<toolchain>` sidecar is declared with
/// `StagedOutputRole::OptionalSidecar` so 6.6.0's emitted sidecar is staged
/// (no unexpected staged entries) and materialized, while 6.2.0's omission
/// skips cleanly on `NotFound`. When declared required, omission still fails.
#[test]
fn rustc_optional_dylint_sidecar_handles_660_present_and_620_absent() {
    use crate::daemon::server::ExpectedRustcOutput;
    let _staged = enable_staged_tests();

    let temp = tempdir().unwrap();
    let staging = temp.path().join("staging");
    let release_dir = temp.path().join("target/dylint/libraries/nightly/release");
    let deps_dir = release_dir.join("deps");
    let primary: NormalizedPath = deps_dir.join("libsoldr_dylints.so").into();
    let sidecar: NormalizedPath = release_dir
        .join("libsoldr_dylints@nightly-2026-11-13-x86_64-unknown-linux-gnu.so")
        .into();
    let args: Vec<String> = vec![
        "--crate-name".into(),
        "soldr_dylints".into(),
        "--crate-type=cdylib".into(),
        "--emit=link".into(),
        "--out-dir".into(),
        deps_dir.to_string_lossy().into_owned(),
        "-Clinker=/tools/dylint-link".into(),
        "src/lib.rs".into(),
    ];
    let optional_expected = vec![
        ExpectedRustcOutput::required(primary.clone()),
        ExpectedRustcOutput::optional_sidecar(sidecar.clone()),
    ];

    // Case 1 (dylint-link 6.6.0): emits both primary and @toolchain sidecar.
    let plan = StagedCompilePlan::rustc(&staging, &args, &primary, &optional_expected, temp.path())
        .unwrap()
        .unwrap();
    assert_eq!(
        plan.outputs
            .iter()
            .find(|output| output.requested == sidecar)
            .map(|output| output.role),
        Some(StagedOutputRole::OptionalSidecar)
    );
    std::fs::write(
        plan.staged_for_requested(primary.as_path()).unwrap(),
        b"cdylib-660",
    )
    .unwrap();
    std::fs::write(
        plan.staged_for_requested(sidecar.as_path()).unwrap(),
        b"sidecar-660",
    )
    .unwrap();
    assert!(
        plan.unexpected_staged_entries().unwrap().is_empty(),
        "6.6.0 sidecar must be declared and never reported as unexpected"
    );
    plan.materialize_without_cleanup(MaterializationMode::Auto)
        .expect("6.6.0 present optional sidecar must materialize");
    assert_eq!(std::fs::read(primary.as_path()).unwrap(), b"cdylib-660");
    assert_eq!(std::fs::read(sidecar.as_path()).unwrap(), b"sidecar-660");
    plan.cleanup().unwrap();
    std::fs::remove_file(primary.as_path()).unwrap();
    std::fs::remove_file(sidecar.as_path()).unwrap();

    // Case 2 (dylint-link 6.2.0): omits @toolchain sidecar under DYLINT_BUILDING_LIBRARIES=1.
    let plan = StagedCompilePlan::rustc(&staging, &args, &primary, &optional_expected, temp.path())
        .unwrap()
        .unwrap();
    std::fs::write(
        plan.staged_for_requested(primary.as_path()).unwrap(),
        b"cdylib-620",
    )
    .unwrap();
    plan.materialize_without_cleanup(MaterializationMode::Auto)
        .expect("6.2.0 absent optional sidecar must skip cleanly on NotFound");
    assert_eq!(std::fs::read(primary.as_path()).unwrap(), b"cdylib-620");
    assert!(!sidecar.exists());
    plan.cleanup().unwrap();

    // Case 3 (required sidecar): missing sidecar must still fail loudly.
    let required_expected = vec![
        ExpectedRustcOutput::required(primary.clone()),
        ExpectedRustcOutput::required(sidecar.clone()),
    ];
    let plan = StagedCompilePlan::rustc(&staging, &args, &primary, &required_expected, temp.path())
        .unwrap()
        .unwrap();
    std::fs::write(
        plan.staged_for_requested(primary.as_path()).unwrap(),
        b"cdylib-req",
    )
    .unwrap();
    plan.materialize_without_cleanup(MaterializationMode::Auto)
        .expect_err("missing required dylint sidecar must fail materialization");
    plan.cleanup().unwrap();
}

/// Regression test for #2239: when a required output is missing from staging,
/// distinguish "declared output was never produced" from "staging directory
/// vanished".
#[test]
fn missing_required_staged_output_reports_produced_outputs_and_missing_root() {
    let temp = tempdir().unwrap();
    let root: NormalizedPath = temp.path().join("private").into();
    std::fs::create_dir_all(root.as_path()).unwrap();
    std::fs::write(root.join("doc_demo.d"), b"dep").unwrap();
    let plan = StagedCompilePlan::for_test(
        root.clone(),
        vec![StagedOutputPlan {
            requested: temp.path().join("out/doc_demo.exe").into(),
            staged: root.join("doc_demo.exe"),
            role: StagedOutputRole::Regular,
        }],
    );

    let err = plan
        .materialize_without_cleanup(MaterializationMode::Auto)
        .expect_err("missing required output must fail");
    let msg = err.to_string();
    assert!(msg.contains("doc_demo.exe"), "missing source named: {msg}");
    assert!(
        msg.contains("payload declared as regular"),
        "role named: {msg}"
    );
    assert!(
        msg.contains("produced outputs were: [doc_demo.d]"),
        "observed staging entries listed: {msg}"
    );

    std::fs::remove_dir_all(root.as_path()).unwrap();
    let err = plan
        .materialize_without_cleanup(MaterializationMode::Auto)
        .expect_err("missing staging dir must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("staging directory missing"),
        "vanished staging root distinguished: {msg}"
    );
}

/// Regression test for #2280: Apple `.dSYM` directory bundles from
/// `-C split-debuginfo=packed` are staged with `StagedOutputRole::Directory`
/// and uplifted transactionally from staging without deleting the staged tree.
#[test]
fn rustc_apple_dsym_directory_is_staged_and_uplifted_preserving_tree() {
    let _staged = enable_staged_tests();
    let temp = tempdir().unwrap();
    let staging = temp.path().join("staging");
    let out_dir = temp.path().join("target/aarch64-apple-darwin/release/deps");
    let primary: NormalizedPath = out_dir.join("kernal_symbolize-abc").into();
    let depfile: NormalizedPath = out_dir.join("kernal_symbolize-abc.d").into();
    let dsym: NormalizedPath = out_dir.join("kernal_symbolize-abc.dSYM").into();
    let args: Vec<String> = vec![
        "--crate-name".into(),
        "kernal_symbolize".into(),
        "--crate-type=bin".into(),
        "--target=aarch64-apple-darwin".into(),
        "--emit=dep-info,link".into(),
        "-Csplit-debuginfo=packed".into(),
        "-Cdebuginfo=2".into(),
        "--out-dir".into(),
        out_dir.to_string_lossy().into_owned(),
        "src/main.rs".into(),
    ];
    let expected = vec![primary.clone(), depfile.clone(), dsym.clone()];
    let plan =
        StagedCompilePlan::rustc_for_paths(&staging, &args, &primary, &expected, temp.path())
            .unwrap()
            .unwrap();
    assert_eq!(
        plan.outputs
            .iter()
            .find(|output| output.requested == dsym)
            .map(|output| output.role),
        Some(StagedOutputRole::Directory)
    );

    let staged_primary = plan.staged_for_requested(primary.as_path()).unwrap();
    let staged_depfile = plan.staged_for_requested(depfile.as_path()).unwrap();
    let staged_dsym = plan.staged_for_requested(dsym.as_path()).unwrap();
    std::fs::write(staged_primary.as_path(), b"macho-bin").unwrap();
    std::fs::write(
        staged_depfile.as_path(),
        b"kernal_symbolize-abc: src/main.rs\n",
    )
    .unwrap();
    std::fs::create_dir_all(staged_dsym.join("Contents/Resources/DWARF")).unwrap();
    std::fs::write(staged_dsym.join("Contents/Info.plist"), b"<plist/>").unwrap();
    std::fs::write(
        staged_dsym.join("Contents/Resources/DWARF/kernal_symbolize-abc"),
        b"dwarf-payload",
    )
    .unwrap();

    plan.materialize_without_cleanup(MaterializationMode::Auto)
        .expect("apple dSYM bundle must materialize from staging");

    assert_eq!(std::fs::read(primary.as_path()).unwrap(), b"macho-bin");
    assert_eq!(
        std::fs::read(dsym.join("Contents/Info.plist")).unwrap(),
        b"<plist/>"
    );
    assert_eq!(
        std::fs::read(dsym.join("Contents/Resources/DWARF/kernal_symbolize-abc")).unwrap(),
        b"dwarf-payload"
    );
    assert!(
        staged_dsym.join("Contents/Info.plist").is_file(),
        "staged dSYM must remain intact for detached durable publication"
    );
    plan.cleanup().unwrap();
}
