//! The JavaScript interface of the rumble engine, compiled to WebAssembly for
//! the TypeScript package.
//!
//! What rumble does lives in `rumble-core`: the schema, abilities, reads and
//! writes, transports, limits. This crate only connects that to JavaScript:
//!
//! - It reads what an app passes (options, filters, callbacks) and hands it to
//!   the engine ([`setup`], [`options`], [`abilities`], [`filters`]); the
//!   Drizzle schema becomes Toasty models ([`catalog`]).
//! - It gives the engine what a JS runtime has instead of the operating
//!   system: a database client ([`driver`]), an event loop ([`runtime`]),
//!   timers and `fetch` ([`host`]), OpenTelemetry and loggers ([`tracing_js`]).
//! - It turns requests, rows and errors into JS values and back
//!   ([`transport`], [`columns`], [`convert`], [`errors`]).
//!
//! Anything a Rust app needs as well belongs in `rumble-core`. Anything that
//! needs no Rust, such as the types of Drizzle, belongs in `lib/ts`.
//!
//! Filters mirror Toasty's builder call for call: `p.ownerId.eq(1)` builds the
//! same expression as `Post::fields().owner_id().eq(1)` in Rust. They stay in
//! Rust and JS holds handles to them, so there is no wire format.

// nobody uses this crate from Rust: its docs are for those who work on it
#![allow(rustdoc::private_intra_doc_links)]

mod abilities;
mod call;
pub mod catalog;
mod columns;
mod config;
mod convert;
mod driver;
mod engine;
mod errors;
pub mod filter_path;
mod filters;
mod grants;
mod host;
mod js;
mod options;
mod pubsub;
mod runtime;
mod scalars;
mod scope;
mod setup;
mod tools;
mod tracing_js;
mod transport;
mod where_object;

pub use abilities::*;
pub use columns::*;
pub use engine::*;
pub use errors::*;
pub use filters::*;
pub use options::*;
pub use scalars::*;
pub use setup::*;
pub use tools::*;
pub use transport::*;

use wasm_bindgen::prelude::*;

/// The TypeScript types of plain JSON: [`catalog::Catalog`], and `ErrorCode`
/// and `NormalizedAddress` of `rumble_core`.
#[wasm_bindgen(typescript_custom_section)]
const TYPES: &str = include_str!("types.d.ts");
