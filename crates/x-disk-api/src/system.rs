//! What the control plane says about itself: the gateway process, the machine it runs on, and
//! what the two are using.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use x_disk_spec::{BuildInfo, HostInfo, ProcessInfo, ResourceUsage, ServerStatus};

/// How far apart two readings of the processor figures are at least. Each reading says what was
/// used since the one before, so closer ones would say nothing.
const LEAST_BETWEEN_READINGS: Duration = Duration::from_secs(1);

/// The gateway process and its host. Read as often as asked, but no more often than makes
/// sense; every reader is told the latest reading.
pub struct SystemMonitor {
    build: BuildInfo,
    host: HostInfo,
    pid: u32,
    started_at_ms: u64,
    reading: Mutex<Reading>,
}

struct Reading {
    system: System,
    usage: ResourceUsage,
    virtual_memory_bytes: u64,
    cpu_time_ms: u64,
    taken_at: Option<Instant>,
}

impl SystemMonitor {
    /// Starts reading the gateway process and its host, for a binary built as `build` says.
    #[must_use]
    pub fn start(build: BuildInfo) -> Arc<Self> {
        let pid = std::process::id();
        let mut system = System::new();
        system.refresh_cpu_all();
        system.refresh_memory();
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[Pid::from_u32(pid)]),
            false,
            ProcessRefreshKind::nothing().with_memory().with_cpu(),
        );
        let process = system.process(Pid::from_u32(pid));
        let host = HostInfo {
            os_name: System::name().unwrap_or_else(|| std::env::consts::OS.to_owned()),
            os_version: System::long_os_version().unwrap_or_default(),
            kernel_version: System::kernel_version(),
            arch: System::cpu_arch(),
            hostname: System::host_name(),
            // The brand is what the maker calls it (`Apple M2 Max`); a system that has none
            // for it is asked for its name instead.
            cpu: system
                .cpus()
                .first()
                .map(|cpu| {
                    if cpu.brand().is_empty() {
                        cpu.name().to_owned()
                    } else {
                        cpu.brand().to_owned()
                    }
                })
                .unwrap_or_default(),
            cpu_cores: system.cpus().len(),
            memory_total_bytes: system.total_memory(),
        };
        let monitor = Self {
            build,
            host,
            pid,
            started_at_ms: process
                .map(|process| process.start_time())
                .filter(|&started| started > 0)
                .map_or_else(now_ms, |started| started * 1000),
            reading: Mutex::new(Reading {
                system,
                usage: ResourceUsage {
                    uptime_ms: 0,
                    memory_rss_bytes: 0,
                    cpu_percent: 0.0,
                    host_memory_used_bytes: 0,
                    host_memory_total_bytes: 0,
                    host_cpu_percent: 0.0,
                },
                virtual_memory_bytes: 0,
                cpu_time_ms: 0,
                taken_at: None,
            }),
        };
        // The first reading knows the memory; the processor figures need the one after it.
        let _ = monitor.read();
        Arc::new(monitor)
    }

    /// The gateway process, its host and the build, as of the latest reading.
    #[must_use]
    pub fn status(&self) -> ServerStatus {
        let reading = self.read();
        ServerStatus {
            build: self.build.clone(),
            host: self.host.clone(),
            process: ProcessInfo {
                pid: self.pid,
                started_at_ms: self.started_at_ms,
                memory_virtual_bytes: reading.virtual_memory_bytes,
                cpu_time_ms: reading.cpu_time_ms,
                resources: reading.usage,
            },
        }
    }

    /// What the gateway process and its host are using, as of the latest reading.
    #[must_use]
    pub fn usage(&self) -> ResourceUsage {
        self.read().usage
    }

    /// The latest reading, taken now when the one before it is far enough back.
    fn read(&self) -> Taken {
        let mut reading = lock(&self.reading);
        if reading
            .taken_at
            .is_none_or(|at| at.elapsed() >= LEAST_BETWEEN_READINGS)
        {
            reading.system.refresh_processes_specifics(
                ProcessesToUpdate::Some(&[Pid::from_u32(self.pid)]),
                false,
                ProcessRefreshKind::nothing().with_memory().with_cpu(),
            );
            reading.system.refresh_cpu_usage();
            reading.system.refresh_memory();
            let process = reading.system.process(Pid::from_u32(self.pid));
            let (resident, mapped, cpu_time, cpu) = process.map_or((0, 0, 0, 0.0), |process| {
                (
                    process.memory(),
                    process.virtual_memory(),
                    process.accumulated_cpu_time(),
                    f64::from(process.cpu_usage()).max(0.0),
                )
            });
            let host_used = reading.system.used_memory();
            let host_total = reading.system.total_memory();
            let host_cpu = f64::from(reading.system.global_cpu_usage()).max(0.0);
            reading.usage = ResourceUsage {
                uptime_ms: now_ms().saturating_sub(self.started_at_ms),
                memory_rss_bytes: resident,
                cpu_percent: cpu,
                host_memory_used_bytes: host_used,
                host_memory_total_bytes: host_total,
                host_cpu_percent: host_cpu,
            };
            reading.virtual_memory_bytes = mapped;
            reading.cpu_time_ms = cpu_time;
            reading.taken_at = Some(Instant::now());
        }
        Taken {
            usage: reading.usage.clone(),
            virtual_memory_bytes: reading.virtual_memory_bytes,
            cpu_time_ms: reading.cpu_time_ms,
        }
    }
}

/// What a reading says about the process beyond what it uses.
struct Taken {
    usage: ResourceUsage,
    virtual_memory_bytes: u64,
    cpu_time_ms: u64,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |passed| {
            u64::try_from(passed.as_millis()).unwrap_or(u64::MAX)
        })
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // What is behind the lock stays consistent whatever happened to other threads.
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use sysinfo::System;

    use super::*;

    #[test]
    fn the_monitor_reports_the_process_it_runs_in_and_the_machine() {
        let began = now_ms();
        let monitor = SystemMonitor::start(BuildInfo::default());
        let status = monitor.status();
        let after = now_ms();
        assert_eq!(status.process.pid, std::process::id());
        // The process started in the last minute, and the reading says how long it has run
        // since: taken while the monitor was started, so it is neither older nor newer.
        assert!(after - status.process.started_at_ms < 60_000);
        let uptime = status.process.resources.uptime_ms;
        assert!(
            began - status.process.started_at_ms <= uptime
                && uptime <= after - status.process.started_at_ms,
            "uptime {uptime} is not between {} and {}",
            began - status.process.started_at_ms,
            after - status.process.started_at_ms
        );
        assert!(
            status.process.resources.memory_rss_bytes > 0,
            "a process has a resident set"
        );
        assert!(status.process.resources.cpu_percent >= 0.0);
        let machine = System::new_all();
        assert_eq!(status.host.cpu_cores, machine.cpus().len());
        assert!(!status.host.os_name.is_empty());
        assert!(!status.host.arch.is_empty());
        assert_eq!(
            status.process.resources.host_memory_total_bytes,
            status.host.memory_total_bytes
        );
        assert!(status.host.memory_total_bytes > status.process.resources.memory_rss_bytes);
    }

    #[test]
    fn readings_close_together_are_one_reading_and_later_ones_are_taken_again() {
        let monitor = SystemMonitor::start(BuildInfo::default());
        let first = monitor.usage();
        assert_eq!(
            monitor.usage().uptime_ms,
            first.uptime_ms,
            "read again at once"
        );
        std::thread::sleep(LEAST_BETWEEN_READINGS);
        assert!(
            monitor.usage().uptime_ms > first.uptime_ms,
            "read again in time"
        );
    }
}
