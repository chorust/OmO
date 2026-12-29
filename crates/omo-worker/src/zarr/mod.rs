//! Fixed-root, generation-bound WeatherNext Zarr access confined to the worker.

pub mod auth;
pub mod cache;
pub mod catalog;
pub mod manifest;
pub mod planner;
pub mod provenance;
pub mod reader;
pub mod region;
pub mod remote_catalog;
pub mod run;
pub mod scheduler;
pub mod service;
pub mod stations;
pub mod store;

pub use service::ZarrService;
