//! Full-chain process management and `/v1/full-chain/*` + `/healthz` HTTP routes.

pub mod dependencies;
pub mod manager;
pub mod routes;

pub use manager::{FullChainConfig, FullChainError, FullChainManager, ManagedService, ProcessInfo};
pub use routes::{router, FullChainState};
