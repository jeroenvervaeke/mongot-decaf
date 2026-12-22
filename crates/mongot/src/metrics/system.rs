//! What the reference reports about the process and the machine, read from `/proc` and `/sys`
//! (`SystemMetricsInstrumentation`, and Micrometer's `ProcessorMetrics` and `UptimeMetrics`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use super::{Counter, before_reading, counter_in, float, gauge, gauge_in, registry};

/// The values are read again when they are older than this.
const PERIOD: Duration = Duration::from_secs(5);
/// Linux reports times in ticks of 10 ms to programs.
const TICK_NANOS: u64 = 10_000_000;
const SECTOR_BYTES: f64 = 512.0;
/// The tag of the meters that Micrometer makes for a JVM.
const JVM: &[(&str, &str)] = &[("Scope", "jvm")];

/// Reports on the process and the machine from now on.
pub fn start(data_path: &Path) {
    let (mut system, data_path) = (System::new(), data_path.to_owned());
    before_reading(PERIOD, move || system.update(&data_path));
}

/// Makes every meter of the process and the machine now, as one update does.
#[cfg(test)]
pub(super) fn update_now() {
    System::new().update(Path::new("/tmp"));
}

struct System {
    started: Instant,
    cpu_time: Arc<Counter>,
    /// The busy time of the process and of all processors and the total time, in ticks, at the
    /// last update.
    ticks: [u64; 3],
}

impl System {
    fn new() -> Self {
        let since_epoch = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
        gauge_in("seconds", "process.start.time", JVM).set(since_epoch.as_secs_f64());
        gauge("system.cpu.count", JVM).set_count(std::thread::available_parallelism().map_or(1, usize::from));
        let cpu_time = counter_in("ns", "process.cpu.time", JVM);
        let nodes = distinct("/sys/devices/system/node", "node", "cpulist");
        let sockets = distinct("/sys/devices/system/cpu", "cpu", "topology/physical_package_id");
        let numa = numa(&read("/proc/self/status"), &read("/proc/sys/kernel/numa_balancing"), nodes, sockets);
        let numa: Vec<(&str, &str)> = numa.iter().map(|(key, value)| (*key, value.as_str())).collect();
        registry::info("system.numa.info", "NUMA topology and process NUMA configuration", &numa);
        Self { started: Instant::now(), cpu_time, ticks: [0; 3] }
    }

    fn update(&mut self, data_path: &Path) {
        gauge_in("seconds", "process.uptime", JVM).set(self.started.elapsed().as_secs_f64());
        self.update_processor();
        update_process();
        update_memory();
        update_disks();
        update_space(data_path);
        update_network();
    }

    fn update_processor(&mut self) {
        let load = read("/proc/loadavg");
        gauge("system.load.average.1m", JVM).set(load.split(' ').next().and_then(|load| load.parse().ok()).unwrap_or(-1.0));
        // user nice system idle iowait irq softirq steal
        let all: Vec<u64> = read("/proc/stat").lines().next().map(numbers).unwrap_or_default();
        let idle: u64 = all.iter().skip(3).take(2).sum();
        let total: u64 = all.iter().take(8).sum();
        let stat = process_stat();
        let own = stat.get(11).copied().unwrap_or(0) + stat.get(12).copied().unwrap_or(0);
        self.cpu_time.add((own * TICK_NANOS).saturating_sub(self.cpu_time.get()));
        let now = [own, total - idle, total];
        let [own, busy, total] = [0, 1, 2].map(|at: usize| ratio(now.get(at), self.ticks.get(at)));
        gauge("process.cpu.usage", JVM).set(if total > 0.0 { own / total } else { 0.0 });
        gauge("system.cpu.usage", JVM).set(if total > 0.0 { busy / total } else { 0.0 });
        self.ticks = now;
    }
}

/// How much a number of ticks grew.
fn ratio(now: Option<&u64>, before: Option<&u64>) -> f64 {
    count(now.copied().unwrap_or(0).saturating_sub(before.copied().unwrap_or(0)))
}

fn update_process() {
    let stat = process_stat();
    let field = |at: usize| count(stat.get(at).copied().unwrap_or(0));
    gauge_in("operations", "system.process.minorPageFaults", &[]).set(field(7));
    gauge_in("operations", "system.process.majorPageFaults", &[]).set(field(9));
    gauge_in("bytes", "system.process.residentMemory", &[]).set(kilobytes(&read("/proc/self/status"), "VmRSS:"));
    gauge_in("objects", "system.process.openFileDescriptors", &[]).set_count(std::fs::read_dir("/proc/self/fd").map_or(0, Iterator::count));
    gauge_in("objects", "system.memory.memoryMappings", &[]).set_count(read("/proc/self/maps").lines().count());
}

