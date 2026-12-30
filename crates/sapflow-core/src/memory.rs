//! Retained-media memory sizing and Linux cgroup memory-limit checks.
//!
//! `SAPFLOW_MAX_FRAGMENT_BYTES` and `SAPFLOW_MAX_RETAINED_BYTES` together bound
//! encoded HLS and recorder backing, not the whole process. A cap at or above a
//! container's memory limit lets one high-bitrate publisher get the server
//! killed instead of refused. These are pure sizing rules and parsers for Linux
//! cgroup files; the caller reads the files.

use std::fmt;

/// Largest share of the memory limit the fragment cap may take, as a
/// fraction. The rest covers the process itself, parser and socket buffers,
/// and allocator overhead. A heuristic, not a measured bound.
pub const FRAGMENT_SHARE: (u64, u64) = (3, 4);

/// Default live encoded fragment budget when no smaller cgroup memory limit
/// requires a reduction (512 MiB).
pub const DEFAULT_FRAGMENT_BYTES: u64 = 512 * 1024 * 1024;

/// Default post-window retention pool budget (RFC 8216bis 6.2.2) when no
/// smaller cgroup memory limit requires a reduction (128 MiB).
pub const DEFAULT_RETAINED_BYTES: u64 = 128 * 1024 * 1024;

/// Most that the sample tables of all unfinished recordings may take together
/// when no cgroup memory limit asks for less (256 MiB).
pub const DEFAULT_RECORDING_INDEX_BYTES: u64 = 256 * 1024 * 1024;

/// The sample tables' share of the memory limit, as its divisor. A finished
/// index is as long again as its tables while it is made, so together they take
/// about an eighth at most, beside the fragments' three quarters.
const RECORDING_INDEX_SHARE: u64 = 16;

/// The largest fragment cap that fits `limit` bytes of memory.
pub fn max_fragment_bytes(limit: u64) -> u64 {
    limit / FRAGMENT_SHARE.1 * FRAGMENT_SHARE.0
}

/// Whether a `cap`-byte fragment cap leaves too little of `limit`.
pub fn fragment_cap_exceeds(cap: u64, limit: u64) -> bool {
    cap > max_fragment_bytes(limit)
}

/// How a resolved memory budget value was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetSource {
    /// Unset, keeping the standard default without cgroup reduction.
    Default,
    /// Unset, conservatively reduced from the standard default to fit the
    /// cgroup memory share.
    CgroupReduced,
    /// Explicitly configured and honoured unchanged.
    Explicit,
}

impl BudgetSource {
    /// Stable lowercase label for logs and diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::CgroupReduced => "cgroup-reduced",
            Self::Explicit => "explicit",
        }
    }
}

impl fmt::Display for BudgetSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Resolved live fragment and post-window retention memory budgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryBudgets {
    /// Resolved live fragment budget (`SAPFLOW_MAX_FRAGMENT_BYTES`), in bytes.
    pub fragment_bytes: u64,
    /// How `fragment_bytes` was chosen.
    pub fragment_source: BudgetSource,
    /// Resolved post-window retention budget (`SAPFLOW_MAX_RETAINED_BYTES`),
    /// in bytes.
    pub retained_bytes: u64,
    /// How `retained_bytes` was chosen.
    pub retained_source: BudgetSource,
    /// Effective cgroup memory limit considered during resolution, if any.
    pub memory_limit: Option<u64>,
    /// Three-quarters share of `memory_limit`, if a cgroup limit was present.
    pub safe_max_bytes: Option<u64>,
}

impl MemoryBudgets {
    /// Combined live fragment and post-window retention budgets, saturating on
    /// overflow.
    pub fn total_bytes(self) -> u64 {
        self.fragment_bytes.saturating_add(self.retained_bytes)
    }

    /// What the sample tables of all unfinished recordings may take together.
    pub fn recording_index_bytes(self) -> u64 {
        self.memory_limit
            .map_or(DEFAULT_RECORDING_INDEX_BYTES, |limit| {
                (limit / RECORDING_INDEX_SHARE).min(DEFAULT_RECORDING_INDEX_BYTES)
            })
    }

    /// Whether either unset default was reduced to fit the cgroup memory limit.
    pub fn was_reduced(self) -> bool {
        self.fragment_source == BudgetSource::CgroupReduced
            || self.retained_source == BudgetSource::CgroupReduced
    }

