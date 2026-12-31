//! File metadata cache for zccache.
//!
//! Provides a fast, concurrent, in-memory cache of filesystem metadata
//! to reduce redundant stat calls during compilation.

#![cfg_attr(
    test,
    allow(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants,
        reason = "a wildcard in a test panics on an unexpected variant, so it cannot hide one"
    )
)]

pub mod cache_system;
pub mod clock;
pub mod identity;
pub mod metadata;
pub mod persistence;
pub mod relocatable;
pub mod verify;

pub use cache_system::CacheSystem;
pub use clock::{ChangeJournal, Clock};
pub use identity::FileIdentity;
pub use metadata::{
    CandidateEvictionResult, Confidence, EvictionCandidate, FileMetadata, MetadataCache,
};
pub use persistence::FORMAT_VERSION;
pub use verify::VerifyResult;
