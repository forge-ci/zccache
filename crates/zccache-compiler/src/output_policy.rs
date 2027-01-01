//! Semantic output classification used by the immutable-output rollout.
//!
//! The classification deliberately does not infer safety from a filename
//! alone.  The parser supplies the compiler family and invocation mode; this
//! module turns that information into a conservative delivery policy.

use crate::CompilerFamily;

/// The logical role of a compiler-produced file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputRole {
    /// Rust metadata consumed as a read-only interface.
    RustMetadata,
    /// Rust archive (`.rlib` or static library).
    RustArchive,
    /// A native compiler object file.
    Object,
    /// A dependency file consumed by a build system.
    DepInfo,
    /// A precompiled header or module artifact.
    PrecompiledHeaderOrModule,
    /// A program or shared-library output.
    ExecutableOrLibrary,
    /// A linker/debug side output whose lifecycle is compiler-specific.
    LinkerSideOutput,
    /// An output whose producer/consumer contract is not proven.
    MutableOpaque,
}

/// What a producer and its consumers promise about mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationContract {
    /// Consumers do not edit bytes and the producer replaces the path.
    ImmutableConsumer,
    /// The producer writes a new file by replacement, never in place.
    AtomicReplaceOnly,
    /// A consumer or producer may edit/truncate the file in place.
    MayEditInPlace,
    /// No reliable contract is known.
    Unknown,
}

/// Delivery options for a published immutable object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryPolicy {
    /// Reflink is preferred; a full copy is the safe fallback.
    ReflinkPreferred,
    /// Hardlink is allowed only after the semantic allowlist and platform
    /// lifecycle tests pass.  It is not COW.
    HardlinkEligible,
    /// Never share an inode with the requested output.
    IndependentOnly,
}

/// A complete semantic classification for one output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputClassification {
    pub role: OutputRole,
    pub mutation: MutationContract,
    pub delivery: DeliveryPolicy,
}

impl OutputClassification {
    /// Conservative classification for a parsed compiler invocation.
    #[must_use]
    pub fn for_compiler(family: CompilerFamily, output_name: &str) -> Self {
        let extension = output_name
            .rsplit_once('.')
            .map_or("", |(_, extension)| extension);
        match family {
            CompilerFamily::Rustc if matches!(extension, "rmeta") => Self {
                role: OutputRole::RustMetadata,
                mutation: MutationContract::ImmutableConsumer,
                delivery: DeliveryPolicy::ReflinkPreferred,
            },
            CompilerFamily::Rustc if matches!(extension, "rlib") => Self {
                role: OutputRole::RustArchive,
                mutation: MutationContract::ImmutableConsumer,
                delivery: DeliveryPolicy::ReflinkPreferred,
            },
            CompilerFamily::Gcc | CompilerFamily::Clang | CompilerFamily::Msvc
                if extension == "o" || extension == "obj" =>
            {
                Self {
                    role: OutputRole::Object,
                    mutation: MutationContract::AtomicReplaceOnly,
                    delivery: DeliveryPolicy::ReflinkPreferred,
                }
            }
            CompilerFamily::Gcc | CompilerFamily::Clang | CompilerFamily::Msvc
                if matches!(extension, "pch" | "gch" | "pcm") =>
            {
                Self {
                    role: OutputRole::PrecompiledHeaderOrModule,
                    mutation: MutationContract::AtomicReplaceOnly,
                    delivery: DeliveryPolicy::ReflinkPreferred,
                }
            }
            _ if extension == "d" => Self {
                role: OutputRole::DepInfo,
                mutation: MutationContract::MayEditInPlace,
                delivery: DeliveryPolicy::IndependentOnly,
            },
            _ if matches!(extension, "pch" | "gch" | "pcm") => Self {
                role: OutputRole::PrecompiledHeaderOrModule,
                mutation: MutationContract::Unknown,
                delivery: DeliveryPolicy::IndependentOnly,
            },
            CompilerFamily::Gcc
            | CompilerFamily::Clang
            | CompilerFamily::Msvc
            | CompilerFamily::Rustc
            | CompilerFamily::Rustfmt => Self {
                role: if matches!(
                    family,
                    CompilerFamily::Gcc | CompilerFamily::Clang | CompilerFamily::Msvc
                ) {
                    OutputRole::ExecutableOrLibrary
                } else {
                    OutputRole::MutableOpaque
                },
                mutation: MutationContract::Unknown,
                delivery: DeliveryPolicy::IndependentOnly,
            },
        }
    }
}

