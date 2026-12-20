//! Process-wide memory budgets derived from the machine's physical memory.
//!
//! WinPic used to enforce fixed 512 MiB decode and cache limits. A
//! 14256x9504 JPEG needs about 517 MiB as RGBA8 even though the compressed
//! file is only ~17 MB, so the fixed limit rejected perfectly viewable
//! images on machines with plenty of RAM. The per-image decode budget and the
//! default asset-cache capacity are now derived from the physical memory
//! reported by the OS and computed once for the lifetime of the process.
//!
//! * **Decode budget** (per buffer): one eighth of the smaller of total RAM
//!   and twice the currently available RAM, clamped to
//!   [`MIN_DECODE_BUDGET_BYTES`] (512 MiB) ..= [`MAX_DECODE_BUDGET_BYTES`]
//!   (2 GiB). A 64 GiB desktop with ~36 GiB free gets the 2 GiB cap; a
//!   16 GiB machine with 8 GiB free also gets 2 GiB; an 8 GiB machine with
//!   6 GiB free gets 1 GiB; a low-memory machine keeps the 512 MiB floor.
//! * **Asset cache**: twice the decode budget, but capped at
//!   [`MAX_CACHE_CAPACITY_BYTES`] (512 MiB) and at half of the available
//!   memory. The cap keeps several simultaneously open windows (one process
//!   each) from each holding multiple GiB of decoded pixels; the dynamic
//!   prefetch window (see `session::prefetch_extent`) additionally shrinks
//!   the neighbourhood around very large images. An image larger than the
//!   cache is still decoded and displayed, it is just not retained.
//! * **Decode workers**: the cache reservation is deducted from the
//!   available memory first, then each worker is charged its transient
//!   peak (`2 * budget` for the native plus final buffers); never below one
//!   worker and never above the core-count default (2..=4). See
//!   [`decode_workers_for`].
//!
//! On platforms where the physical memory cannot be queried the conservative
//! 512 MiB floor (and a 512 MiB cache) is used.

use std::sync::OnceLock;

/// Minimum per-image decode budget (512 MiB).
///
/// Every individual buffer allocated while decoding one image (the decoder's
/// native output buffer as well as the final RGBA8 buffer) is bounded by the
/// runtime budget, which is never smaller than this value. On platforms where
/// the physical memory cannot be queried this floor is used as the budget.
pub const MIN_DECODE_BUDGET_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum per-image decode budget (2 GiB).
///
/// Even a machine with hundreds of gigabytes of RAM never allows a single
/// image to allocate more than this for one buffer while decoding. At 4
/// bytes per pixel this allows up to 536,870,912 pixels (for example
/// 23200 x 23200). The hard dimension cap of 32768 px per side still applies.
pub const MAX_DECODE_BUDGET_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Maximum default asset-cache capacity (512 MiB).
///
/// The dynamic default ([`cache_capacity_for`]) never exceeds this even on
/// machines with enough RAM for a larger cache: with the size-aware prefetch
/// window (and out-of-window pruning of large images), 512 MiB holds the
/// current image plus its prefetched neighbours for normal series and bounds
/// per-process retained pixels when several windows are open. Oversized
/// images larger than this cap are still decoded (up to the per-image decode
/// budget of 2 GiB) and displayed, just not retained in the CPU cache.
/// A user-supplied `cache_limit_mb` in `config.toml` may override it.
pub const MAX_CACHE_CAPACITY_BYTES: u64 = 512 * 1024 * 1024;

/// Physical memory reported by the operating system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PhysicalMemory {
    /// Total physical RAM, in bytes.
    pub total_bytes: u64,
    /// Physical RAM currently available for new allocations, in bytes.
    /// Zero when the platform does not report it.
    pub available_bytes: u64,
}

/// Queries the operating system for total and available physical memory.
///
/// Returns `None` when the information is unavailable; callers fall back to
/// the conservative [`MIN_DECODE_BUDGET_BYTES`] budget.
#[cfg(windows)]
pub fn physical_memory() -> Option<PhysicalMemory> {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let mut status = MEMORYSTATUSEX {
        dwLength: u32::try_from(std::mem::size_of::<MEMORYSTATUSEX>()).ok()?,
        ..Default::default()
    };
    // SAFETY: `status` is a valid, correctly sized MEMORYSTATUSEX and lives
    // for the duration of the call; the API only writes into it.
    unsafe { GlobalMemoryStatusEx(&mut status) }.ok()?;
    Some(PhysicalMemory {
        total_bytes: status.ullTotalPhys,
        available_bytes: status.ullAvailPhys,
    })
}

