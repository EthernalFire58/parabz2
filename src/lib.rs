//! `parabz2` — A 100% C ABI-compatible, multi-threaded, block-parallel drop-in replacement for `libbz2`.

pub mod codec;
pub mod ffi;
pub mod pipeline;

pub use ffi::*;
