//! The Hugging Face Hub (RFC 0058): `huggingface_hub`'s read protocol, from
//! the instance to the Hub.

mod client;
mod models;
#[cfg(test)]
mod tests;
mod xet;

pub use client::HuggingfaceRegistryClient;
