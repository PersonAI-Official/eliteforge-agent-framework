//! Opt-in context reduction and artifact offload, independent of host business state.
extern crate self as eliteforge_agent_context;

mod artifact;
mod compression;
mod file_read;
mod summary;
pub use artifact::*;
pub use compression::*;
pub use file_read::*;
pub use summary::*;

mod media;
pub use media::*;

mod media_hydrator;
pub use media_hydrator::*;

mod image_evidence;
pub use image_evidence::*;

mod pdf_evidence;
pub use pdf_evidence::*;
