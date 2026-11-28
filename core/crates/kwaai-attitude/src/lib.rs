//! # kwaai-attitude
//!
//! Semantic attitude for unit embeddings: angular ("latitude/longitude")
//! coordinates, reference frames, attitude cards and gazetteers.
//!
//! Embeddings are unit vectors, so their meaning lives on a sphere. A *frame*
//! (a rotation) decides which directions come first; in it, each text has an
//! *elevation* (angle from the corpus pole), *latitudes* on named axes, and
//! *meridians* found from the corpus. A *gazetteer* names the places a text is
//! near using an ontology (e.g. IPTC Media Topics, MeSH).
//!
//! All linear algebra is pure Rust ([`faer`]): no BLAS, LAPACK or OpenMP, so
//! results are deterministic and the crate is memory-safe end to end. This
//! crate is the Rust port of the research prototype in the PX repository
//! (`polar_nn/embeddings/`), moved here after native-library crashes and silent
//! numeric corruption in the Python stack.
//!
//! Stage 1 (this version): angles, frames, attitude model, gazetteer.

pub mod angles;
pub mod attitude;
pub mod frames;
pub mod gazetteer;
pub mod linalg;

pub use attitude::{Attitude, AttitudeModel};
pub use frames::{concept_direction, Frame, FrameError};
pub use gazetteer::{general_background, Gazetteer};
