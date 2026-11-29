//! Domain layer: entities, ports (traits), rules and services, with no I/O.
//! Depended on by `batlehub-adapters`, `batlehub-web` and the server.

pub mod entities;
pub mod error;
pub mod lockfile;
pub mod ports;
pub mod rules;
pub mod services;
