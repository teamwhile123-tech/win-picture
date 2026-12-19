//! Decoded-image memory cache and bounded prefetch decode pool (M2).
//!
//! * [`ByteLru`] - generic byte-capacity LRU cache with O(1) get/insert/evict.
//! * [`AssetPool`] - fixed-size worker pool that decodes the prefetch window
//!   around the currently viewed image, writes successful results into the
//!   LRU and reports every fresh result through a callback.
//!
//! The pool never decodes on the calling thread, never calls the callback while
//! holding an internal lock, and never spawns a thread per image.

// The M2 API is wired into the app layer by the lead; until then not every
// public item has an in-crate user. Keep the module warning-clean like `fs`.
#![allow(dead_code, unused_imports)]

pub mod lru;
pub mod pool;

pub use lru::ByteLru;
pub(crate) use pool::PathKey;
pub use pool::{AssetPool, CacheEvent, PoolConfig, ReadyAsset};
