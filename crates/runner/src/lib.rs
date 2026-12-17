//! Conformance runner for mongot: runs YAML scenarios against a mongot image.

#![forbid(unsafe_code)]
#![deny(clippy::allow_attributes, clippy::allow_attributes_without_reason)]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_in_result,
        clippy::panic_in_result_fn,
        clippy::get_unwrap,
        clippy::string_slice,
        clippy::let_underscore_must_use,
        clippy::let_underscore_future,
        clippy::map_err_ignore,
        clippy::dbg_macro,
        clippy::fn_params_excessive_bools,
        clippy::struct_excessive_bools,
        clippy::wildcard_enum_match_arm,
        clippy::as_conversions
    )
)]

pub mod captures;
pub mod config;
pub mod docker;
pub mod embedding;
pub mod executor;
pub mod fixture;
pub mod goldens;
pub mod grpc;
pub mod image;
pub mod matcher;
pub mod memory;
pub mod mongot;
pub mod namespace;
pub mod pool;
pub mod proxy;
pub mod reference;
pub mod render;
pub mod replset;
pub mod scenario;
pub mod suite;
pub mod template;
