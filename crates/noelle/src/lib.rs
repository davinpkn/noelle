//! `noelle` — an in-memory SQL Server that speaks TDS 7.4.
//!
//! The crate exposes the listener ([`server`]) and the session reply encoder
//! ([`session`]) so integration tests can prove wire shapes without opening a
//! socket.

#![forbid(unsafe_code)]

pub mod acceptance;
pub mod server;
pub mod session;
