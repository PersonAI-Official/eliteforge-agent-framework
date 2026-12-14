//! Local-first Agent assembly. Enable the default preset or compose individual
//! tool packs and external drivers in a host-owned Framework environment.
//! Filesystem and command access require explicit configuration.

#[cfg(feature = "external")]
pub mod external;
pub mod tools;

#[cfg(feature = "defaults")]
mod pack;
#[cfg(feature = "defaults")]
pub use pack::*;
