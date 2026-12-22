use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use anyhow::Result;

use super::process::{Owner, Processes};
use super::store::{HOUR, KilledProcess, MINUTE, Store, SystemMinute, Usage};
use super::system::{self, Counters, Levels};
use super::{kills, now};

const SAMPLE_SECONDS: i64 = 5;
const SMALL_MEMORY_BYTES: u64 = 20 * 1024 * 1024;
const SMALL_CPU_MS: u64 = 300;
pub const SMALL_PROGRAMS: &str = "small programs";

#[derive(Default)]
struct Accumulated {
    memory_sum: u64,
    memory_max: u64,
    swap_sum: u64,
    ticks: u64,
    processes: u64,
}

pub struct Minute {
    time: i64,
    start: Counters,
    levels: Vec<Levels>,
    owners: HashMap<Owner, Accumulated>,
}

impl Minute {
    pub fn new(time: i64, start: Counters) -> Self {
        Self {
            time,
            start,
            levels: Vec::new(),
            owners: HashMap::new(),
        }
    }

    pub fn add(&mut self, levels: Levels, processes: &Processes, spent: HashMap<Owner, u64>) {
        self.levels.push(levels);
        let mut present: HashMap<&Owner, (u64, u64, u64)> = HashMap::new();
        for process in processes.known.values() {
            let (memory, swap, count) = present.entry(&process.owner).or_default();
            *memory += process.resident_bytes + process.swapped_bytes;
            *swap += process.swapped_bytes;
            *count += 1;
        }
        for (owner, (memory, swap, count)) in present {
            let total = self.owners.entry(owner.clone()).or_default();
            total.memory_sum += memory;
            total.memory_max = total.memory_max.max(memory);
            total.swap_sum += swap;
            total.processes = total.processes.max(count);
        }
        for (owner, ticks) in spent {
            self.owners.entry(owner).or_default().ticks += ticks;
        }
    }

    pub fn finish(self, end: Counters) -> Option<(SystemMinute, HashMap<Owner, Usage>)> {
        let samples = self.levels.len() as u64;
        if samples == 0 {
            return None;
        }
        let change = end.since(self.start);
        let highest = |value: fn(&Levels) -> u64| self.levels.iter().map(value).max().unwrap_or_default();
        let busy: Vec<f64> = self.levels.iter().filter_map(|levels| levels.gpu_busy_percent).collect();
        let system = SystemMinute {
            time: self.time,
            memory_total: highest(|levels| levels.memory_total_bytes),
            memory_available: self.levels.iter().map(|levels| levels.memory_available_bytes).min().unwrap_or_default(),
            swap_used: highest(|levels| levels.swap_used_bytes),
            swap_resident: highest(|levels| levels.swap_resident_bytes),
            tmpfs: highest(|levels| levels.tmpfs_bytes),
            demand_mean: self.levels.iter().map(Levels::demand_bytes).sum::<u64>() / samples,
            demand_max: highest(Levels::demand_bytes),
            cpu_percent: 100.0 * (change.cpu_total_ticks - change.cpu_idle_ticks) as f64 / change.cpu_total_ticks.max(1) as f64,
            cpu_stall_ms: change.cpu_stall_us / 1000,
            memory_stall_ms: change.memory_stall_us / 1000,
            memory_full_stall_ms: change.memory_full_stall_us / 1000,
            io_stall_ms: change.io_stall_us / 1000,
            swap_in: change.swap_in_bytes,
            refault: change.refault_bytes,
            gpu_percent: (!busy.is_empty()).then(|| busy.iter().sum::<f64>() / busy.len() as f64),
            vram_used: self.levels.iter().filter_map(|levels| levels.vram_used_bytes).max(),
            oom_kills: change.oom_kills,
        };
        let tick_ms = 1000 / rustix::param::clock_ticks_per_second();
        let mut usage: HashMap<Owner, Usage> = HashMap::new();
        for (owner, total) in self.owners {
            let small = total.memory_max < SMALL_MEMORY_BYTES && total.ticks * tick_ms < SMALL_CPU_MS;
            let owner = if small {
                Owner {
                    program: SMALL_PROGRAMS.to_owned(),
                    ..owner
                }
            } else {
                owner
            };
            let entry = usage.entry(owner).or_default();
            entry.memory_mean += total.memory_sum / samples;
            entry.memory_max += total.memory_max;
            entry.swap_mean += total.swap_sum / samples;
            entry.cpu_ms += total.ticks * tick_ms;
            entry.processes += total.processes;
        }
        Some((system, usage))
    }
}

fn record_kills(store: &mut Store, owners: &HashMap<u32, Owner>, since: i64) -> Result<()> {
    for kill in kills::since(since)? {
        let owner = owners.get(&kill.pid).cloned().unwrap_or(Owner {
            project: None,
            chat: None,
            program: kill.command,
        });
        store.write_kill(&KilledProcess {
            time: kill.time,
            pid: kill.pid,
            owner,
            resident: kill.resident_bytes,
        })?;
    }
    Ok(())
}

pub fn run(root: &Path, home: PathBuf, database: &Path) -> Result<()> {
    let mut store = Store::open(database)?;
    let mut processes = Processes::new(root.to_owned(), home);
    processes.refresh();
    let mut minute = Minute::new(now().div_euclid(MINUTE) * MINUTE, system::counters(root)?);
    let mut recent: HashMap<u32, Owner> = HashMap::new();
    store.roll_up(now())?;
    loop {
        thread::sleep(Duration::from_secs((SAMPLE_SECONDS - now().rem_euclid(SAMPLE_SECONDS)).unsigned_abs()));
        let time = now();
        let current = time.div_euclid(MINUTE) * MINUTE;
        if current != minute.time {
            let counters = system::counters(root)?;
            let finished = std::mem::replace(&mut minute, Minute::new(current, counters));
            let since = finished.time;
            if let Some((system, usage)) = finished.finish(counters) {
                if system.oom_kills > 0 {
                    record_kills(&mut store, &recent, since)?;
                }
                store.write_minute(&system, &usage)?;
            }
            recent.clear();
            if current % HOUR == 0 {
                store.roll_up(time)?;
            }
        }
        let spent = processes.refresh();
        recent.extend(processes.known.iter().map(|(pid, process)| (*pid, process.owner.clone())));
        minute.add(system::levels(root)?, &processes, spent);
    }
}