/// Queries the operating system for physical memory (unsupported here).
#[cfg(not(windows))]
pub fn physical_memory() -> Option<PhysicalMemory> {
    None
}

/// Pure policy: decode budget for a physical-memory snapshot.
///
/// `usable = min(total, 2 * available)` (when available memory is reported;
/// otherwise `total`), and the budget is `usable / 8` clamped to
/// `[MIN_DECODE_BUDGET_BYTES, MAX_DECODE_BUDGET_BYTES]`. `None` (unknown
/// memory) yields the conservative floor.
pub fn decode_budget_for(memory: Option<PhysicalMemory>) -> u64 {
    let Some(memory) = memory else {
        return MIN_DECODE_BUDGET_BYTES;
    };
    let usable = if memory.available_bytes > 0 {
        memory
            .total_bytes
            .min(memory.available_bytes.saturating_mul(2))
    } else {
        memory.total_bytes
    };
    (usable / 8).clamp(MIN_DECODE_BUDGET_BYTES, MAX_DECODE_BUDGET_BYTES)
}

/// Pure policy: default asset-cache capacity for a physical-memory snapshot.
///
/// Twice the decode budget, capped at half of the available memory and at
/// [`MAX_CACHE_CAPACITY_BYTES`] (512 MiB), and never below the decode budget
/// unless that budget itself exceeds the cap (images larger than 512 MiB are
/// still decoded and displayed, just not retained).
pub fn cache_capacity_for(memory: Option<PhysicalMemory>) -> u64 {
    let budget = decode_budget_for(memory);
    let doubled = budget.saturating_mul(2);
    let capped = match memory {
        Some(memory) if memory.available_bytes > 0 => doubled.min(memory.available_bytes / 2),
        _ => doubled,
    };
    capped
        .min(MAX_CACHE_CAPACITY_BYTES)
        .max(budget.min(MAX_CACHE_CAPACITY_BYTES))
}

/// Pure policy: how many decode workers may run concurrently.
///
/// The cache reservation ([`cache_capacity_for`], capped at 512 MiB) is
/// deducted from the available memory first; each worker is then charged
/// its transient peak of `2 * budget` (native RGB/RGBA16 buffer plus final
/// buffer), so `cache + workers * 2 * budget <= available` holds whenever
/// at least one worker is affordable. The result is clamped to
/// `1..=default_workers`; when the memory is unknown or not reported,
/// `default_workers` (itself at least 2) is returned unchanged.
pub fn decode_workers_for(memory: Option<PhysicalMemory>, default_workers: usize) -> usize {
    let default_workers = default_workers.max(1);
    let Some(memory) = memory else {
        return default_workers;
    };
    if memory.available_bytes == 0 {
        return default_workers;
    }
    let budget = decode_budget_for(Some(memory)).max(1);
    let cache_reservation = cache_capacity_for(Some(memory));
    let decode_pool = memory.available_bytes.saturating_sub(cache_reservation);
    let per_worker = budget.saturating_mul(2).max(1);
    let affordable = usize::try_from(decode_pool / per_worker).unwrap_or(usize::MAX);
    affordable.clamp(1, default_workers)
}

/// The process-wide decode budget and cache capacity, from one memory snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Budgets {
    decode_bytes: u64,
    cache_bytes: u64,
}

fn process_budgets() -> Budgets {
    static BUDGETS: OnceLock<Budgets> = OnceLock::new();
    *BUDGETS.get_or_init(|| {
        let memory = process_memory();
        Budgets {
            decode_bytes: decode_budget_for(memory),
            cache_bytes: cache_capacity_for(memory),
        }
    })
}

