//! Pure-Rust MongoDB & MongoDB Atlas `OP_MSG` driver ([`MongoDriver`]).
//!
//! * Wire protocol: `OP_MSG` (opcode `2013`) over `BoxedStream` with `datarig-tls` byte-0 TLS
//!   (SNI/certificate verification always targeting the dialed MongoDB hostname).
//! * Discovery: `mongodb+srv://` DNS SRV & TXT seedlist discovery (`hickory-resolver`),
//!   replica-set primary discovery, `loadBalanced: true`, and SSH tunnel `directConnection=true`
//!   enforcement.
//! * Authentication: pure-Rust `SCRAM-SHA-256` (`ring`, `stringprep::saslprep`, `zeroize`).
//! * Read-only safety: `connectionStatus` role/privilege proof plus `datarig-core`'s strict
//!   allowlist JSON command classifier.

mod connect;
mod driver;
mod engine;
mod meta;
mod query;
mod read_only;
mod scram;
mod session;
mod target;
mod values;
mod wire;

pub use driver::MongoDriver;