fn update_memory() {
    let host = read("/proc/meminfo");
    let (mut total, mut available) = (kilobytes(&host, "MemTotal:"), kilobytes(&host, "MemAvailable:"));
    let host_used = total - available;
    let (swap, swap_free) = (kilobytes(&host, "SwapTotal:"), kilobytes(&host, "SwapFree:"));
    if let Some((limit, used)) = tightest_limit(total) {
        (total, available) = (limit, (limit - used).max(0.0));
    }
    let bytes = |name: &str, value: f64| gauge_in("bytes", &format!("system.memory.{name}"), &[]).set(value);
    bytes("pageSize", float(rustix::param::page_size()));
    bytes("phys.total", total);
    bytes("phys.available", available);
    bytes("phys.inUse", total - available);
    bytes("virt.inUse", host_used + swap - swap_free);
    bytes("virt.max", kilobytes(&host, "CommitLimit:"));
    bytes("virt.swap.total", swap);
    bytes("virt.swap.available", swap_free);
    bytes("virt.swap.inUse", swap - swap_free);
    let pages = read("/proc/vmstat");
    for (name, field) in [("pagesIn", "pswpin"), ("pagesOut", "pswpout")] {
        gauge_in("operations", &format!("system.memory.virt.swap.{name}"), &[]).set(field_of(&pages, field));
    }
}

/// The memory that the process may use: the limit of its control group, or that of the host.
pub fn memory_total() -> u64 {
    let host = kilobytes(&read("/proc/meminfo"), "MemTotal:");
    tightest_limit(host).map_or(host, |(limit, _)| limit) as u64
}

/// The limit and the use of the control group with the least memory left, if any has a limit
/// below what the host has (`CgroupV2Memory`).
fn tightest_limit(host_total: f64) -> Option<(f64, f64)> {
    let groups = read("/proc/self/cgroup");
    let own = groups.lines().find_map(|line| line.strip_prefix("0::/"))?.to_owned();
    let levels = PathBuf::from(own);
    let limits = levels.ancestors().filter_map(|level| {
        let number = |file: &str| read(Path::new("/sys/fs/cgroup").join(level).join(file)).trim().parse::<f64>().ok();
        // The limit is `max` without one.
        Some((number("memory.max")?, number("memory.current")?))
    });
    limits.filter(|(limit, _)| *limit < host_total).min_by(|(a, a_used), (b, b_used)| (a - a_used).total_cmp(&(b - b_used)))
}

fn update_disks() {
    for line in read("/proc/diskstats").lines() {
        let Some(name) = line.split_whitespace().nth(2) else { continue };
        // Partitions are parts of a disk.
        if !Path::new("/sys/block").join(name).exists() {
            continue;
        }
        let fields: Vec<f64> = line.split_whitespace().skip(3).filter_map(|field| field.parse().ok()).collect();
        let field = |at: usize| fields.get(at).copied().unwrap_or(0.0);
        if field(0) == 0.0 && field(4) == 0.0 {
            continue;
        }
        let tag = format!("/dev/{name}");
        let set = |unit, name: &str, value| gauge_in(unit, &format!("system.disk.{name}"), &[("name", &tag)]).set(value);
        set("events", "reads", field(0));
        set("bytes", "readBytes", field(2) * SECTOR_BYTES);
        set("events", "writes", field(4));
        set("bytes", "writeBytes", field(6) * SECTOR_BYTES);
        set("tasks", "currentQueueLength", field(8));
        set("ms", "transferTime", field(9));
    }
}

/// The space of the volume of the data path, and of all volumes together.
fn update_space(data_path: &Path) {
    let space = |path: &Path| {
        let volume = rustix::fs::statvfs(path).ok()?;
        Some((count(volume.f_blocks * volume.f_frsize), count(volume.f_bavail * volume.f_frsize)))
    };
    let mounts = read("/proc/self/mounts");
    let volumes = mounts.lines().filter(|line| line.starts_with("/dev/")).filter_map(|line| {
        let mut fields = line.split(' ');
        Some((fields.next()?, fields.next()?))
    });
    let volumes: HashMap<&str, &str> = volumes.collect();
    let (mut total, mut free) = (0.0, 0.0);
    for (volume_total, volume_free) in volumes.values().filter_map(|path| space(Path::new(path))) {
        (total, free) = (total + volume_total, free + volume_free);
    }
    let bytes = |name: &str, value: f64| gauge_in("bytes", &format!("system.disk.space.{name}"), &[]).set(value);
    bytes("total", total);
    bytes("free", free);
    if let Some((total, free)) = space(data_path) {
        bytes("data.path.total", total);
        bytes("data.path.free", free);
    }
}

