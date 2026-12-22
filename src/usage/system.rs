use std::collections::HashSet;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

use crate::status::{entries, field, kilobytes, read, read_number, unescape_mount};

#[derive(Clone, Copy, Default)]
pub struct Counters {
    pub cpu_total_ticks: u64,
    pub cpu_idle_ticks: u64,
    pub cpu_stall_us: u64,
    pub memory_stall_us: u64,
    pub memory_full_stall_us: u64,
    pub io_stall_us: u64,
    pub swap_in_bytes: u64,
    pub refault_bytes: u64,
    pub oom_kills: u64,
}

impl Counters {
    pub fn since(self, before: Self) -> Self {
        Self {
            cpu_total_ticks: self.cpu_total_ticks.saturating_sub(before.cpu_total_ticks),
            cpu_idle_ticks: self.cpu_idle_ticks.saturating_sub(before.cpu_idle_ticks),
            cpu_stall_us: self.cpu_stall_us.saturating_sub(before.cpu_stall_us),
            memory_stall_us: self.memory_stall_us.saturating_sub(before.memory_stall_us),
            memory_full_stall_us: self.memory_full_stall_us.saturating_sub(before.memory_full_stall_us),
            io_stall_us: self.io_stall_us.saturating_sub(before.io_stall_us),
            swap_in_bytes: self.swap_in_bytes.saturating_sub(before.swap_in_bytes),
            refault_bytes: self.refault_bytes.saturating_sub(before.refault_bytes),
            oom_kills: self.oom_kills.saturating_sub(before.oom_kills),
        }
    }
}

#[derive(Clone, Copy)]
pub struct Levels {
    pub memory_total_bytes: u64,
    pub memory_available_bytes: u64,
    pub swap_used_bytes: u64,
    pub swap_resident_bytes: u64,
    pub tmpfs_bytes: u64,
    pub gpu_busy_percent: Option<f64>,
    pub vram_used_bytes: Option<u64>,
}

impl Levels {
    pub fn demand_bytes(&self) -> u64 {
        (self.memory_total_bytes + self.swap_used_bytes).saturating_sub(self.memory_available_bytes + self.swap_resident_bytes)
    }
}

fn stall(root: &Path, resource: &str, kind: &str) -> Result<u64> {
    let text = read(&root.join("proc/pressure").join(resource))?;
    text.lines()
        .find(|line| line.starts_with(kind))
        .and_then(|line| line.rsplit_once("total=")?.1.parse().ok())
        .with_context(|| format!("proc/pressure/{resource} has no {kind} total"))
}

pub fn counters(root: &Path) -> Result<Counters> {
    let stat = read(&root.join("proc/stat"))?;
    let ticks: Vec<u64> = stat
        .lines()
        .next()
        .context("proc/stat is empty")?
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(str::parse)
        .collect::<Result<_, _>>()?;
    let [_, _, _, idle, waiting, ..] = ticks[..] else {
        anyhow::bail!("proc/stat has fewer than five counters")
    };
    let vmstat = read(&root.join("proc/vmstat"))?;
    let events = |key: &str| -> Result<u64> { Ok(field(&vmstat, key, ' ').with_context(|| format!("{key} is missing from vmstat"))?.parse()?) };
    let page = rustix::param::page_size() as u64;
    Ok(Counters {
        cpu_total_ticks: ticks.iter().sum(),
        cpu_idle_ticks: idle + waiting,
        cpu_stall_us: stall(root, "cpu", "some")?,
        memory_stall_us: stall(root, "memory", "some")?,
        memory_full_stall_us: stall(root, "memory", "full")?,
        io_stall_us: stall(root, "io", "some")?,
        swap_in_bytes: events("pswpin")? * page,
        refault_bytes: (events("workingset_refault_anon")? + events("workingset_refault_file")?) * page,
        oom_kills: events("oom_kill")?,
    })
}

fn tmpfs(root: &Path) -> Result<u64> {
    let mut devices = HashSet::new();
    let mut used = 0;
    for line in read(&root.join("proc/mounts"))?.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [_, mount, "tmpfs", ..] = fields[..] else { continue };
        let mount = unescape_mount(mount);
        let (Ok(identity), Ok(usage)) = (rustix::fs::stat(mount.as_str()), rustix::fs::statvfs(mount.as_str())) else {
            continue;
        };
        if devices.insert(identity.st_dev) {
            used += (usage.f_blocks - usage.f_bfree) * usage.f_frsize;
        }
    }
    Ok(used)
}

pub fn levels(root: &Path) -> Result<Levels> {
    let meminfo = read(&root.join("proc/meminfo"))?;
    let cards: Vec<_> = entries(&root.join("sys/class/drm")).into_iter().map(|card| card.join("device")).collect();
    Ok(Levels {
        memory_total_bytes: kilobytes(&meminfo, "MemTotal")?,
        memory_available_bytes: kilobytes(&meminfo, "MemAvailable")?,
        swap_used_bytes: kilobytes(&meminfo, "SwapTotal")? - kilobytes(&meminfo, "SwapFree")?,
        swap_resident_bytes: entries(&root.join("sys/block"))
            .iter()
            .filter_map(|device| fs::read_to_string(device.join("mm_stat")).ok()?.split_whitespace().nth(2)?.parse::<u64>().ok())
            .sum(),
        tmpfs_bytes: tmpfs(root)?,
        gpu_busy_percent: cards.iter().find_map(|device| read_number(&device.join("gpu_busy_percent"))),
        vram_used_bytes: cards.iter().find_map(|device| read_number(&device.join("mem_info_vram_used"))),
    })
}