    /// Whether the resolved combined budgets exceed three quarters of the
    /// effective cgroup memory limit.
    pub fn exceeds_safe_share(self) -> bool {
        self.memory_limit
            .is_some_and(|limit| fragment_cap_exceeds(self.total_bytes(), limit))
    }

    /// Re-resolves these budgets against a new cgroup memory limit, keeping
    /// explicit settings unchanged and re-evaluating unset defaults from
    /// [`DEFAULT_FRAGMENT_BYTES`] and [`DEFAULT_RETAINED_BYTES`].
    pub fn with_memory_limit(self, memory_limit: Option<u64>) -> Self {
        let explicit_fragment =
            (self.fragment_source == BudgetSource::Explicit).then_some(self.fragment_bytes);
        let explicit_retained =
            (self.retained_source == BudgetSource::Explicit).then_some(self.retained_bytes);
        resolve_budgets(explicit_fragment, explicit_retained, memory_limit)
    }
}

/// Resolves live fragment and post-window retention budgets against an
/// optional cgroup memory limit.
///
/// Explicit settings are always honoured unchanged. Unset defaults start at
/// [`DEFAULT_FRAGMENT_BYTES`] (512 MiB) and [`DEFAULT_RETAINED_BYTES`]
/// (128 MiB) and are reduced only when a cgroup memory limit's three-quarters
/// share ([`max_fragment_bytes`]) is smaller than the combined budgets:
///
/// - When neither setting is explicit and the combined defaults exceed the
///   safe share, both are scaled down in their 4:1 default ratio so their sum
///   fits within the safe share, keeping each pool at least 1 byte.
/// - When one setting is explicit and the other is unset, the explicit value
///   is kept and the unset default is reduced only as far as needed to fit the
///   remaining room within the safe share, keeping at least 1 byte.
///
/// If explicit settings (or a safe share below 2 bytes) still leave the
/// combined total above [`max_fragment_bytes`],
/// [`MemoryBudgets::exceeds_safe_share`] returns `true` so the server warns at
/// startup.
pub fn resolve_budgets(
    explicit_fragment: Option<u64>,
    explicit_retained: Option<u64>,
    memory_limit: Option<u64>,
) -> MemoryBudgets {
    let safe_max_bytes = memory_limit.map(max_fragment_bytes);
    let (fragment_bytes, fragment_source, retained_bytes, retained_source) =
        match (explicit_fragment, explicit_retained, safe_max_bytes) {
            (Some(fragment), Some(retained), _) => (
                fragment,
                BudgetSource::Explicit,
                retained,
                BudgetSource::Explicit,
            ),
            (Some(fragment), None, Some(share))
                if fragment.saturating_add(DEFAULT_RETAINED_BYTES) > share =>
            {
                let retained = share
                    .saturating_sub(fragment)
                    .clamp(1, DEFAULT_RETAINED_BYTES);
                let retained_source = if retained < DEFAULT_RETAINED_BYTES {
                    BudgetSource::CgroupReduced
                } else {
                    BudgetSource::Default
                };
                (fragment, BudgetSource::Explicit, retained, retained_source)
            }
            (Some(fragment), None, _) => (
                fragment,
                BudgetSource::Explicit,
                DEFAULT_RETAINED_BYTES,
                BudgetSource::Default,
            ),
            (None, Some(retained), Some(share))
                if DEFAULT_FRAGMENT_BYTES.saturating_add(retained) > share =>
            {
                let fragment = share
                    .saturating_sub(retained)
                    .clamp(1, DEFAULT_FRAGMENT_BYTES);
                let fragment_source = if fragment < DEFAULT_FRAGMENT_BYTES {
                    BudgetSource::CgroupReduced
                } else {
                    BudgetSource::Default
                };
                (fragment, fragment_source, retained, BudgetSource::Explicit)
            }
            (None, Some(retained), _) => (
                DEFAULT_FRAGMENT_BYTES,
                BudgetSource::Default,
                retained,
                BudgetSource::Explicit,
            ),
            (None, None, Some(share))
                if DEFAULT_FRAGMENT_BYTES.saturating_add(DEFAULT_RETAINED_BYTES) > share =>
            {
                let (fragment, retained) = split_default_share(share);
                let fragment_source = if fragment < DEFAULT_FRAGMENT_BYTES {
                    BudgetSource::CgroupReduced
                } else {
                    BudgetSource::Default
                };
                let retained_source = if retained < DEFAULT_RETAINED_BYTES {
                    BudgetSource::CgroupReduced
                } else {
                    BudgetSource::Default
                };
                (fragment, fragment_source, retained, retained_source)
            }
            (None, None, _) => (
                DEFAULT_FRAGMENT_BYTES,
                BudgetSource::Default,
                DEFAULT_RETAINED_BYTES,
                BudgetSource::Default,
            ),
        };

    MemoryBudgets {
        fragment_bytes,
        fragment_source,
        retained_bytes,
        retained_source,
        memory_limit,
        safe_max_bytes,
    }
}