fn update_network() {
    for line in read("/proc/net/dev").lines() {
        let Some((name, fields)) = line.split_once(':') else { continue };
        let name = name.trim();
        if name == "lo" {
            continue;
        }
        let fields = numbers(fields);
        let set = |unit, meter: &str, at: usize| {
            gauge_in(unit, &format!("system.netstat.{meter}"), &[("name", name)]).set(count(fields.get(at).copied().unwrap_or(0)));
        };
        set("bytes", "bytesRecv", 0);
        set("events", "packetsRecv", 1);
        set("events", "inErrors", 2);
        set("events", "inDrops", 3);
        set("bytes", "bytesSent", 8);
        set("events", "packetsSent", 9);
        set("events", "outErrors", 10);
        set("events", "collisions", 13);
        // In megabits per second; an interface without a speed reports -1.
        let speed: f64 = read(format!("/sys/class/net/{name}/speed")).trim().parse().unwrap_or(0.0);
        gauge("system.netstat.speed", &[("name", name)]).set(speed.max(0.0) * 1e6);
    }
}

/// The tags of `NumaInfoMetrics`, from `/proc/self/status`, `/proc/sys/kernel/numa_balancing` and
/// the numbers of NUMA nodes and sockets.
fn numa(status: &str, balancing: &str, nodes: usize, sockets: usize) -> [(&'static str, String); 4] {
    let known = |value: &str| if value.is_empty() { "unknown".to_owned() } else { value.to_owned() };
    let allowed = status.lines().find_map(|line| line.strip_prefix("Mems_allowed_list:")).unwrap_or_default();
    [
        ("nodes", nodes.max(1).to_string()),
        ("sockets", sockets.max(1).to_string()),
        ("allowed_nodes", known(allowed.trim())),
        ("numa_balancing", known(balancing.trim())),
    ]
}

/// How many different values the file `file` has in the entries of `dir` that start with `prefix`.
fn distinct(dir: &str, prefix: &str, file: &str) -> usize {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let named = entries.filter(|entry| entry.file_name().to_string_lossy().starts_with(prefix));
    let values: HashSet<String> = named.map(|entry| read(entry.path().join(file)).trim().to_owned()).collect();
    values.iter().filter(|value| !value.is_empty()).count()
}

/// The numbers of `/proc/self/stat` from the fourth field on; the name before them may hold spaces.
fn process_stat() -> Vec<u64> {
    let stat = read("/proc/self/stat");
    let after_name = stat.rsplit_once(')').map_or("", |(_, rest)| rest);
    // A negative number does not parse, but it must not shift the fields after it.
    after_name.split_whitespace().map(|field| field.parse().unwrap_or(0)).collect()
}

fn numbers(text: &str) -> Vec<u64> {
    text.split_whitespace().filter_map(|field| field.parse().ok()).collect()
}

/// The value after `name` in lines such as `MemTotal:  32627720 kB`.
fn field_of(text: &str, name: &str) -> f64 {
    let line = text.lines().find_map(|line| line.strip_prefix(name)?.split_whitespace().next()?.parse().ok());
    line.unwrap_or(0.0)
}

fn kilobytes(text: &str, name: &str) -> f64 {
    field_of(text, name) * 1024.0
}

fn count(number: u64) -> f64 {
    float(usize::try_from(number).unwrap_or(usize::MAX))
}

/// The file, or nothing if this kernel does not have it.
fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numa_is_shown_as_the_reference_shows_it() {
        let tags = numa("Name:\tmongot\nMems_allowed_list:\t0\n", "0\n", 1, 0);
        let tags: Vec<(&str, &str)> = tags.iter().map(|(key, value)| (*key, value.as_str())).collect();
        registry::info("system.numa.info", "NUMA topology and process NUMA configuration", &tags);
        // The machine's own tags may come first, if another test started the system meters.
        let text = super::super::render();
        assert!(text.contains(
            "# HELP mongot_system_numa_info NUMA topology and process NUMA configuration\n# TYPE mongot_system_numa_info gauge\n"
        ));
        assert!(text.contains("\nmongot_system_numa_info{allowed_nodes=\"0\",nodes=\"1\",numa_balancing=\"0\",sockets=\"1\"} 1\n"));
        let unknown = numa("", "", 2, 2).map(|(_, value)| value);
        assert_eq!(unknown, ["2", "2", "unknown", "unknown"]);
    }
}
