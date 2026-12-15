//! Memory limits of the containers a job starts, and how many jobs fit on this machine.
//!
//! Without limits mongod sizes its WiredTiger cache and mongot its JVM heap from the host's
//! memory, so a few jobs exhaust it. A run stays within 4 GiB, about what a CI runner has.

/// The limit of one mongod container, in MiB.
pub const MONGOD_MIB: u64 = 512;
/// The limit of one mongot container, in MiB. The JVM takes a quarter of it as heap.
pub const MONGOT_MIB: u64 = 2048;
/// What all jobs together may reach at their limits, in MiB.
const BUDGET_MIB: u64 = 4096;
/// Memory left free for everything else on the machine, in MiB.
const RESERVE_MIB: u64 = 8192;

/// The docker `--memory` value for a limit in MiB.
pub fn docker_limit(mib: u64) -> String {
    format!("{mib}m")
}

/// The machine cannot hold the requested jobs at their memory limits.
#[derive(Debug, thiserror::Error)]
pub enum BudgetError {
    #[error("cannot read /proc/meminfo: {0}")]
    Read(std::io::Error),
    #[error("/proc/meminfo has no MemAvailable line")]
    Parse,
    #[error(
        "{jobs} jobs need up to {need} MiB, more than the budget of {budget} MiB \
         ({BUDGET_MIB} MiB, or what is available above a reserve of {RESERVE_MIB} MiB if less); \
         use --jobs {max} or fewer"
    )]
    TooMany {
        jobs: usize,
        need: u64,
        budget: u64,
        max: u64,
    },
    #[error(
        "one job needs up to {need} MiB, but only {available} MiB is available and \
         {RESERVE_MIB} MiB stays free"
    )]
    NoRoom { need: u64, available: u64 },
}

/// Fails when `jobs` jobs at their limits exceed the budget.
pub fn check_jobs(jobs: usize) -> Result<(), BudgetError> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").map_err(BudgetError::Read)?;
    let available = available_mib(&meminfo).ok_or(BudgetError::Parse)?;
    let per_job = per_job_mib();
    let budget = budget_mib(available);
    let max = budget / per_job;
    if max == 0 {
        return Err(BudgetError::NoRoom {
            need: per_job,
            available,
        });
    }
    let requested = u64::try_from(jobs).unwrap_or(u64::MAX);
    if requested <= max {
        return Ok(());
    }
    Err(BudgetError::TooMany {
        jobs,
        need: requested.saturating_mul(per_job),
        budget,
        max,
    })
}

/// What one job's containers may reach at their limits.
fn per_job_mib() -> u64 {
    let members = u64::try_from(crate::replset::MEMBERS).unwrap_or(u64::MAX);
    members
        .saturating_mul(MONGOD_MIB)
        .saturating_add(MONGOT_MIB)
}

/// What all jobs may use, given the available memory.
fn budget_mib(available: u64) -> u64 {
    BUDGET_MIB.min(available.saturating_sub(RESERVE_MIB))
}

/// `MemAvailable` of `/proc/meminfo`, in MiB.
fn available_mib(meminfo: &str) -> Option<u64> {
    let line = meminfo.lines().find(|l| l.starts_with("MemAvailable:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib / 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_mem_available_in_mib() {
        let meminfo =
            "MemTotal:       32000000 kB\nMemFree:  100 kB\nMemAvailable:   25165824 kB\n";
        assert_eq!(available_mib(meminfo), Some(24576));
    }

    #[rstest::rstest]
    #[case(25_000, BUDGET_MIB)]
    #[case(10_000, 10_000 - RESERVE_MIB)]
    #[case(4_000, 0)]
    fn budget_keeps_the_reserve_free(#[case] available: u64, #[case] budget: u64) {
        assert_eq!(budget_mib(available), budget);
    }

    #[test]
    fn no_mem_available_line_is_none() {
        assert_eq!(available_mib("MemTotal: 1 kB\n"), None);
    }
}
