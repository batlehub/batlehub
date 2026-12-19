//! The Hugging Face Hub kind (RFC 0058 §4.4, §6.4): this instance is
//! `HF_ENDPOINT`. A `proxy` registry relays the Hub's read side; a `local`
//! one answers the same routes from its own repositories, and the write side.

pub mod commit;
mod hosted;
pub mod read;
pub mod upload;
pub mod write;
pub mod xet;
