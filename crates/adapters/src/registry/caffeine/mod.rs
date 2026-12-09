//! caffeine pack registry (RFC 0055): the [`PackArchiver`] implementation.
//!
//! The kind has no upstream, so there is no `RegistryClient` here — only the
//! archive codecs core does not carry (`zstd`, `flate2`): the `.tar.zst`
//! validator of every publish and the deterministic repacker of every import.
//!
//! [`PackArchiver`]: batlehub_core::ports::PackArchiver

mod archive;

#[cfg(test)]
mod tests;

pub use archive::CaffeinePackArchiver;
