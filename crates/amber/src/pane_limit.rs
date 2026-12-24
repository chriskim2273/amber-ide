//! Pure rules for a pane's hard memory limit: the default, the swap cap that
//! always goes with it, what a user may ask for, and how strongly jobs are
//! marked to die before the agent. No I/O.

use std::fmt;

use amber_core::state::MemoryConfig;

const MIB: u64 = 1024;
const GIB: u64 = 1024 * MIB;
const MIN_DEFAULT_KB: u64 = 2 * GIB;
/// Smallest limit a user may set. Below this an agent can't even start.
pub const MIN_EXPLICIT_KB: u64 = 512 * MIB;

/// A quarter of RAM, rounded to the nearest GiB, never under 2 GiB.
pub fn default_pane_max_kb(physical_kb: u64) -> u64 {
    let quarter = physical_kb / 4;
    ((quarter + GIB / 2) / GIB * GIB).max(MIN_DEFAULT_KB)
}

/// Swap allowed on top of the limit. Without a cap the kernel swaps instead of
/// killing, and the pane stalls the machine rather than being stopped.
pub fn swap_max_kb(limit_kb: u64) -> u64 {
    limit_kb / 8
}

/// The most a user may give one pane: 75% of RAM, in whole MiB.
pub fn largest_pane_limit_kb(physical_kb: u64) -> u64 {
    (physical_kb / 4).saturating_mul(3) / MIB * MIB
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitError {
    TooSmall { min_kb: u64 },
    TooLarge { max_kb: u64 },
    BelowCurrentUse { current_kb: u64 },
}

impl fmt::Display for LimitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let gib = |kb: u64| kb as f64 / GIB as f64;
        match *self {
            Self::TooSmall { min_kb } => write!(f, "the smallest limit is {:.1} GiB", gib(min_kb)),
            Self::TooLarge { max_kb } => {
                write!(f, "the largest limit on this machine is {:.1} GiB", gib(max_kb))
            }
            Self::BelowCurrentUse { current_kb } => write!(
                f,
                "this pane is using {:.1} GiB now, so a lower limit would kill something",
                gib(current_kb)
            ),
        }
    }
}

impl std::error::Error for LimitError {}

/// Check a limit the user asked for. Lowering it below what the pane already
/// uses is refused, because the kernel would kill a job at once.
pub fn validate_pane_limit_kb(
    requested_kb: u64,
    physical_kb: u64,
    current_kb: u64,
) -> Result<u64, LimitError> {
    let max_kb = largest_pane_limit_kb(physical_kb);
    if requested_kb > max_kb {
        return Err(LimitError::TooLarge { max_kb });
    }
    if requested_kb < MIN_EXPLICIT_KB {
        return Err(LimitError::TooSmall { min_kb: MIN_EXPLICIT_KB });
    }
    if requested_kb < current_kb {
        return Err(LimitError::BelowCurrentUse { current_kb });
    }
    Ok(requested_kb)
}

/// The limit every pane gets unless the user chose one for it. `None` when pane
/// limits are switched off or the machine's memory can't be read.
pub fn configured_pane_max_kb(config: &MemoryConfig, physical_kb: Option<u64>) -> Option<u64> {
    if !config.pane_limit {
        return None;
    }
    let physical_kb = physical_kb?;
    Some(match config.normalized().pane_max_mb {
        Some(mb) => mb.saturating_mul(MIB).min(largest_pane_limit_kb(physical_kb)),
        None => default_pane_max_kb(physical_kb),
    })
}

/// What "Raise limit" offers after a kill: double, up to the largest allowed.
pub fn suggested_limit_kb(limit_kb: u64, physical_kb: u64) -> Option<u64> {
    let raised = limit_kb.saturating_mul(2).min(largest_pane_limit_kb(physical_kb));
    (raised > limit_kb).then_some(raised)
}

