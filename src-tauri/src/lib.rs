#![forbid(unsafe_code)]
pub mod clubs;
#[cfg(feature = "cluster-rpc")]
pub mod compute_rpc;
#[cfg(feature = "cluster-rpc")]
pub mod worker;
pub mod contracts;
#[cfg(feature = "desktop")]
mod desktop;
pub mod enrich;
#[cfg(feature = "cluster-store")]
pub mod index_store;
#[cfg(feature = "cluster-store")]
pub mod replica;
#[cfg(all(feature = "cluster-store", feature = "cluster-rpc"))]
pub mod autoscale;
#[cfg(all(feature = "cluster-store", feature = "cluster-rpc"))]
pub mod coordinator;
#[cfg(all(feature = "cluster-store", feature = "cluster-rpc"))]
pub mod desktop_compute;
#[cfg(all(feature = "cluster-store", feature = "cluster-rpc"))]
pub mod distributed_search;
#[cfg(all(feature = "cluster-store", feature = "cluster-rpc"))]
pub mod scheduler;
pub mod jobs;
pub mod local_pool;
pub mod names;
pub mod optimizer;
pub mod parser;
pub mod personality;
pub mod planner;
pub mod quick_load;
pub mod ranked_search;
pub mod ratings;
pub mod recruitment;
pub mod save_reader;
pub mod scouting;
pub mod staff;
pub mod storage;
pub mod valuation;
#[cfg(feature = "desktop")]
pub use desktop::run;
