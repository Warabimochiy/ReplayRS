//! OS-independent, zero-dependency core primitives for ReplayRS.
//!
//! Isolated in a pure-Rust crate so memory-safety critical unsafe primitives
//! (`SpscAudioRing`, `SlabPool`) can be continuously verified under Linux CI + Miri
//! in addition to Windows x64/x86 builds.

pub mod mic_dsp;
pub mod slab_pool;
pub mod spsc_ring;

pub use mic_dsp::{MicDspChain, MicDspConfig};
pub use slab_pool::{PacketBytes, SlabPool, SlabStats, DEFAULT_SLAB_BYTES};
pub use spsc_ring::{SpscAudioRing, SPSC_CAP};
