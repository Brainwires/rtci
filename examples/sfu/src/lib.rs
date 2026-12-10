#![forbid(unsafe_code)]
#![warn(missing_docs)]

//! Thin re-export of [`rtci_sfu`] for the example SFU binary (`src/main.rs`) and its
//! virtual-time integration tests (`tests/virtual_time.rs`).

pub use rtci_sfu::{driver, http, layers, rewrite, sfu, vp8};
