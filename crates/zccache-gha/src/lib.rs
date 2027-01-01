#![cfg_attr(
    test,
    allow(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants,
        reason = "a wildcard in a test panics on an unexpected variant, so it cannot hide one"
    )
)]

pub mod client;
pub use client::{GhaCache, GhaError};
