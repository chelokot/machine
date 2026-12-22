use std::process::Command;

use anyhow::{Context, Result};

pub struct Kill {
    pub time: i64,
    pub pid: u32,
    pub command: String,
    pub resident_bytes: u64,
}

pub fn parse(line: &str) -> Option<Kill> {
    let (time, message) = line.split_once(' ')?;
    let (pid, rest) = message.split_once("Killed process ")?.1.split_once(" (")?;
    let (command, rest) = rest.split_once(") total-vm:")?;
    let resident = rest.split_once("anon-rss:")?.1.split_once("kB")?.0;
    Some(Kill {
        time: time.split('.').next()?.parse().ok()?,
        pid: pid.parse().ok()?,
        command: command.to_owned(),
        resident_bytes: resident.parse::<u64>().ok()? * 1024,
    })
}

pub fn since(time: i64) -> Result<Vec<Kill>> {
    let output = Command::new("journalctl")
        .args([
            "--dmesg",
            "--no-pager",
            "--no-hostname",
            "--output=short-unix",
            "--grep=Killed process",
            &format!("--since=@{time}"),
        ])
        .output()
        .context("journalctl is not available")?;
    Ok(String::from_utf8_lossy(&output.stdout).lines().filter_map(parse).collect())
}