/// Return the semantic delivery policy for a rustc output. No rustc output
/// is ever hardlink-eligible (soldr#4382): rustc outputs land in a cargo
/// `target/`, and a plain rustc refuses to replace a read-only shared inode
/// (#1791). `.rmeta` and crate-type-gated `.rlib` prefer a reflink; every
/// other rustc output is independent-only.
#[must_use]
pub fn rustc_output_delivery(
    archive_hardlink_eligible: bool,
    output: &std::path::Path,
) -> DeliveryPolicy {
    let extension = output.extension().and_then(|ext| ext.to_str());
    if extension == Some("rmeta") {
        return DeliveryPolicy::ReflinkPreferred;
    }
    if extension != Some("rlib") {
        return DeliveryPolicy::IndependentOnly;
    }
    if archive_hardlink_eligible {
        DeliveryPolicy::ReflinkPreferred
    } else {
        DeliveryPolicy::IndependentOnly
    }
}

/// Parse rustc crate-type flags for the archive hardlink allowlist.
#[must_use]
pub fn rustc_archive_hardlink_eligible(args: &[String]) -> bool {
    let mut crate_types = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--crate-type" {
            if let Some(value) = args.get(i + 1) {
                crate_types.extend(value.split(','));
            }
            i += 2;
            continue;
        }
        if let Some(value) = args[i].strip_prefix("--crate-type=") {
            crate_types.extend(value.split(','));
        }
        i += 1;
    }
    crate_types
        .into_iter()
        .any(|crate_type| matches!(crate_type, "lib" | "rlib"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_outputs_are_never_hardlink_candidates() {
        for name in ["libx.rlib", "libx.rmeta", "x", "x.d"] {
            assert_ne!(
                OutputClassification::for_compiler(CompilerFamily::Rustc, name).delivery,
                DeliveryPolicy::HardlinkEligible,
                "{name}"
            );
        }
        for (eligible, name) in [(true, "x.rlib"), (true, "x.rmeta"), (false, "x.rmeta")] {
            assert_ne!(
                rustc_output_delivery(eligible, std::path::Path::new(name)),
                DeliveryPolicy::HardlinkEligible,
                "{name}"
            );
        }
        assert_eq!(
            OutputClassification::for_compiler(CompilerFamily::Rustc, "x.exe").delivery,
            DeliveryPolicy::IndependentOnly
        );
        assert_eq!(
            OutputClassification::for_compiler(CompilerFamily::Clang, "x.o").delivery,
            DeliveryPolicy::ReflinkPreferred
        );
        assert_eq!(
            OutputClassification::for_compiler(CompilerFamily::Clang, "x.pch").role,
            OutputRole::PrecompiledHeaderOrModule
        );
    }

    #[test]
    fn depfiles_and_unknown_outputs_are_never_shared() {
        assert_eq!(
            OutputClassification::for_compiler(CompilerFamily::Gcc, "x.d").delivery,
            DeliveryPolicy::IndependentOnly
        );
        assert_eq!(
            OutputClassification::for_compiler(CompilerFamily::Gcc, "custom.output").delivery,
            DeliveryPolicy::IndependentOnly
        );
    }

    #[test]
    fn rust_archive_policy_requires_semantic_crate_type() {
        assert_eq!(
            rustc_output_delivery(true, std::path::Path::new("x.rlib")),
            DeliveryPolicy::ReflinkPreferred
        );
        assert_eq!(
            rustc_output_delivery(false, std::path::Path::new("x.rlib")),
            DeliveryPolicy::IndependentOnly
        );
        assert_eq!(
            rustc_output_delivery(false, std::path::Path::new("x.rmeta")),
            DeliveryPolicy::ReflinkPreferred
        );
        assert!(rustc_archive_hardlink_eligible(&[
            "--crate-type=rlib".into()
        ]));
        assert!(!rustc_archive_hardlink_eligible(&[
            "--crate-type=bin".into()
        ]));
    }
}
