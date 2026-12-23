use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

const TOP_PROCESSES: usize = 5;
const CPU_SENSORS: [&str; 3] = ["k10temp", "coretemp", "zenpower"];

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub system: System,
    pub cpu: Cpu,
    pub memory: Memory,
    pub disks: Vec<Disk>,
    pub gpus: Vec<Gpu>,
    pub batteries: Vec<Battery>,
    pub top_cpu: Vec<Process>,
    pub top_memory: Vec<Process>,
    pub container: Option<Container>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct System {
    pub hostname: String,
    pub os: Option<String>,
    pub kernel: String,
    pub uptime_seconds: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Cpu {
    pub model: String,
    pub threads: usize,
    pub load: [f64; 3],
    pub usage_percent: f64,
    pub temperature_celsius: Option<f64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Memory {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub swap_total_bytes: u64,
    pub swap_free_bytes: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Disk {
    pub device: String,
    pub filesystem: String,
    pub mounts: Vec<String>,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Gpu {
    pub slot: String,
    pub pci_id: String,
    pub driver: String,
    pub name: Option<String>,
    pub busy_percent: Option<f64>,
    pub vram_used_bytes: Option<u64>,
    pub vram_total_bytes: Option<u64>,
    pub temperature_celsius: Option<f64>,
    pub power_watts: Option<f64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Battery {
    pub name: String,
    pub capacity_percent: u8,
    pub status: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Process {
    pub pid: u32,
    pub name: String,
    pub cpu_percent: f64,
    pub memory_bytes: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Container {
    pub name: String,
    pub state: String,
    pub image: String,
    pub started_at: String,
}

struct Ticks {
    total: u64,
    idle: u64,
    processes: BTreeMap<u32, (String, u64, u64)>,
}

pub(crate) fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))
}

pub(crate) fn read_number<T: std::str::FromStr>(path: &Path) -> Option<T> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

pub(crate) fn field<'a>(text: &'a str, key: &str, separator: char) -> Option<&'a str> {
    text.lines()
        .find_map(|line| line.split_once(separator).filter(|(name, _)| name.trim() == key).map(|(_, value)| value.trim()))
}

pub(crate) fn kilobytes(meminfo: &str, key: &str) -> Result<u64> {
    let value = field(meminfo, key, ':').with_context(|| format!("{key} is missing from meminfo"))?;
    Ok(value.trim_end_matches(" kB").parse::<u64>()? * 1024)
}

pub(crate) fn entries(directory: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = fs::read_dir(directory)
        .map(|entries| entries.filter_map(|entry| entry.ok().map(|entry| entry.path())).collect())
        .unwrap_or_default();
    paths.sort();
    paths
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

fn ticks(root: &Path, page_size: u64) -> Result<Ticks> {
    let stat = read(&root.join("proc/stat"))?;
    let values: Vec<u64> = stat
        .lines()
        .next()
        .context("proc/stat is empty")?
        .split_whitespace()
        .skip(1)
        .map(str::parse)
        .collect::<Result<_, _>>()?;
    let processes = entries(&root.join("proc"))
        .into_iter()
        .filter_map(|path| {
            let pid: u32 = file_name(&path).parse().ok()?;
            let stat = fs::read_to_string(path.join("stat")).ok()?;
            let (head, tail) = stat.rsplit_once(')')?;
            let name = head.split_once('(')?.1.to_owned();
            let fields: Vec<&str> = tail.split_whitespace().collect();
            let busy = fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?;
            let resident = fields.get(21)?.parse::<u64>().ok()? * page_size;
            Some((pid, (name, busy, resident)))
        })
        .collect();
    Ok(Ticks {
        total: values.iter().sum(),
        idle: values.get(3).copied().unwrap_or_default() + values.get(4).copied().unwrap_or_default(),
        processes,
    })
}

fn cpu(root: &Path, before: &Ticks, after: &Ticks) -> Result<Cpu> {
    let cpuinfo = read(&root.join("proc/cpuinfo"))?;
    let load: Vec<f64> = read(&root.join("proc/loadavg"))?
        .split_whitespace()
        .take(3)
        .map(str::parse)
        .collect::<Result<_, _>>()?;
    let [one, five, fifteen] = load[..] else {
        bail!("proc/loadavg has fewer than three averages")
    };
    let elapsed = after.total.saturating_sub(before.total);
    let idle = after.idle.saturating_sub(before.idle);
    let temperature = entries(&root.join("sys/class/hwmon"))
        .into_iter()
        .find(|hwmon| fs::read_to_string(hwmon.join("name")).is_ok_and(|name| CPU_SENSORS.contains(&name.trim())))
        .and_then(|hwmon| read_number::<f64>(&hwmon.join("temp1_input")))
        .map(|millidegrees| millidegrees / 1000.0);
    Ok(Cpu {
        model: field(&cpuinfo, "model name", ':').unwrap_or_default().to_owned(),
        threads: cpuinfo.lines().filter(|line| line.starts_with("processor")).count(),
        load: [one, five, fifteen],
        usage_percent: if elapsed == 0 {
            0.0
        } else {
            100.0 * (elapsed - idle) as f64 / elapsed as f64
        },
        temperature_celsius: temperature,
    })
}

fn processes(before: &Ticks, after: &Ticks, threads: usize) -> Vec<Process> {
    let per_core = after.total.saturating_sub(before.total) as f64 / threads.max(1) as f64;
    after
        .processes
        .iter()
        .map(|(pid, (name, busy, resident))| {
            let spent = busy.saturating_sub(before.processes.get(pid).map_or(*busy, |(_, busy, _)| *busy));
            Process {
                pid: *pid,
                name: name.clone(),
                cpu_percent: if per_core == 0.0 { 0.0 } else { 100.0 * spent as f64 / per_core },
                memory_bytes: *resident,
            }
        })
        .collect()
}

fn top(processes: &[Process], key: impl Fn(&Process) -> f64) -> Vec<Process> {
    let mut sorted = processes.to_vec();
    sorted.sort_by(|left, right| key(right).total_cmp(&key(left)));
    sorted.truncate(TOP_PROCESSES);
    sorted
}

pub(crate) fn unescape_mount(path: &str) -> String {
    let mut result = Vec::new();
    let bytes = path.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\'
            && let Some(code) = path.get(index + 1..index + 4).and_then(|digits| u8::from_str_radix(digits, 8).ok())
        {
            result.push(code);
            index += 4;
        } else {
            result.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&result).into_owned()
}

pub(crate) fn disks(root: &Path) -> Result<Vec<Disk>> {
    let mut disks: Vec<Disk> = Vec::new();
    for line in read(&root.join("proc/mounts"))?.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [device, mount, filesystem, ..] = fields[..] else { continue };
        if !device.starts_with("/dev/") {
            continue;
        }
        let mount = unescape_mount(mount);
        if let Some(disk) = disks.iter_mut().find(|disk| disk.device == device) {
            disk.mounts.push(mount);
            continue;
        }
        let Ok(usage) = rustix::fs::statvfs(mount.as_str()) else { continue };
        disks.push(Disk {
            device: device.to_owned(),
            filesystem: filesystem.to_owned(),
            mounts: vec![mount],
            total_bytes: usage.f_blocks * usage.f_frsize,
            used_bytes: (usage.f_blocks - usage.f_bfree) * usage.f_frsize,
            available_bytes: usage.f_bavail * usage.f_frsize,
        });
    }
    Ok(disks)
}

struct NvidiaReading {
    name: String,
    busy_percent: Option<f64>,
    vram_used_bytes: Option<u64>,
    vram_total_bytes: Option<u64>,
    temperature_celsius: Option<f64>,
    power_watts: Option<f64>,
}

fn nvidia() -> BTreeMap<String, NvidiaReading> {
    let Ok(output) = Command::new("nvidia-smi")
        .args([
            "--query-gpu=pci.bus_id,name,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw",
            "--format=csv,noheader,nounits",
        ])
        .output()
    else {
        return BTreeMap::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let values: Vec<&str> = line.split(',').map(str::trim).collect();
            let [bus, name, busy, used, total, temperature, power] = values[..] else {
                return None;
            };
            let mebibytes = |value: &str| value.parse::<u64>().ok().map(|value| value * 1024 * 1024);
            let slot = bus.rsplit_once(':').map(|(domain_bus, function)| {
                let bus = domain_bus.rsplit_once(':').map_or(domain_bus, |(_, bus)| bus);
                format!("{bus}:{function}").to_lowercase()
            })?;
            Some((
                slot,
                NvidiaReading {
                    name: name.to_owned(),
                    busy_percent: busy.parse().ok(),
                    vram_used_bytes: mebibytes(used),
                    vram_total_bytes: mebibytes(total),
                    temperature_celsius: temperature.parse().ok(),
                    power_watts: power.parse().ok(),
                },
            ))
        })
        .collect()
}

pub(crate) fn gpus(root: &Path) -> Vec<Gpu> {
    let mut nvidia_readings = None;
    entries(&root.join("sys/class/drm"))
        .into_iter()
        .filter(|card| file_name(card).strip_prefix("card").is_some_and(|number| number.parse::<u32>().is_ok()))
        .filter_map(|card| {
            let device = fs::canonicalize(card.join("device")).ok()?;
            let slot = file_name(&device);
            let id = |name: &str| {
                fs::read_to_string(device.join(name))
                    .ok()
                    .map(|value| value.trim().trim_start_matches("0x").to_owned())
            };
            let driver = fs::read_link(device.join("driver")).map(|path| file_name(&path)).unwrap_or_default();
            let hwmon = entries(&device.join("hwmon")).into_iter().next();
            let sensor = |name: &str| hwmon.as_ref().and_then(|hwmon| read_number::<f64>(&hwmon.join(name)));
            let mut gpu = Gpu {
                pci_id: format!("{}:{}", id("vendor")?, id("device")?),
                driver,
                name: None,
                busy_percent: read_number(&device.join("gpu_busy_percent")),
                vram_used_bytes: read_number(&device.join("mem_info_vram_used")),
                vram_total_bytes: read_number(&device.join("mem_info_vram_total")),
                temperature_celsius: sensor("temp1_input").map(|millidegrees| millidegrees / 1000.0),
                power_watts: sensor("power1_average").or_else(|| sensor("power1_input")).map(|microwatts| microwatts / 1e6),
                slot,
            };
            if gpu.driver == "nvidia"
                && let Some(reading) = nvidia_readings
                    .get_or_insert_with(nvidia)
                    .remove(gpu.slot.split_once(':').map_or(gpu.slot.as_str(), |(_, rest)| rest))
            {
                gpu.name = Some(reading.name);
                gpu.busy_percent = reading.busy_percent;
                gpu.vram_used_bytes = reading.vram_used_bytes;
                gpu.vram_total_bytes = reading.vram_total_bytes;
                gpu.temperature_celsius = reading.temperature_celsius;
                gpu.power_watts = reading.power_watts;
            }
            Some(gpu)
        })
        .collect()
}

fn batteries(root: &Path) -> Vec<Battery> {
    entries(&root.join("sys/class/power_supply"))
        .into_iter()
        .filter(|supply| fs::read_to_string(supply.join("type")).is_ok_and(|kind| kind.trim() == "Battery"))
        .filter_map(|supply| {
            Some(Battery {
                name: file_name(&supply),
                capacity_percent: read_number(&supply.join("capacity"))?,
                status: fs::read_to_string(supply.join("status")).ok()?.trim().to_owned(),
            })
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Inspected {
    image_name: String,
    state: InspectedState,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InspectedState {
    status: String,
    started_at: String,
}

fn container(name: &str) -> Option<Container> {
    let output = Command::new("podman").args(["container", "inspect", name]).output().ok()?;
    let [inspected]: [Inspected; 1] = serde_json::from_slice(&output.stdout).ok()?;
    Some(Container {
        name: name.to_owned(),
        state: inspected.state.status,
        image: inspected.image_name,
        started_at: inspected.state.started_at,
    })
}

pub fn snapshot(root: &Path, sample: Duration, container_name: Option<&str>) -> Result<Snapshot> {
    let page_size = rustix::param::page_size() as u64;
    let before = ticks(root, page_size)?;
    thread::sleep(sample);
    let after = ticks(root, page_size)?;
    let meminfo = read(&root.join("proc/meminfo"))?;
    let cpu = cpu(root, &before, &after)?;
    let processes = processes(&before, &after, cpu.threads);
    Ok(Snapshot {
        system: System {
            hostname: read(&root.join("proc/sys/kernel/hostname"))?.trim().to_owned(),
            os: fs::read_to_string(root.join("etc/os-release"))
                .ok()
                .and_then(|release| field(&release, "PRETTY_NAME", '=').map(|name| name.trim_matches('"').to_owned())),
            kernel: read(&root.join("proc/sys/kernel/osrelease"))?.trim().to_owned(),
            uptime_seconds: read(&root.join("proc/uptime"))?
                .split_whitespace()
                .next()
                .context("proc/uptime is empty")?
                .parse::<f64>()? as u64,
        },
        memory: Memory {
            total_bytes: kilobytes(&meminfo, "MemTotal")?,
            available_bytes: kilobytes(&meminfo, "MemAvailable")?,
            swap_total_bytes: kilobytes(&meminfo, "SwapTotal")?,
            swap_free_bytes: kilobytes(&meminfo, "SwapFree")?,
        },
        disks: disks(root)?,
        gpus: gpus(root),
        batteries: batteries(root),
        top_cpu: top(&processes, |process| process.cpu_percent),
        top_memory: top(&processes, |process| process.memory_bytes as f64),
        container: container_name.and_then(container),
        cpu,
    })
}
