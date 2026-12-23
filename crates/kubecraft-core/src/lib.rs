//! Headless Kubernetes back end for Kubecraft.
//!
//! This crate has no user-interface dependency so kubeconfig handling, sessions and
//! resource queries can be tested, scripted and reused without a window.

pub mod config;
pub mod error;
pub mod pods;
pub mod session;
pub mod store;

pub use config::{
    ContextInfo, Inventory, inventory_from_yaml, load_inventory, load_inventory_from,
};
pub use error::CoreError;
pub use pods::{PodRow, list_pods};
pub use session::{fetch_pods, fetch_pods_from};
pub use store::KubeconfigStore;
