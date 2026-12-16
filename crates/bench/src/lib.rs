//! Benchmark harness for mongot: compares two images on the workloads of chapter 18.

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

pub mod client;
pub mod compare;
pub mod correctness;
pub mod dataset;
pub mod datasets;
pub mod environment;
pub mod generate;
pub mod ground_truth;
pub mod load;
pub mod pools;
pub mod prepare;
pub mod query;
pub mod ramp;
pub mod recorder;
pub mod report;
pub mod results;
pub mod round;
pub mod schedule;
pub mod session;
pub mod stats;
pub mod workload;