/// Splits `share` bytes between the live fragment budget and the post-window
/// retention pool in their 4:1 default ratio, keeping each pool at least 1 byte
/// and never exceeding either standard default.
fn split_default_share(share: u64) -> (u64, u64) {
    let default_total = u128::from(DEFAULT_FRAGMENT_BYTES) + u128::from(DEFAULT_RETAINED_BYTES);
    let retained =
        ((u128::from(share) * u128::from(DEFAULT_RETAINED_BYTES)) / default_total) as u64;
    let retained = retained.clamp(1, DEFAULT_RETAINED_BYTES);
    let fragment = share
        .saturating_sub(retained)
        .clamp(1, DEFAULT_FRAGMENT_BYTES);
    (fragment, retained)
}

/// Parses a cgroup v2 `memory.max` or v1 `memory.limit_in_bytes` value.
/// `max` and v1's near-`i64::MAX` "unlimited" value mean no limit.
pub fn parse_limit(contents: &str) -> Option<u64> {
    let value = contents.trim().parse::<u64>().ok()?;
    (value > 0 && value < 1 << 62).then_some(value)
}

/// Limit files to check, relative to `/sys/fs/cgroup`, from the process's own
/// cgroup up to the root, given `/proc/self/cgroup`. The effective limit is
/// the lowest of those that exist. Paths with `..` are ignored.
pub fn limit_files(proc_self_cgroup: &str) -> Vec<String> {
    let mut files = Vec::new();
    for line in proc_self_cgroup.lines() {
        let mut fields = line.splitn(3, ':');
        let (Some(_), Some(controllers), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let (prefix, file) = if controllers.is_empty() {
            ("", "memory.max")
        } else if controllers.split(',').any(|c| c == "memory") {
            ("/memory", "memory.limit_in_bytes")
        } else {
            continue;
        };
        if !path.starts_with('/') || path.split('/').any(|part| part == "..") {
            continue;
        }
        let mut dir = path.trim_end_matches('/');
        loop {
            files.push(format!("{prefix}{dir}/{file}"));
            match dir.rfind('/') {
                Some(at) => dir = &dir[..at],
                None => break,
            }
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn default_cap_on_a_small_container_is_flagged_but_a_reduced_one_is_not() {
        // The soak that was OOM-killed: 512 MiB default cap, 384 MiB limit.
        assert!(fragment_cap_exceeds(512 * MIB, 384 * MIB));
        assert!(fragment_cap_exceeds(384 * MIB, 384 * MIB));
        assert!(!fragment_cap_exceeds(256 * MIB, 384 * MIB));
        assert_eq!(max_fragment_bytes(384 * MIB), 288 * MIB);
        assert!(!fragment_cap_exceeds(512 * MIB, 4096 * MIB));
    }

    #[test]
    fn limit_values_parse_bytes_and_treat_max_or_v1_unlimited_as_none() {
        assert_eq!(parse_limit("402653184\n"), Some(384 * MIB));
        assert_eq!(parse_limit("max\n"), None);
        assert_eq!(parse_limit("9223372036854771712\n"), None);
        assert_eq!(parse_limit("0"), None);
        assert_eq!(parse_limit(""), None);
        assert_eq!(parse_limit("-1"), None);
    }

    #[test]
    fn limit_files_walk_from_the_own_cgroup_to_the_root() {
        // A container with its own cgroup namespace sees itself at the root.
        assert_eq!(limit_files("0::/\n"), vec!["/memory.max"]);
        assert_eq!(
            limit_files("0::/system.slice/sapflow.service\n"),
            vec![
                "/system.slice/sapflow.service/memory.max",
                "/system.slice/memory.max",
                "/memory.max",
            ]
        );
        assert_eq!(
            limit_files("12:cpu,cpuacct:/x\n4:memory:/docker/abc\n"),
            vec![
                "/memory/docker/abc/memory.limit_in_bytes",
                "/memory/docker/memory.limit_in_bytes",
                "/memory/memory.limit_in_bytes",
            ]
        );
        assert!(limit_files("0::/../etc\n4:cpu:/x\nnonsense\n").is_empty());
        assert!(limit_files("").is_empty());
    }

    #[test]
    fn defaults_stay_unchanged_without_a_tight_cgroup_limit() {
        for limit in [None, Some(894_784_856), Some(1024 * MIB), Some(4096 * MIB)] {
            let budgets = resolve_budgets(None, None, limit);
            assert_eq!(budgets.fragment_bytes, DEFAULT_FRAGMENT_BYTES);
            assert_eq!(budgets.retained_bytes, DEFAULT_RETAINED_BYTES);
            assert_eq!(budgets.fragment_source, BudgetSource::Default);
            assert_eq!(budgets.retained_source, BudgetSource::Default);
            assert_eq!(budgets.memory_limit, limit);
            assert_eq!(budgets.safe_max_bytes, limit.map(max_fragment_bytes));
            assert_eq!(budgets.total_bytes(), 640 * MIB);
            assert!(!budgets.was_reduced());
            assert!(!budgets.exceeds_safe_share());
        }
    }

    #[test]
    fn recording_tables_take_a_sixteenth_of_a_memory_limit() {
        const MIB: u64 = 1024 * 1024;
        for (limit, tables) in [
            (None, 256 * MIB),
            (Some(384 * MIB), 24 * MIB),
            (Some(1024 * MIB), 64 * MIB),
            (Some(64 * 1024 * MIB), 256 * MIB),
        ] {
            let budgets = resolve_budgets(None, None, limit);
            assert_eq!(budgets.recording_index_bytes(), tables, "{limit:?}");
            if let Some(limit) = limit {
                // The finished indexes are as long again as their tables.
                assert!(budgets.total_bytes() + 2 * tables <= limit / 8 * 7);
            }
        }
    }

    #[test]
    fn tight_cgroup_limit_reduces_combined_defaults_to_fit_three_quarters_share() {
        // 384 MiB container -> 288 MiB three-quarters share.
        let small = resolve_budgets(None, None, Some(384 * MIB));
        assert_eq!(small.safe_max_bytes, Some(288 * MIB));
        assert_eq!(small.fragment_bytes, 241_591_911);
        assert_eq!(small.retained_bytes, 60_397_977);
        assert_eq!(small.total_bytes(), 288 * MIB);
        assert_eq!(small.fragment_source, BudgetSource::CgroupReduced);
        assert_eq!(small.retained_source, BudgetSource::CgroupReduced);
        assert!(small.was_reduced());
        assert!(!small.exceeds_safe_share());

        // 640 MiB container -> 480 MiB share -> exact 4:1 split (384 MiB + 96 MiB).
        let exact = resolve_budgets(None, None, Some(640 * MIB));
        assert_eq!(exact.fragment_bytes, 384 * MIB);
        assert_eq!(exact.retained_bytes, 96 * MIB);
        assert_eq!(exact.total_bytes(), 480 * MIB);
        assert_eq!(exact.fragment_source, BudgetSource::CgroupReduced);
        assert_eq!(exact.retained_source, BudgetSource::CgroupReduced);
        assert!(exact.was_reduced());
        assert!(!exact.exceeds_safe_share());

        // One byte below the 640 MiB combined default threshold reduces only what is needed.
        let edge = resolve_budgets(None, None, Some(894_784_852));
        assert_eq!(edge.safe_max_bytes, Some(640 * MIB - 1));
        assert_eq!(edge.fragment_bytes, DEFAULT_FRAGMENT_BYTES);
        assert_eq!(edge.retained_bytes, DEFAULT_RETAINED_BYTES - 1);
        assert_eq!(edge.fragment_source, BudgetSource::Default);
        assert_eq!(edge.retained_source, BudgetSource::CgroupReduced);
        assert_eq!(edge.total_bytes(), 640 * MIB - 1);
        assert!(edge.was_reduced());
        assert!(!edge.exceeds_safe_share());
    }

    #[test]
    fn explicit_live_setting_is_honoured_and_only_unset_retention_is_reduced() {
        // Fits alongside default 128 MiB retention inside 288 MiB share -> no reduction.
        let fits = resolve_budgets(Some(100 * MIB), None, Some(384 * MIB));
        assert_eq!(fits.fragment_bytes, 100 * MIB);
        assert_eq!(fits.fragment_source, BudgetSource::Explicit);
        assert_eq!(fits.retained_bytes, DEFAULT_RETAINED_BYTES);
        assert_eq!(fits.retained_source, BudgetSource::Default);
        assert!(!fits.was_reduced());
        assert!(!fits.exceeds_safe_share());

        // 256 MiB explicit live on 384 MiB container -> retention trims to remaining 32 MiB.
        let trimmed = resolve_budgets(Some(256 * MIB), None, Some(384 * MIB));
        assert_eq!(trimmed.fragment_bytes, 256 * MIB);
        assert_eq!(trimmed.fragment_source, BudgetSource::Explicit);
        assert_eq!(trimmed.retained_bytes, 32 * MIB);
        assert_eq!(trimmed.retained_source, BudgetSource::CgroupReduced);
        assert_eq!(trimmed.total_bytes(), 288 * MIB);
        assert!(trimmed.was_reduced());
        assert!(!trimmed.exceeds_safe_share());

        // Explicit live equal to or above the safe share is still honoured and flagged unsafe.
        for live in [288 * MIB, DEFAULT_FRAGMENT_BYTES] {
            let unsafe_cfg = resolve_budgets(Some(live), None, Some(384 * MIB));
            assert_eq!(unsafe_cfg.fragment_bytes, live);
            assert_eq!(unsafe_cfg.fragment_source, BudgetSource::Explicit);
            assert_eq!(unsafe_cfg.retained_bytes, 1);
            assert_eq!(unsafe_cfg.retained_source, BudgetSource::CgroupReduced);
            assert!(unsafe_cfg.was_reduced());
            assert!(unsafe_cfg.exceeds_safe_share());
        }
    }

    #[test]
    fn explicit_retention_setting_is_honoured_and_only_unset_live_is_reduced() {
        // Explicit retention on large container keeps default 512 MiB live.
        let fits = resolve_budgets(None, Some(64 * MIB), Some(1024 * MIB));
        assert_eq!(fits.fragment_bytes, DEFAULT_FRAGMENT_BYTES);
        assert_eq!(fits.fragment_source, BudgetSource::Default);
        assert_eq!(fits.retained_bytes, 64 * MIB);
        assert_eq!(fits.retained_source, BudgetSource::Explicit);
        assert!(!fits.was_reduced());
        assert!(!fits.exceeds_safe_share());

        // Explicit 32 MiB retention on 384 MiB container trims live default to 256 MiB.
        let trimmed = resolve_budgets(None, Some(32 * MIB), Some(384 * MIB));
        assert_eq!(trimmed.fragment_bytes, 256 * MIB);
        assert_eq!(trimmed.fragment_source, BudgetSource::CgroupReduced);
        assert_eq!(trimmed.retained_bytes, 32 * MIB);
        assert_eq!(trimmed.retained_source, BudgetSource::Explicit);
        assert_eq!(trimmed.total_bytes(), 288 * MIB);
        assert!(trimmed.was_reduced());
        assert!(!trimmed.exceeds_safe_share());

        // Explicit 128 MiB retention (equal to default) is still honoured unchanged.
        let explicit_default = resolve_budgets(None, Some(DEFAULT_RETAINED_BYTES), Some(384 * MIB));
        assert_eq!(explicit_default.fragment_bytes, 160 * MIB);
        assert_eq!(
            explicit_default.fragment_source,
            BudgetSource::CgroupReduced
        );
        assert_eq!(explicit_default.retained_bytes, DEFAULT_RETAINED_BYTES);
        assert_eq!(explicit_default.retained_source, BudgetSource::Explicit);
        assert!(!explicit_default.exceeds_safe_share());

        // Explicit retention above safe share keeps 1-byte floor for unset live and warns.
        let unsafe_cfg = resolve_budgets(None, Some(300 * MIB), Some(384 * MIB));
        assert_eq!(unsafe_cfg.fragment_bytes, 1);
        assert_eq!(unsafe_cfg.fragment_source, BudgetSource::CgroupReduced);
        assert_eq!(unsafe_cfg.retained_bytes, 300 * MIB);
        assert_eq!(unsafe_cfg.retained_source, BudgetSource::Explicit);
        assert!(unsafe_cfg.exceeds_safe_share());
    }

    #[test]
    fn both_explicit_settings_are_never_altered_and_flag_unsafe_overflow_safely() {
        let safe = resolve_budgets(Some(200 * MIB), Some(64 * MIB), Some(384 * MIB));
        assert_eq!(safe.fragment_bytes, 200 * MIB);
        assert_eq!(safe.retained_bytes, 64 * MIB);
        assert_eq!(safe.fragment_source, BudgetSource::Explicit);
        assert_eq!(safe.retained_source, BudgetSource::Explicit);
        assert!(!safe.was_reduced());
        assert!(!safe.exceeds_safe_share());

        let unsafe_cfg = resolve_budgets(Some(256 * MIB), Some(128 * MIB), Some(384 * MIB));
        assert_eq!(unsafe_cfg.fragment_bytes, 256 * MIB);
        assert_eq!(unsafe_cfg.retained_bytes, 128 * MIB);
        assert_eq!(unsafe_cfg.fragment_source, BudgetSource::Explicit);
        assert_eq!(unsafe_cfg.retained_source, BudgetSource::Explicit);
        assert!(!unsafe_cfg.was_reduced());
        assert!(unsafe_cfg.exceeds_safe_share());

        let saturated = resolve_budgets(Some(u64::MAX), Some(u64::MAX), Some(u64::MAX));
        assert_eq!(saturated.total_bytes(), u64::MAX);
        assert!(saturated.exceeds_safe_share());

        let saturated_one = resolve_budgets(Some(u64::MAX), None, Some(384 * MIB));
        assert_eq!(saturated_one.fragment_bytes, u64::MAX);
        assert_eq!(saturated_one.retained_bytes, 1);
        assert!(saturated_one.exceeds_safe_share());
    }

    #[test]
    fn tiny_cgroup_limits_keep_positive_pools_and_report_when_they_cannot_fit() {
        let eight = resolve_budgets(None, None, Some(8));
        assert_eq!(eight.safe_max_bytes, Some(6));
        assert_eq!((eight.fragment_bytes, eight.retained_bytes), (5, 1));
        assert!(!eight.exceeds_safe_share());

        let four = resolve_budgets(None, None, Some(4));
        assert_eq!(four.safe_max_bytes, Some(3));
        assert_eq!((four.fragment_bytes, four.retained_bytes), (2, 1));
        assert!(!four.exceeds_safe_share());

        for tiny in [0, 3] {
            let budgets = resolve_budgets(None, None, Some(tiny));
            assert_eq!((budgets.fragment_bytes, budgets.retained_bytes), (1, 1));
            assert!(budgets.was_reduced());
            assert!(budgets.exceeds_safe_share());
        }
    }

    #[test]
    fn re_resolution_preserves_explicit_origin_and_source_labels_are_stable() {
        let default_then_small =
            resolve_budgets(None, None, None).with_memory_limit(Some(640 * MIB));
        assert_eq!(
            (
                default_then_small.fragment_bytes,
                default_then_small.retained_bytes
            ),
            (384 * MIB, 96 * MIB)
        );
        let back_to_large = default_then_small.with_memory_limit(Some(1024 * MIB));
        assert_eq!(back_to_large.fragment_bytes, DEFAULT_FRAGMENT_BYTES);
        assert_eq!(back_to_large.retained_bytes, DEFAULT_RETAINED_BYTES);
        assert_eq!(back_to_large.fragment_source, BudgetSource::Default);
        assert_eq!(back_to_large.retained_source, BudgetSource::Default);

        // Explicit setting equal to the default stays explicit across re-resolution.
        let explicit_default = resolve_budgets(Some(DEFAULT_FRAGMENT_BYTES), None, None)
            .with_memory_limit(Some(384 * MIB));
        assert_eq!(explicit_default.fragment_bytes, DEFAULT_FRAGMENT_BYTES);
        assert_eq!(explicit_default.fragment_source, BudgetSource::Explicit);
        assert_eq!(explicit_default.retained_bytes, 1);
        assert_eq!(
            explicit_default.retained_source,
            BudgetSource::CgroupReduced
        );
        assert!(explicit_default.exceeds_safe_share());

        assert_eq!(BudgetSource::Default.to_string(), "default");
        assert_eq!(BudgetSource::CgroupReduced.to_string(), "cgroup-reduced");
        assert_eq!(BudgetSource::Explicit.to_string(), "explicit");
    }
}
