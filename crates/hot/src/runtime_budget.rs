use crate::val::Val;
use std::num::NonZeroUsize;

/// Default cap on the auto-derived Postgres pool size when `db.max-connections`
/// is unset or `"auto"`. Prevents large hosts from deriving connection counts
/// that exhaust the database's connection limit.
const DEFAULT_DB_MAX_CONNECTIONS: usize = 50;

/// Default extra Postgres connections added on top of derived execution
/// concurrency when `db.max-connections` is `"auto"`.
pub const DEFAULT_POSTGRES_RESERVED_CONNECTIONS: usize = 4;

/// Default minimum warm connections kept open per Postgres pool when no
/// explicit `db.min-connections` is configured. Keeps a small baseline warm to
/// avoid cold TCP/TLS/auth latency on traffic bursts without inflating
/// fleet-wide idle connection counts.
pub const DEFAULT_POSTGRES_MIN_CONNECTIONS: u32 = 2;

/// Runs a worker holds for each run it executes when `worker.vm-concurrency` is
/// `auto`. A run that waits on a task or a remote service gives its execution
/// slot up, and another held run can only take the slot if there is one.
const AUTO_RUNS_PER_SLOT: usize = 8;

/// The most runs `auto` holds. Each has a thread of Tokio's blocking pool (512
/// by default), which DNS lookups and file I/O need too.
const MAX_AUTO_HELD_RUNS: usize = 256;

