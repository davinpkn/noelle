//! TDS 7.4 wire protocol.
//!
//! The crate is split so each layer can be tested without a socket:
//!
//! * [`packet`] — 8-byte packet headers, message reassembly and splitting.
//! * [`prelogin`] — capability negotiation (version, encryption, MARS).
//! * [`login7`] — the `LOGIN7` payload, including password de-obfuscation.
//! * [`types`] — `TYPE_INFO` plus value encoding for `COLMETADATA`, `ROW` and
//!   RPC parameters.
//! * [`token`] — the token stream the server writes back.
//! * [`rpc`] — RPC requests, chiefly `sp_executesql` (ProcID 10).
//! * [`transaction`] — transaction manager requests from clients that do not
//!   send `BEGIN`/`COMMIT` as SQL text.
//! * [`tls`] — the TDS 7.x quirk that wraps the TLS handshake in `PRELOGIN`
//!   packets.
//!
//! Only TDS 7.4 is negotiated. A 7.1–7.3 client is answered with a 7.4
//! `LOGINACK`, which is what SQL Server 2022 does.

#![forbid(unsafe_code)]

pub mod error;
pub mod login7;
pub mod packet;
pub mod prelogin;
pub mod rpc;
pub mod tls;
pub mod token;
pub mod transaction;
pub mod types;

pub use error::{Result, TdsError};
pub use packet::{Message, MessageStream, PacketHeader, PacketType, Status};