/// The physical-memory snapshot taken once at process start.
///
/// Every budget (decode, cache, worker limit) is derived from this single
/// snapshot so the values are consistent with each other.
pub fn process_memory() -> Option<PhysicalMemory> {
    static MEMORY: OnceLock<Option<PhysicalMemory>> = OnceLock::new();
    *MEMORY.get_or_init(physical_memory)
}

/// The process-wide per-image decode budget, in bytes.
///
/// Cached after the first call: the value does not change while WinPic runs.
pub fn decode_alloc_budget() -> u64 {
    process_budgets().decode_bytes
}

/// The process-wide default asset-cache capacity, in bytes.
///
/// Cached after the first call together with the decode budget.
pub fn cache_capacity_bytes() -> u64 {
    process_budgets().cache_bytes
}

/// The process-wide decode-worker limit for a core-count based default.
///
/// Derived from the same cached memory snapshot as the other budgets.
pub fn decode_worker_limit(default_workers: usize) -> usize {
    decode_workers_for(process_memory(), default_workers)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn memory(total_gib: u64, available_gib: u64) -> PhysicalMemory {
        PhysicalMemory {
            total_bytes: total_gib * GIB,
            available_bytes: available_gib * GIB,
        }
    }

    #[test]
    fn decode_budget_is_one_eighth_of_usable_memory_clamped() {
        // 64 GiB with 36 GiB free: min(64, 72) / 8 = 8 GiB -> 2 GiB cap.
        assert_eq!(
            decode_budget_for(Some(memory(64, 36))),
            MAX_DECODE_BUDGET_BYTES
        );
        // 16 GiB with 8 GiB free: min(16, 16) / 8 = 2 GiB.
        assert_eq!(decode_budget_for(Some(memory(16, 8))), 2 * GIB);
        // 16 GiB with only 4 GiB free: min(16, 8) / 8 = 1 GiB.
        assert_eq!(decode_budget_for(Some(memory(16, 4))), GIB);
        // 8 GiB with 6 GiB free -> 1 GiB.
        assert_eq!(decode_budget_for(Some(memory(8, 6))), GIB);
        // 4 GiB with 3 GiB free -> 512 MiB, the floor.
        assert_eq!(
            decode_budget_for(Some(memory(4, 3))),
            MIN_DECODE_BUDGET_BYTES
        );
        // 8 GiB with only 1 GiB free -> 256 MiB, clamped to the floor.
        assert_eq!(
            decode_budget_for(Some(memory(8, 1))),
            MIN_DECODE_BUDGET_BYTES
        );
        // Unknown memory -> conservative floor.
        assert_eq!(decode_budget_for(None), MIN_DECODE_BUDGET_BYTES);
        // Available memory larger than total is ignored.
        assert_eq!(decode_budget_for(Some(memory(8, 64))), GIB);
        // Zero available memory (not reported) falls back to total.
        assert_eq!(decode_budget_for(Some(memory(8, 0))), GIB);
    }

    #[test]
    fn budget_covers_the_reported_14256x9504_jpeg() {
        // The user's 17 MB JPEG decodes to 14256 x 9504 RGBA8 = 541,956,096
        // bytes (~516.8 MiB), just above the old fixed 512 MiB limit.
        let required = 14_256u64 * 9_504 * 4;
        assert_eq!(required, 541_956_096);
        assert!(required > MIN_DECODE_BUDGET_BYTES);
        // A typical 64 GiB desktop with ~36 GiB free gets the 2 GiB cap.
        let budget = decode_budget_for(Some(memory(64, 36)));
        assert!(budget >= required, "budget {budget} must cover {required}");
        // Even an 8 GiB machine with 6 GiB free gets 1 GiB, which fits.
        assert!(decode_budget_for(Some(memory(8, 6))) >= required);
    }

    #[test]
    fn cache_capacity_is_twice_the_budget_capped_by_available_memory_and_512_mib() {
        // Every tier hits the 512 MiB cap since MIN_DECODE_BUDGET_BYTES is 512 MiB.
        assert_eq!(
            cache_capacity_for(Some(memory(64, 36))),
            MAX_CACHE_CAPACITY_BYTES
        );
        assert_eq!(
            cache_capacity_for(Some(memory(16, 8))),
            MAX_CACHE_CAPACITY_BYTES
        );
        assert_eq!(
            cache_capacity_for(Some(memory(16, 4))),
            MAX_CACHE_CAPACITY_BYTES
        );
        assert_eq!(
            cache_capacity_for(Some(memory(8, 6))),
            MAX_CACHE_CAPACITY_BYTES
        );
        // 4 GiB with 3 GiB free: 2 * 512 MiB = 1 GiB, capped at 512 MiB.
        assert_eq!(
            cache_capacity_for(Some(memory(4, 3))),
            MAX_CACHE_CAPACITY_BYTES
        );
        // Available memory smaller than the doubled budget caps the cache,
        // but it never drops below the decode budget (up to the cap).
        assert_eq!(
            cache_capacity_for(Some(memory(8, 1))),
            MIN_DECODE_BUDGET_BYTES
        );
        // Unknown memory: twice the conservative floor, capped at 512 MiB.
        assert_eq!(cache_capacity_for(None), MAX_CACHE_CAPACITY_BYTES);
        for snapshot in [
            None,
            Some(memory(4, 3)),
            Some(memory(8, 1)),
            Some(memory(16, 4)),
            Some(memory(16, 8)),
            Some(memory(64, 36)),
        ] {
            let budget = decode_budget_for(snapshot);
            let cache = cache_capacity_for(snapshot);
            // The cache holds the largest image whenever the budget fits the
            // cap; on larger-budget machines it holds the cap instead.
            assert!(
                cache >= budget.min(MAX_CACHE_CAPACITY_BYTES),
                "cache {cache} must hold a {budget} image up to the cap"
            );
            assert!(
                cache <= MAX_CACHE_CAPACITY_BYTES,
                "cache {cache} exceeds the 512 MiB cap"
            );
            assert!(cache >= MIN_DECODE_BUDGET_BYTES);
        }
    }

    #[test]
    fn workers_are_limited_by_available_memory_and_default() {
        // Cache reservation (512 MiB cap) is deducted first, then each
        // worker is charged 2 * budget of transient peak memory.
        // 64 GiB / 36 GiB free, 2 GiB budget: (36 - 0.5) / 4 = 8 -> 4 workers.
        assert_eq!(decode_workers_for(Some(memory(64, 36)), 4), 4);
        // 16 GiB / 8 GiB free, 2 GiB budget: (8 - 0.5) / 4 = 1 worker.
        assert_eq!(decode_workers_for(Some(memory(16, 8)), 4), 1);
        // 16 GiB / 4 GiB free, 1 GiB budget: (4 - 0.5) / 2 = 1 worker.
        assert_eq!(decode_workers_for(Some(memory(16, 4)), 4), 1);
        // 8 GiB / 6 GiB free, 1 GiB budget: (6 - 0.5) / 2 = 2 workers.
        assert_eq!(decode_workers_for(Some(memory(8, 6)), 4), 2);
        // 32 GiB / 10 GiB free, 2 GiB budget: (10 - 0.5) / 4 = 2 workers
        // (0.5 cache + 2 x 4 transient = 8.5 GiB <= 10 GiB).
        assert_eq!(decode_workers_for(Some(memory(32, 10)), 4), 2);
        // A two-core default caps the result even when memory allows more.
        assert_eq!(decode_workers_for(Some(memory(64, 36)), 2), 2);
        // Unknown or unreported memory keeps the core-count default.
        assert_eq!(decode_workers_for(None, 4), 4);
        assert_eq!(decode_workers_for(Some(memory(8, 0)), 4), 4);
        // A tiny amount of free memory never drops below one worker.
        assert_eq!(decode_workers_for(Some(memory(8, 1)), 4), 1);
    }

    #[test]
    fn runtime_budgets_are_within_the_documented_bounds() {
        let budget = decode_alloc_budget();
        let cache = cache_capacity_bytes();
        assert!((MIN_DECODE_BUDGET_BYTES..=MAX_DECODE_BUDGET_BYTES).contains(&budget));
        assert!(cache >= budget.min(MAX_CACHE_CAPACITY_BYTES));
        assert!(cache <= MAX_CACHE_CAPACITY_BYTES);
        // Calling again returns the cached values.
        assert_eq!(decode_alloc_budget(), budget);
        assert_eq!(cache_capacity_bytes(), cache);
    }
}