/// Process memory (MB) held back from the task-worker budget for the runtime
/// itself before dividing the rest between code VMs and containers.
const TASK_PROCESS_RESERVE_MB: u64 = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedConcurrency {
    pub requested: usize,
    /// Runs held at once, whether they execute or wait.
    pub resolved: usize,
    /// How many of them execute at once (see [`crate::run_slots`]).
    pub slots: usize,
    pub cpu_limit: usize,
    pub memory_limit: Option<usize>,
    pub memory_limit_mb: Option<u64>,
    pub explicit: bool,
    pub shared_process: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedContainerConcurrency {
    pub requested: usize,
    pub resolved: usize,
    pub memory_limit: usize,
    pub disk_limit: usize,
    pub memory_budget_mb: u64,
    pub disk_budget_mb: u64,
    pub explicit: bool,
    pub recovery_reserved_slots: usize,
    pub backend: String,
}

/// How many event runs a worker holds and executes.
///
/// `auto` executes `requested` runs at once, within the CPU count, and holds
/// [`AUTO_RUNS_PER_SLOT`] for each. A number is how many runs to hold, of which
/// one per CPU executes. A visible container memory limit bounds both.
pub fn derive_worker_vm_concurrency(conf: &Val, requested: usize) -> DerivedConcurrency {
    let shared_process = conf.get_bool_or_default("worker.shared-process", false);
    resolve_worker_vm_concurrency(
        conf,
        requested,
        effective_cpu_parallelism(shared_process),
        detected_memory_limit_mb(),
        total_memory_mb(),
    )
}

fn resolve_worker_vm_concurrency(
    conf: &Val,
    requested: usize,
    cpu_limit: usize,
    container_memory_mb: Option<u64>,
    total_memory_mb: Option<u64>,
) -> DerivedConcurrency {
    let shared_process = conf.get_bool_or_default("worker.shared-process", false);
    let cpu_limit = cpu_limit.max(1);
    let vm_memory_mb = conf.get_int_or_default("worker.vm-memory-mb", 256).max(1) as u64;
    let reserved_memory_mb = conf
        .get_int_or_default("worker.reserved-memory-mb", 512)
        .max(0) as u64;
    let runs_in = |memory_mb: u64| {
        (memory_mb.saturating_sub(reserved_memory_mb) / vm_memory_mb).max(1) as usize
    };
    let container_limit = container_memory_mb.map(runs_in);

    if let Some(explicit) = configured_usize(conf, "worker.vm-concurrency") {
        let resolved = container_limit.map_or(explicit, |limit| explicit.min(limit));
        return DerivedConcurrency {
            requested: explicit,
            resolved,
            slots: cpu_limit.min(resolved),
            cpu_limit,
            memory_limit: container_limit,
            memory_limit_mb: container_memory_mb,
            explicit: true,
            shared_process,
        };
    }

    let requested = requested.max(1);
    let mut slots = requested.min(cpu_limit);
    if let Some(limit) = container_limit {
        slots = slots.min(limit);
    }
    // Some platforms set the limit on a cgroup the container can't read, so
    // the machine's memory also bounds what `auto` holds. It is a backstop,
    // too generous where containers share a machine and too uncertain to lower
    // the runs that execute, or a number somebody chose.
    let memory_limit_mb = [container_memory_mb, total_memory_mb]
        .into_iter()
        .flatten()
        .min();
    let memory_limit = memory_limit_mb.map(runs_in);
    let mut held = slots
        .saturating_mul(AUTO_RUNS_PER_SLOT)
        .min(MAX_AUTO_HELD_RUNS)
        .min(auto_held_runs_per_pool(conf));
    if let Some(limit) = memory_limit {
        held = held.min(limit);
    }

    DerivedConcurrency {
        requested,
        resolved: held.max(slots),
        slots,
        cpu_limit,
        memory_limit,
        memory_limit_mb,
        explicit: false,
        shared_process,
    }
}

/// The runs a database pool has a connection for, beside the reserved ones:
/// the configured pool, or the largest one `auto` derives. Runs that each hold
/// a connection and need another one can't then block each other.
fn auto_held_runs_per_pool(conf: &Val) -> usize {
    configured_pool_connections(conf)
        .unwrap_or(DEFAULT_DB_MAX_CONNECTIONS)
        .saturating_sub(reserved_pool_connections(conf))
}

pub fn derive_task_code_concurrency(conf: &Val, requested: usize) -> DerivedConcurrency {
    let requested = requested.max(1);
    let shared_process = conf.get_bool_or_default("worker.shared-process", false);
    let cpu_limit = effective_cpu_parallelism(shared_process).max(1);
    let vm_memory_mb = conf
        .get_int_or_default("task.code-vm-memory-mb", 256)
        .max(1) as u64;
    let ceiling_mb = task_memory_ceiling_mb(conf);
    let usable_mb = task_usable_memory_mb(conf, ceiling_mb);
    // Code VMs and containers draw from disjoint shares of usable memory so the
    // two budgets never double-count the same RAM.
    let code_share_mb = usable_mb.saturating_mul(code_memory_percent(conf)) / 100;
    let memory_limit_mb = Some(ceiling_mb);
    let memory_limit = Some(code_share_mb.checked_div(vm_memory_mb).unwrap_or(1).max(1) as usize);

    // Match `derive_worker_vm_concurrency`: an explicit `task.code-max-concurrent`
    // allows I/O-bound workloads to exceed `cpu_limit` (bounded by memory), while
    // `RunSlots` continues to cap active CPU execution at `cpu_limit`.
    if let Some(explicit) = configured_usize(conf, "task.code-max-concurrent") {
        let mut resolved = explicit;
        if let Some(memory_limit) = memory_limit {
            resolved = resolved.min(memory_limit);
        }
        return DerivedConcurrency {
            requested: explicit,
            resolved: resolved.max(1),
            slots: cpu_limit.min(resolved.max(1)),
            cpu_limit,
            memory_limit,
            memory_limit_mb,
            explicit: true,
            shared_process,
        };
    }

    let mut resolved = requested.min(cpu_limit);
    if let Some(memory_limit) = memory_limit {
        resolved = resolved.min(memory_limit);
    }

    DerivedConcurrency {
        requested,
        resolved: resolved.max(1),
        slots: resolved.max(1),
        cpu_limit,
        memory_limit,
        memory_limit_mb,
        explicit: false,
        shared_process,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn derive_task_container_concurrency(
    conf: &Val,
    legacy_requested: usize,
    worker_memory_mb: u64,
    worker_disk_mb: u64,
    default_container_memory_mb: u64,
    default_container_disk_mb: u64,
    default_container_tmp_mb: u64,
    backend: impl Into<String>,
) -> DerivedContainerConcurrency {
    let explicit = configured_usize(conf, "task.container-max-concurrent");
    let requested = explicit.unwrap_or(legacy_requested.max(1)).max(1);
    let recovery_reserved_slots = conf
        .get_int_or_default("task.recovery-reserved-slots", 1)
        .max(0) as usize;
    let reserved_disk_mb = conf
        .get_int_or_default("task.container-reserved-disk-mb", 10_240)
        .max(0) as u64
        * recovery_reserved_slots.max(1) as u64;

    let detected_memory_mb = detected_memory_limit_mb();
    let memory_ceiling_mb = detected_memory_mb
        .map(|limit| limit.min(worker_memory_mb.max(1)))
        .unwrap_or_else(|| worker_memory_mb.max(1));
    let usable_mb = task_usable_memory_mb(conf, memory_ceiling_mb);
    // Containers take the complement of the code-VM memory share so the two
    // resource classes do not over-commit the same RAM.
    let container_percent = 100u64.saturating_sub(code_memory_percent(conf));
    let memory_budget_mb = (usable_mb.saturating_mul(container_percent) / 100).max(1);
    let disk_budget_mb = worker_disk_mb
        .max(1)
        .saturating_sub(reserved_disk_mb)
        .max(1);
    let per_container_memory_mb = default_container_memory_mb
        .saturating_add(default_container_tmp_mb)
        .max(1);
    let per_container_disk_mb = default_container_disk_mb.max(1);
    let memory_limit = memory_budget_mb
        .checked_div(per_container_memory_mb)
        .unwrap_or(1)
        .max(1) as usize;
    let disk_limit = disk_budget_mb
        .checked_div(per_container_disk_mb)
        .unwrap_or(1)
        .max(1) as usize;
    let resolved = requested.min(memory_limit).min(disk_limit).max(1);

    DerivedContainerConcurrency {
        requested,
        resolved,
        memory_limit,
        disk_limit,
        memory_budget_mb,
        disk_budget_mb,
        explicit: explicit.is_some(),
        recovery_reserved_slots,
        backend: backend.into(),
    }
}

/// Size the Postgres connection pool (`max_connections`).
///
/// Checks `db.max-connections` (full config) first, then `max-connections`
/// (resolved `db` section, as passed by `hot_api` and `hot_app`).
///
/// - When explicitly set to a positive integer, that value sets the pool size
///   directly (subject to the scheduler singleton 2-connection floor), letting
///   API, App, scheduler, and worker processes raise or lower their pool size
///   independently.
/// - When unset or `"auto"`, derives from local worker/task execution
///   concurrency plus `db.reserved-connections` (default 4), clamped to
///   `10..=DEFAULT_DB_MAX_CONNECTIONS` (50).
pub fn derive_postgres_pool_connections(conf: &Val) -> u32 {
    let explicit_floor = if conf.get_bool_or_default("scheduler.singleton", false)
        && conf.get("scheduler").is_some()
    {
        // The scheduler holds one Postgres connection for the lifetime of
        // its session-level advisory lock. Keep at least one other
        // connection available for normal scheduler DB work.
        2
    } else {
        1
    };

    if let Some(explicit) = configured_pool_connections(conf) {
        return explicit.max(explicit_floor).min(u32::MAX as usize) as u32;
    }

    let worker_budget = configured_usize(conf, "worker.threads")
        .or_else(|| configured_usize(conf, "worker.vm-concurrency"))
        .map(|requested| derive_worker_vm_concurrency(conf, requested).resolved)
        .unwrap_or(0);
    let task_code_budget = if conf.get("task").is_some() {
        let requested = conf
            .get_int_or_default("task.code-max-concurrent", 500)
            .max(1) as usize;
        derive_task_code_concurrency(conf, requested).resolved
    } else {
        0
    };
    let reserved = reserved_pool_connections(conf);
    let capacity_budget = worker_budget.max(task_code_budget);
    let derived = capacity_budget
        .saturating_add(reserved)
        .clamp(10, DEFAULT_DB_MAX_CONNECTIONS);

    derived.min(u32::MAX as usize) as u32
}

/// The pool size somebody configured, from the full config or the resolved `db`
/// section.
fn configured_pool_connections(conf: &Val) -> Option<usize> {
    configured_usize(conf, "db.max-connections")
        .or_else(|| configured_usize(conf, "max-connections"))
}

/// Connections a pool keeps for work beside the runs.
fn reserved_pool_connections(conf: &Val) -> usize {
    configured_nonneg_u32(conf, "db.reserved-connections")
        .or_else(|| configured_nonneg_u32(conf, "reserved-connections"))
        .map(|n| (n as usize).max(1))
        .unwrap_or(DEFAULT_POSTGRES_RESERVED_CONNECTIONS)
}

/// Derive the Postgres pool's `min_connections` setting, always clamped to
/// `<= max_connections`.
///
/// Checks `db.min-connections` (full config) first, then `min-connections`
/// (resolved `db` section). Explicit `0` disables pre-warming and minimum-size
/// maintenance; unset or `"auto"` defaults to
/// `DEFAULT_POSTGRES_MIN_CONNECTIONS.min(max_connections)`.
pub fn derive_postgres_pool_min_connections(conf: &Val, max_connections: u32) -> u32 {
    let configured = configured_nonneg_u32(conf, "db.min-connections")
        .or_else(|| configured_nonneg_u32(conf, "min-connections"));
    configured
        .unwrap_or(DEFAULT_POSTGRES_MIN_CONNECTIONS)
        .min(max_connections)
}

/// Size the SQLite connection pool. SQLite in WAL mode allows many concurrent
/// readers but serializes writers at the storage layer, so the pool is sized
/// for *read* concurrency (worker execution slots) plus a small write headroom.
/// `worker.local-write-concurrency` adds headroom rather than capping the whole
/// pool, and a floor of 10 preserves prior behavior for default deployments.
pub fn derive_sqlite_pool_connections(conf: &Val) -> u32 {
    let read_capacity = configured_usize(conf, "worker.threads")
        .or_else(|| configured_usize(conf, "worker.vm-concurrency"))
        .map(|requested| derive_worker_vm_concurrency(conf, requested).resolved)
        .unwrap_or(0);
    let write_headroom = conf
        .get_int_or_default("worker.local-write-concurrency", 1)
        .max(1) as usize;

    read_capacity
        .saturating_add(write_headroom)
        .max(10)
        .min(u32::MAX as usize) as u32
}

fn code_memory_percent(conf: &Val) -> u64 {
    conf.get_int_or_default("task.code-memory-percent", 50)
        .clamp(0, 100) as u64
}

/// Memory ceiling (MB) available to a task worker: the smaller of the detected
/// cgroup limit and the operator-declared `task.worker-memory-mb`.
fn task_memory_ceiling_mb(conf: &Val) -> u64 {
    let configured = conf
        .get_int_or_default("task.worker-memory-mb", 8192)
        .max(1) as u64;
    match detected_memory_limit_mb() {
        Some(detected) => detected.min(configured),
        None => configured,
    }
}

/// Memory (MB) that may be split between code VMs and containers after holding
/// back process overhead and a recovery reserve for adopting in-flight
/// containers on restart.
fn task_usable_memory_mb(conf: &Val, ceiling_mb: u64) -> u64 {
    let container_reserve_mb = conf
        .get_int_or_default("task.container-reserved-memory-mb", 512)
        .max(0) as u64;
    let recovery_slots = conf
        .get_int_or_default("task.recovery-reserved-slots", 1)
        .max(0) as u64;
    let recovery_reserve_mb = container_reserve_mb.saturating_mul(recovery_slots.max(1));
    ceiling_mb
        .saturating_sub(TASK_PROCESS_RESERVE_MB)
        .saturating_sub(recovery_reserve_mb)
        .max(1)
}

fn configured_usize(conf: &Val, path: &str) -> Option<usize> {
    let value = conf.get(path)?;
    match value {
        Val::Int(i) if i > 0 => Some(i as usize),
        Val::Str(s) => {
            let s = s.trim();
            if s.eq_ignore_ascii_case("auto") || s.is_empty() || s == "null" {
                None
            } else {
                s.parse::<usize>().ok().filter(|n| *n > 0)
            }
        }
        _ => None,
    }
}

fn configured_nonneg_u32(conf: &Val, path: &str) -> Option<u32> {
    let value = conf.get(path)?;
    match value {
        Val::Int(i) if i >= 0 => Some(u32::try_from(i).unwrap_or(u32::MAX)),
        Val::Str(s) => {
            let s = s.trim();
            if s.eq_ignore_ascii_case("auto") || s.is_empty() || s.eq_ignore_ascii_case("null") {
                None
            } else {
                s.parse::<u64>()
                    .ok()
                    .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
            }
        }
        _ => None,
    }
}

pub fn effective_cpu_parallelism(shared_process: bool) -> usize {
    let cpus = cgroup_cpu_quota()
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(NonZeroUsize::get)
                .unwrap_or(1)
        })
        .max(1);

    if shared_process {
        cpus.saturating_div(2).max(1)
    } else {
        cpus
    }
}

fn cgroup_cpu_quota() -> Option<usize> {
    if let Ok(cpu_max) = std::fs::read_to_string("/sys/fs/cgroup/cpu.max") {
        let mut parts = cpu_max.split_whitespace();
        let quota = parts.next()?;
        let period = parts.next()?;
        if quota != "max" {
            let quota = quota.parse::<u64>().ok()?;
            let period = period.parse::<u64>().ok()?.max(1);
            return Some(quota.div_ceil(period).max(1) as usize);
        }
    }

    let quota = std::fs::read_to_string("/sys/fs/cgroup/cpu/cpu.cfs_quota_us")
        .ok()?
        .trim()
        .parse::<i64>()
        .ok()?;
    if quota <= 0 {
        return None;
    }
    let period = std::fs::read_to_string("/sys/fs/cgroup/cpu/cpu.cfs_period_us")
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?
        .max(1);
    Some((quota as u64).div_ceil(period).max(1) as usize)
}

fn detected_memory_limit_mb() -> Option<u64> {
    let bytes = cgroup_memory_limit_bytes()?;
    Some((bytes / (1024 * 1024)).max(1))
}

/// The machine's memory, where the kernel reports it in `/proc/meminfo`.
fn total_memory_mb() -> Option<u64> {
    parse_mem_total_mb(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

fn parse_mem_total_mb(meminfo: &str) -> Option<u64> {
    let kilobytes = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?;
    Some((kilobytes / 1024).max(1))
}

fn cgroup_memory_limit_bytes() -> Option<u64> {
    for path in [
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ] {
        let Ok(raw) = std::fs::read_to_string(path) else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed == "max" {
            return None;
        }
        let bytes = trimmed.parse::<u64>().ok()?;
        if bytes > 0 && bytes < (1u64 << 60) {
            return Some(bytes);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::val;

    #[test]
    fn explicit_worker_vm_concurrency_sets_target_within_memory_budget() {
        let target = effective_cpu_parallelism(false).max(1) + 8;
        let conf = val!({
            "worker": {
                "vm-concurrency": target as i64,
                "shared-process": false,
            },
        });

        let budget = derive_worker_vm_concurrency(&conf, 2);

        let expected = budget
            .memory_limit
            .map(|limit| target.min(limit))
            .unwrap_or(target)
            .max(1);
        assert_eq!(budget.requested, target);
        assert_eq!(budget.resolved, expected);
        assert_eq!(budget.cpu_limit, effective_cpu_parallelism(false).max(1));
        assert!(budget.explicit);

        let lowered = val!({
            "worker": {
                "vm-concurrency": 3i64,
                "shared-process": false,
            },
        });
        let lower_budget = derive_worker_vm_concurrency(&lowered, 8);
        assert_eq!(lower_budget.resolved, 3);
        assert!(lower_budget.explicit);
    }

    #[test]
    fn postgres_pool_scales_with_explicit_worker_vm_concurrency() {
        let conf = val!({
            "worker": {
                "threads": 2i64,
                "vm-concurrency": 16i64,
                "shared-process": false,
            },
            "db": {
                "reserved-connections": 4i64,
            },
        });

        let budget = derive_worker_vm_concurrency(&conf, 2);
        let expected = (budget.resolved + 4).clamp(10, DEFAULT_DB_MAX_CONNECTIONS) as u32;
        assert_eq!(derive_postgres_pool_connections(&conf), expected);
    }

    #[test]
    fn auto_worker_vm_concurrency_keeps_at_least_one_slot() {
        let conf = val!({
            "worker": {
                "vm-concurrency": "auto",
                "vm-memory-mb": 256i64,
                "reserved-memory-mb": 512i64,
                "shared-process": true,
            },
        });

        let budget = derive_worker_vm_concurrency(&conf, 4);

        assert!((1..=4).contains(&budget.slots));
        assert!(budget.resolved >= budget.slots);
        assert!(budget.resolved <= budget.slots * AUTO_RUNS_PER_SLOT);
        assert!(!budget.explicit);
        assert!(budget.shared_process);
    }

    #[test]
    fn auto_holds_waiting_runs_beside_those_it_executes() {
        let auto = val!({"worker": {"vm-concurrency": "auto"}});
        let resolve = |requested, cpus, container_mb, total_mb| {
            let budget =
                resolve_worker_vm_concurrency(&auto, requested, cpus, container_mb, total_mb);
            (budget.slots, budget.resolved)
        };

        // `worker.threads` and the CPU count still bound what executes.
        assert_eq!(resolve(2, 8, None, None), (2, 16));
        assert_eq!(resolve(4, 1, None, None), (1, 8));
        // The pool `auto` derives has a connection for 46 runs.
        assert_eq!(resolve(16, 16, None, None), (16, 46));

        // Memory bounds the runs held: 512 MB reserved, 256 MB each.
        assert_eq!(resolve(2, 2, Some(2_048), None), (2, 6));
        assert_eq!(resolve(2, 2, Some(2_048), Some(65_536)), (2, 6));
        assert_eq!(resolve(2, 2, None, Some(4_096)), (2, 14));
        // A container limit also bounds what executes; the machine's total,
        // a guess, does not.
        assert_eq!(resolve(4, 4, Some(1_024), None), (2, 2));
        assert_eq!(resolve(4, 4, None, Some(1_024)), (4, 4));
    }

    #[test]
    fn auto_holds_no_more_runs_than_the_pool_has_connections_for() {
        for (db, held) in [
            (val!({"max-connections": 20i64}), 16),
            (val!({"max-connections": 10i64}), 6),
            (
                val!({"max-connections": 10i64, "reserved-connections": 7i64}),
                3,
            ),
            (val!({"max-connections": 3i64}), 2),
            (val!({"max-connections": "auto"}), 16),
        ] {
            let conf = val!({"worker": {"vm-concurrency": "auto"}, "db": db});
            let budget = resolve_worker_vm_concurrency(&conf, 2, 2, None, None);
            assert_eq!(budget.resolved, held, "{conf:?}");
        }
        // The derived pool follows the runs held.
        let conf = val!({"worker": {"threads": 1i64, "vm-concurrency": "auto"}});
        let held = derive_worker_vm_concurrency(&conf, 1).resolved;
        assert_eq!(
            derive_postgres_pool_connections(&conf),
            (held + DEFAULT_POSTGRES_RESERVED_CONNECTIONS).max(10) as u32
        );
    }

    #[test]
    fn a_configured_worker_concurrency_ignores_the_machines_memory() {
        let conf = val!({"worker": {"vm-concurrency": 16i64}});
        let budget = resolve_worker_vm_concurrency(&conf, 2, 2, None, Some(2_048));
        assert_eq!((budget.slots, budget.resolved), (2, 16));
        assert_eq!(budget.memory_limit, None);
        // Only the container's own limit lowers it.
        let budget = resolve_worker_vm_concurrency(&conf, 2, 2, Some(2_048), None);
        assert_eq!((budget.slots, budget.resolved), (2, 6));
    }

    #[test]
    fn the_machines_memory_is_read_from_meminfo() {
        let meminfo = "MemTotal:        3943300 kB\nMemFree:          183204 kB\n";
        assert_eq!(parse_mem_total_mb(meminfo), Some(3_850));
        assert_eq!(parse_mem_total_mb("MemFree: 183204 kB\n"), None);
        assert_eq!(parse_mem_total_mb("MemTotal: unknown\n"), None);
    }

    #[test]
    fn task_code_concurrency_caps_large_default_by_resources() {
        let conf = val!({
            "task": {
                "worker-memory-mb": 2048i64,
                "code-vm-memory-mb": 256i64,
                "container-reserved-memory-mb": 512i64,
                "recovery-reserved-slots": 1i64,
            },
            "worker": {
                "shared-process": false,
            },
        });

        let budget = derive_task_code_concurrency(&conf, 500);

        assert!(budget.resolved >= 1);
        assert!(budget.resolved <= 500);
    }

    #[test]
    fn postgres_pool_includes_execution_capacity_and_reserved_connections() {
        let conf = val!({
            "worker": {
                "threads": 4i64,
                "vm-concurrency": 3i64,
                "shared-process": false,
            },
            "db": {
                "reserved-connections": 4i64,
            },
        });

        let max_connections = derive_postgres_pool_connections(&conf);

        assert_eq!(max_connections, 10);
    }

    #[test]
    fn sqlite_pool_keeps_read_floor_and_adds_write_headroom() {
        let conf = val!({
            "worker": {
                "threads": 4i64,
                "local-write-concurrency": 2i64,
            },
        });

        let max_connections = derive_sqlite_pool_connections(&conf);

        // Pool stays at least at the historical floor so reads never serialize
        // behind a single connection.
        assert!(max_connections >= 10);
    }

    #[test]
    fn postgres_pool_explicit_max_sets_pool_size_for_any_process_and_both_config_paths() {
        // Non-worker process (API/App) with no worker/task budget can raise
        // its pool above the default derived 10, via either full or resolved db conf.
        assert_eq!(
            derive_postgres_pool_connections(&val!({"db": {"max-connections": 40i64}})),
            40
        );
        assert_eq!(
            derive_postgres_pool_connections(&val!({"max-connections": 40i64})),
            40
        );
        assert_eq!(
            derive_postgres_pool_connections(&val!({"db": {"max-connections": "80"}})),
            80
        );

        // Explicit setting also overrides a large worker budget downward.
        let worker_conf = val!({
            "worker": {
                "threads": 64i64,
            },
            "db": {
                "max-connections": 20i64,
                "reserved-connections": 4i64,
            },
        });
        assert_eq!(derive_postgres_pool_connections(&worker_conf), 20);
    }

    #[test]
    fn postgres_pool_respects_explicit_max_below_default_floor() {
        let conf = val!({
            "worker": {
                "threads": 64i64,
            },
            "db": {
                "max-connections": 5i64,
                "reserved-connections": 4i64,
            },
        });

        let max_connections = derive_postgres_pool_connections(&conf);

        assert_eq!(max_connections, 5);
    }

    #[test]
    fn scheduler_singleton_keeps_connection_for_work_beside_advisory_lock() {
        let conf = val!({
            "scheduler": {
                "singleton": true,
            },
            "db": {
                "max-connections": 1i64,
            },
        });

        let max_connections = derive_postgres_pool_connections(&conf);

        assert_eq!(max_connections, 2);
    }

    #[test]
    fn postgres_pool_ignores_worker_budget_when_threads_are_not_configured() {
        let conf = val!({
            "task": {
                "code-max-concurrent": 2i64,
                "worker-memory-mb": 2048i64,
                "code-vm-memory-mb": 256i64,
            },
            "db": {
                "max-connections": "auto",
                "reserved-connections": 4i64,
            },
        });

        let max_connections = derive_postgres_pool_connections(&conf);

        assert_eq!(max_connections, 10);
    }

    #[test]
    fn postgres_pool_auto_uses_reserved_connections_and_caps_at_default() {
        assert_eq!(
            derive_postgres_pool_connections(&val!({
                "db": {
                    "max-connections": "auto",
                    "reserved-connections": 15i64,
                },
            })),
            15
        );
        assert_eq!(
            derive_postgres_pool_connections(&val!({
                "max-connections": "auto",
                "reserved-connections": 100i64,
            })),
            50
        );
    }

    #[test]
    fn task_container_concurrency_derives_from_memory_disk_and_recovery_reserve() {
        let conf = val!({
            "task": {
                "container-max-concurrent": "auto",
                "container-reserved-memory-mb": 512i64,
                "container-reserved-disk-mb": 10_240i64,
                "recovery-reserved-slots": 1i64,
            },
        });

        let budget =
            derive_task_container_concurrency(&conf, 8, 4096, 30_720, 512, 5_120, 500, "docker");
        // ceiling - process reserve (512) - recovery reserve (512) -> usable,
        // then containers take the 50% complement of the code-VM share.
        let ceiling = detected_memory_limit_mb()
            .map(|limit| limit.min(4096))
            .unwrap_or(4096);
        let usable = ceiling.saturating_sub(512).saturating_sub(512).max(1);
        let expected_memory_budget = (usable * 50 / 100).max(1);
        let expected_memory_limit = (expected_memory_budget / 1012).max(1) as usize;

        assert_eq!(budget.requested, 8);
        assert_eq!(budget.memory_budget_mb, expected_memory_budget);
        assert_eq!(budget.disk_budget_mb, 20_480);
        assert_eq!(budget.memory_limit, expected_memory_limit);
        assert_eq!(budget.disk_limit, 4);
        assert_eq!(budget.resolved, 8.min(expected_memory_limit).min(4));
        assert!(!budget.explicit);
    }

    /// The self-host small size: a 1536 MB task worker with no container
    /// reserve and no code share, so a default box's 512 MB of memory and
    /// 500 MB of /tmp fit the budget and the code VM floor still holds.
    #[test]
    fn task_budget_with_zero_reserve_and_code_share_fits_one_box_and_one_code_vm() {
        let conf = val!({
            "task": {
                "worker-memory-mb": 1536i64,
                "code-vm-memory-mb": 256i64,
                "code-memory-percent": 0i64,
                "container-reserved-memory-mb": 0i64,
                "recovery-reserved-slots": 1i64,
            },
            "worker": {
                "shared-process": false,
            },
        });

        let boxes =
            derive_task_container_concurrency(&conf, 1, 1536, 20_480, 512, 5_120, 500, "kata");
        // ceiling - process reserve (512), all of it for containers.
        let ceiling = detected_memory_limit_mb()
            .map(|limit| limit.min(1536))
            .unwrap_or(1536);
        let expected_memory_budget = ceiling.saturating_sub(512).max(1);

        assert_eq!(boxes.memory_budget_mb, expected_memory_budget);
        assert_eq!(
            boxes.memory_limit,
            (expected_memory_budget / 1012).max(1) as usize
        );
        if ceiling == 1536 {
            assert_eq!(boxes.memory_budget_mb, 1024);
            assert_eq!(boxes.memory_limit, 1);
        }
        assert_eq!(boxes.resolved, 1);

        // A share of 0 still runs one code VM.
        let code = derive_task_code_concurrency(&conf, 2);
        assert_eq!(code.memory_limit, Some(1));
        assert_eq!(code.resolved, 1);
    }

    #[test]
    fn task_container_concurrency_explicit_limit_still_respects_resources() {
        let conf = val!({
            "task": {
                "container-max-concurrent": 10i64,
                "container-reserved-memory-mb": 512i64,
                "container-reserved-disk-mb": 10_240i64,
                "recovery-reserved-slots": 1i64,
            },
        });

        let budget =
            derive_task_container_concurrency(&conf, 4, 2048, 20_480, 512, 5_120, 500, "kata");

        assert_eq!(budget.requested, 10);
        assert!(budget.resolved <= 10);
        assert!(budget.explicit);
        assert_eq!(budget.backend, "kata");
    }

    #[test]
    fn postgres_min_connections_defaults_to_two_and_clamps_to_max() {
        let conf = val!({});

        assert_eq!(derive_postgres_pool_min_connections(&conf, 10), 2);
        assert_eq!(derive_postgres_pool_min_connections(&conf, 2), 2);
        assert_eq!(derive_postgres_pool_min_connections(&conf, 1), 1);
        assert_eq!(derive_postgres_pool_min_connections(&conf, 0), 0);
    }

    #[test]
    fn postgres_min_connections_supports_explicit_zero_and_both_config_paths() {
        assert_eq!(
            derive_postgres_pool_min_connections(&val!({"db": {"min-connections": 0i64}}), 10),
            0
        );
        assert_eq!(
            derive_postgres_pool_min_connections(&val!({"min-connections": 0i64}), 10),
            0
        );
        assert_eq!(
            derive_postgres_pool_min_connections(&val!({"db": {"min-connections": "0"}}), 10),
            0
        );
        assert_eq!(
            derive_postgres_pool_min_connections(&val!({"db": {"min-connections": 4i64}}), 10),
            4
        );
        assert_eq!(
            derive_postgres_pool_min_connections(&val!({"min-connections": 3i64}), 10),
            3
        );
        assert_eq!(
            derive_postgres_pool_min_connections(
                &val!({"db": {"min-connections": 0i64}, "min-connections": 4i64}),
                10
            ),
            0
        );
    }

    #[test]
    fn postgres_min_connections_clamps_to_max_and_handles_auto_or_invalid() {
        assert_eq!(
            derive_postgres_pool_min_connections(&val!({"db": {"min-connections": 25i64}}), 5),
            5
        );
        assert_eq!(
            derive_postgres_pool_min_connections(&val!({"db": {"min-connections": 5i64}}), 1),
            1
        );
        assert_eq!(
            derive_postgres_pool_min_connections(&val!({"db": {"min-connections": "auto"}}), 10),
            2
        );
        assert_eq!(
            derive_postgres_pool_min_connections(&val!({"db": {"min-connections": ""}}), 10),
            2
        );
        assert_eq!(
            derive_postgres_pool_min_connections(&val!({"db": {"min-connections": -1i64}}), 10),
            2
        );
        assert_eq!(
            derive_postgres_pool_min_connections(&val!({"db": {"min-connections": "invalid"}}), 10),
            2
        );
        assert_eq!(
            derive_postgres_pool_min_connections(
                &val!({"db": {"min-connections": "99999999999"}}),
                8
            ),
            8
        );
    }

    #[test]
    fn postgres_min_connections_respects_derived_tiny_pool_max() {
        let conf = val!({
            "db": {
                "max-connections": 1i64,
            },
        });

        let max_connections = derive_postgres_pool_connections(&conf);
        let min_connections = derive_postgres_pool_min_connections(&conf, max_connections);

        assert_eq!(max_connections, 1);
        assert_eq!(min_connections, 1);
    }
}