/// Kill priority for a job so that Linux picks it before the agent, even when
/// the agent is the largest single process. Kept as small as works, because
/// the same number counts when the whole machine runs out of memory.
pub fn job_oom_score_adj(agent_adj: i32, agent_rss_kb: u64, limit_kb: u64) -> i32 {
    const MIN_MARGIN: u64 = 100;
    const MAX_MARGIN: u64 = 600;
    let margin = agent_rss_kb
        .saturating_mul(1250)
        .checked_div(limit_kb)
        .unwrap_or(MAX_MARGIN)
        .clamp(MIN_MARGIN, MAX_MARGIN);
    (agent_adj + margin as i32).min(1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_limit_is_a_quarter_of_ram_rounded_with_a_floor() {
        assert_eq!(default_pane_max_kb(32_620_692), 8 * GIB);
        assert_eq!(default_pane_max_kb(64 * GIB), 16 * GIB);
        assert_eq!(default_pane_max_kb(4 * GIB), 2 * GIB);
        assert_eq!(swap_max_kb(8 * GIB), GIB);
    }

    #[test]
    fn explicit_limits_are_bounded_and_never_below_current_use() {
        let ram = 32 * GIB;
        assert_eq!(validate_pane_limit_kb(16 * GIB, ram, 3 * GIB).unwrap(), 16 * GIB);
        assert_eq!(validate_pane_limit_kb(24 * GIB, ram, 0).unwrap(), 24 * GIB);
        assert_eq!(
            validate_pane_limit_kb(25 * GIB, ram, 0),
            Err(LimitError::TooLarge { max_kb: 24 * GIB })
        );
        assert_eq!(
            validate_pane_limit_kb(10 * 1024, ram, 0),
            Err(LimitError::TooSmall { min_kb: 512 * 1024 })
        );
        assert_eq!(
            validate_pane_limit_kb(2 * GIB, ram, 3 * GIB),
            Err(LimitError::BelowCurrentUse { current_kb: 3 * GIB })
        );
    }

    #[test]
    fn a_refused_limit_says_why_in_plain_words() {
        assert_eq!(
            LimitError::BelowCurrentUse { current_kb: 3 * GIB }.to_string(),
            "this pane is using 3.0 GiB now, so a lower limit would kill something"
        );
        assert_eq!(
            LimitError::TooLarge { max_kb: 24 * GIB }.to_string(),
            "the largest limit on this machine is 24.0 GiB"
        );
        assert_eq!(
            LimitError::TooSmall { min_kb: 512 * 1024 }.to_string(),
            "the smallest limit is 0.5 GiB"
        );
    }

    #[test]
    fn the_configured_default_can_be_changed_or_switched_off() {
        let auto = MemoryConfig::default();
        assert_eq!(configured_pane_max_kb(&auto, Some(32 * GIB)), Some(8 * GIB));
        assert_eq!(configured_pane_max_kb(&auto, None), None);
        let custom = MemoryConfig { pane_max_mb: Some(4096), ..Default::default() };
        assert_eq!(configured_pane_max_kb(&custom, Some(32 * GIB)), Some(4 * GIB));
        let absurd = MemoryConfig { pane_max_mb: Some(999_999), ..Default::default() };
        assert_eq!(configured_pane_max_kb(&absurd, Some(32 * GIB)), Some(24 * GIB));
        let off = MemoryConfig { pane_limit: false, ..Default::default() };
        assert_eq!(configured_pane_max_kb(&off, Some(32 * GIB)), None);
    }

    #[test]
    fn suggestion_doubles_until_the_ceiling() {
        assert_eq!(suggested_limit_kb(8 * GIB, 32 * GIB), Some(16 * GIB));
        assert_eq!(suggested_limit_kb(16 * GIB, 32 * GIB), Some(24 * GIB));
        assert_eq!(suggested_limit_kb(24 * GIB, 32 * GIB), None);
    }

    #[test]
    fn jobs_always_outrank_the_agent_by_the_smallest_margin_that_works() {
        assert_eq!(job_oom_score_adj(200, 500 * 1024, 8 * GIB), 300);
        assert_eq!(job_oom_score_adj(200, 172 * 1024, 400 * 1024), 737);
        assert_eq!(job_oom_score_adj(200, 7 * GIB, 8 * GIB), 800);
        assert_eq!(job_oom_score_adj(900, 7 * GIB, 8 * GIB), 1000);
        assert_eq!(job_oom_score_adj(200, 500 * 1024, 0), 800);
    }
}
