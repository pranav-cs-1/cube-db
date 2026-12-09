//! cube-db is a high-performance, local analytical database queried with Cube's JSON query format.
//!
//! Layers, from the bottom up
//! * [`storage`] holds columnar in-memory tables, CSV ingestion and a binary cache format.
//! * [`model`] is the Cube-style data model (cubes, dimensions, measures, segments, joins).
//! * [`query`] covers the query format, planner, vectorized predicates and time handling.
//! * [`exec`] is the parallel, morsel-driven execution engine.
//! * [`engine`] owns the query lifecycle, result cache and Cube REST response formats.
//! * [`server`] provides the HTTP API and browser playground.

#[macro_use]
pub mod error;
pub mod bench;
pub mod engine;
pub mod exec;
pub mod model;
pub mod query;
pub mod sample;
pub mod server;
pub mod storage;
pub mod timeutil;

pub use engine::{Engine, EngineConfig};
pub use error::{Error, Result};
pub use model::{LoadOptions, Model};
