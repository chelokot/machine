use std::env;
use std::ffi::{c_int, c_uint, c_void};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use libloading::{Library, Symbol};

use super::words::{bytes, duration};
use crate::status::disks;
use crate::usage::now;

const CHECK_EVERY: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const PROBE_POLL: Duration = Duration::from_millis(100);
const PROBE_BYTES: usize = 64 * 1024 * 1024;
const LOW_DISK_PERCENT: u64 = 5;
const KERNEL_ERRORS: &str = "BTRFS error|EXT4-fs error|XFS.*[Cc]orruption|I/O error|Hardware Error";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gpu {
    Unchecked,
    Works,
    HungSince(i64),
}

#[derive(Clone, Debug)]
pub struct Health {
    pub gpu: Gpu,
    pub problems: Vec<String>,
}

pub struct Watch {
    current: Mutex<Health>,
}

pub fn probe(library: &Path) -> Result<()> {
    let succeeded = |call: &str, code: c_int| if code == 0 { Ok(()) } else { bail!("{call} returned {code}") };
    unsafe {
        let hip = Library::new(library)?;
        let start: Symbol<unsafe extern "C" fn(c_uint) -> c_int> = hip.get(b"hipInit")?;
        let allocate: Symbol<unsafe extern "C" fn(*mut *mut c_void, usize) -> c_int> = hip.get(b"hipMalloc")?;
        let fill: Symbol<unsafe extern "C" fn(*mut c_void, c_int, usize) -> c_int> = hip.get(b"hipMemset")?;
        let finish: Symbol<unsafe extern "C" fn() -> c_int> = hip.get(b"hipDeviceSynchronize")?;
        let mut memory = std::ptr::null_mut();
        succeeded("hipInit", start(0))?;
        succeeded("hipMalloc", allocate(&mut memory, PROBE_BYTES))?;
        succeeded("hipMemset", fill(memory, 0, PROBE_BYTES))?;
        succeeded("hipDeviceSynchronize", finish())
    }
}

fn finished(child: &mut Child, timeout: Duration) -> Result<Option<bool>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status.success()));
        }
        if Instant::now() > deadline {
            return Ok(None);
        }
        thread::sleep(PROBE_POLL);
    }
}

fn check_gpu(library: &Path, stuck: &mut Option<Child>, before: Gpu) -> Result<Gpu> {
    let hung = match before {
        Gpu::HungSince(_) => before,
        _ => Gpu::HungSince(now()),
    };
    if let Some(child) = stuck {
        if child.try_wait()?.is_none() {
            return Ok(hung);
        }
        *stuck = None;
    }
    let mut child = Command::new(env::current_exe()?)
        .arg("probe-gpu")
        .arg(library)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()?;
    match finished(&mut child, PROBE_TIMEOUT)? {
        Some(true) => Ok(Gpu::Works),
        Some(false) => Ok(hung),
        None => {
            child.kill()?;
            *stuck = Some(child);
            Ok(hung)
        }
    }
}

fn disk_problems(root: &Path, home: &Path) -> Result<Vec<String>> {
    Ok(disks(root)?
        .into_iter()
        .filter(|disk| disk.filesystem != "vfat" && disk.available_bytes * 100 < disk.total_bytes * LOW_DISK_PERCENT)
        .map(|disk| {
            let mount = disk
                .mounts
                .iter()
                .filter(|mount| home.starts_with(mount))
                .max_by_key(|mount| mount.len())
                .unwrap_or(&disk.mounts[0]);
            format!("{mount} has only {} of {} free", bytes(disk.available_bytes), bytes(disk.total_bytes))
        })
        .collect())
}

pub fn kernel_problems(succeeded: bool, output: &str, error: &str) -> Vec<String> {
    let lines: Vec<&str> = output.lines().filter(|line| !line.starts_with("-- ")).collect();
    match lines.last() {
        Some(last) => vec![format!(
            "the kernel reported {} storage or hardware errors since boot, the last one: {last}",
            lines.len()
        )],
        None if succeeded || error.trim().is_empty() => Vec::new(),
        None => vec![format!("the system journal cannot be read: {}", error.trim())],
    }
}

fn kernel() -> Result<Vec<String>> {
    let output = Command::new("journalctl")
        .args(["--dmesg", "--boot", "--priority=err", "--output=cat", "--no-pager", "--grep", KERNEL_ERRORS])
        .output()?;
    Ok(kernel_problems(
        output.status.success(),
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
    ))
}

impl Health {
    pub fn texts(&self, now: i64) -> Vec<String> {
        let gpu = match self.gpu {
            Gpu::HungSince(since) => Some(format!(
                "GPU compute has been hung for {}: do not start GPU work and do not diagnose it again, it needs a reboot or a GPU reset, which is the operator's decision",
                duration(now - since)
            )),
            Gpu::Unchecked | Gpu::Works => None,
        };
        gpu.into_iter().chain(self.problems.iter().cloned()).collect()
    }
}

impl Default for Watch {
    fn default() -> Self {
        Self {
            current: Mutex::new(Health {
                gpu: Gpu::Unchecked,
                problems: Vec::new(),
            }),
        }
    }
}

impl Watch {
    pub fn read(&self) -> Health {
        self.current.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn set(&self, health: Health) {
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = health;
    }

    pub fn run(&self, root: &Path, home: &Path, hip: Option<PathBuf>) {
        let mut stuck = None;
        loop {
            let before = self.read().gpu;
            let gpu = hip.as_deref().map_or(Ok(Gpu::Unchecked), |library| check_gpu(library, &mut stuck, before));
            let problems = disk_problems(root, home).and_then(|disks| Ok([disks, kernel()?].concat()));
            match (gpu, problems) {
                (Ok(gpu), Ok(problems)) => self.set(Health { gpu, problems }),
                (Err(error), _) | (_, Err(error)) => eprintln!("machine: cannot check health: {error:#}"),
            }
            thread::sleep(CHECK_EVERY);
        }
    }
}
