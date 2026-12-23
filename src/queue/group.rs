use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rustix::process::{Pid, Signal, kill_process};

use crate::status::{entries, field};
use crate::usage::now;

const SLICE: &str = "queue.slice";
const SCOPE: &str = "machine-job-";
const MOVE_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_GRACE: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(20);

pub trait Group: Send {
    fn cpu_ms(&self) -> Result<u64>;
    fn memory(&self) -> Result<u64>;
    fn vram(&self) -> u64;
    fn stop_everything_but(&self, keep: u32) -> Result<usize>;
}

pub struct Cgroup {
    path: PathBuf,
}

fn current(pid: u32) -> Result<String> {
    let text = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
    Ok(field(&text, "0", ':')
        .and_then(|rest| rest.strip_prefix(':'))
        .context("the process is not in a version 2 control group")?
        .to_owned())
}

fn at(group: &str) -> Cgroup {
    Cgroup {
        path: Path::new("/sys/fs/cgroup").join(group.trim_start_matches('/')),
    }
}

impl Cgroup {
    pub fn adopt(pid: u32, description: &str) -> Result<Self> {
        let before = current(pid)?;
        if before.rsplit('/').next().is_some_and(|unit| unit.starts_with(SCOPE)) {
            return Ok(at(&before));
        }
        let scope = format!("{SCOPE}{pid}-{}.scope", now());
        let pid_text = pid.to_string();
        let properties: [&[&str]; 4] = [
            &["Description", "s", description],
            &["Slice", "s", SLICE],
            &["CollectMode", "s", "inactive-or-failed"],
            &["PIDs", "au", "1", &pid_text],
        ];
        let output = Command::new("busctl")
            .args(["--user", "--", "call", "org.freedesktop.systemd1", "/org/freedesktop/systemd1"])
            .args(["org.freedesktop.systemd1.Manager", "StartTransientUnit", "ssa(sv)a(sa(sv))"])
            .args([&scope, "fail", &properties.len().to_string()])
            .args(properties.concat())
            .arg("0")
            .output()
            .context("busctl is not available")?;
        if !output.status.success() {
            bail!("systemd did not create {scope}: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        let deadline = Instant::now() + MOVE_TIMEOUT;
        loop {
            let group = current(pid)?;
            if group.ends_with(&scope) {
                return Ok(at(&group));
            }
            if Instant::now() > deadline {
                bail!("process {pid} did not move to {scope}");
            }
            thread::sleep(POLL);
        }
    }

    fn pids(&self) -> Result<Vec<u32>> {
        Ok(fs::read_to_string(self.path.join("cgroup.procs"))?
            .lines()
            .map(str::parse)
            .collect::<Result<_, _>>()?)
    }

    fn signal(&self, keep: u32, signal: Signal) -> Result<usize> {
        let others: Vec<u32> = self.pids()?.into_iter().filter(|pid| *pid != keep).collect();
        for pid in &others {
            if let Some(pid) = Pid::from_raw(i32::try_from(*pid)?) {
                let _ = kill_process(pid, signal);
            }
        }
        Ok(others.len())
    }
}

impl Group for Cgroup {
    fn cpu_ms(&self) -> Result<u64> {
        let stat = fs::read_to_string(self.path.join("cpu.stat"))?;
        let microseconds: u64 = field(&stat, "usage_usec", ' ').context("cpu.stat has no usage_usec")?.parse()?;
        Ok(microseconds / 1000)
    }

    fn memory(&self) -> Result<u64> {
        let stat = fs::read_to_string(self.path.join("memory.stat"))?;
        let bytes = |key: &str| -> Result<u64> { Ok(field(&stat, key, ' ').with_context(|| format!("memory.stat has no {key}"))?.parse()?) };
        let swapped: u64 = fs::read_to_string(self.path.join("memory.swap.current"))?.trim().parse()?;
        Ok(bytes("anon")? + bytes("shmem")? + swapped)
    }

    fn vram(&self) -> u64 {
        self.pids()
            .unwrap_or_default()
            .iter()
            .flat_map(|pid| entries(&Path::new("/sys/class/kfd/kfd/proc").join(pid.to_string())))
            .filter(|path| path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("vram_")))
            .filter_map(|path| fs::read_to_string(path).ok()?.trim().parse::<u64>().ok())
            .sum()
    }

    fn stop_everything_but(&self, keep: u32) -> Result<usize> {
        let stopped = self.signal(keep, Signal::TERM)?;
        let deadline = Instant::now() + STOP_GRACE;
        while Instant::now() < deadline && self.pids()?.iter().any(|pid| *pid != keep) {
            thread::sleep(POLL);
        }
        self.signal(keep, Signal::KILL)?;
        Ok(stopped)
    }
}
