use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};

use super::store::MINUTE;

const BUCKETS: i64 = 240;
const SERIES: usize = 8;
const RANKED: usize = 25;
const GIBIBYTE: f64 = 1024.0 * 1024.0 * 1024.0;
const SIZES_GIB: [u64; 4] = [32, 64, 96, 128];

const OWNER: &str = "CASE WHEN usage.project = 0 THEN program.name ELSE project.name END";
const JOINED: &str = "usage JOIN names project ON project.id = usage.project JOIN names chat ON chat.id = usage.chat
    JOIN names program ON program.id = usage.program";

#[derive(Clone, Copy)]
pub struct Period {
    pub from: i64,
    pub to: i64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Point {
    pub time: i64,
    pub memory_total: u64,
    pub demand_mean: u64,
    pub demand_max: u64,
    pub tmpfs: u64,
    pub swap_used: u64,
    pub cpu_percent: f64,
    pub cpu_stall_percent: f64,
    pub memory_stall_percent: f64,
    pub io_stall_percent: f64,
    pub gpu_percent: Option<f64>,
    pub vram_used: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub seconds: i64,
    pub memory_total: u64,
    pub demand_median: u64,
    pub demand_p95: u64,
    pub demand_max: u64,
    pub tmpfs_max: u64,
    pub over: Vec<Over>,
    pub cpu_stall_seconds: f64,
    pub memory_stall_seconds: f64,
    pub io_stall_seconds: f64,
    pub swap_in: u64,
    pub refault: u64,
    pub oom_kills: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Over {
    pub gibibytes: u64,
    pub share: f64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Series {
    pub name: String,
    pub memory: BTreeMap<i64, u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ranked {
    pub name: String,
    pub title: Option<String>,
    pub project: Option<String>,
    pub memory_mean: u64,
    pub memory_max: u64,
    pub cpu_hours: f64,
    pub active_seconds: i64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KillRow {
    pub time: i64,
    pub program: String,
    pub project: Option<String>,
    pub chat: Option<String>,
    pub title: Option<String>,
    pub resident: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    pub machine: String,
    pub from: i64,
    pub to: i64,
    pub bucket: i64,
    pub summary: Summary,
    pub timeline: Vec<Point>,
    pub series: Vec<Series>,
    pub projects: Vec<Ranked>,
    pub chats: Vec<Ranked>,
    pub programs: Vec<Ranked>,
    pub kills: Vec<KillRow>,
}

pub fn open(path: &std::path::Path) -> Result<Connection> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("cannot read {}, is machine observe running?", path.display()))?;
    connection.busy_timeout(std::time::Duration::from_secs(10))?;
    Ok(connection)
}

fn known(name: String) -> Option<String> {
    (!name.is_empty()).then_some(name)
}

fn summary(connection: &Connection, period: Period) -> Result<Summary> {
    let mut statement = connection.prepare("SELECT demand_max, span, memory_total FROM system WHERE time >= ?1 AND time < ?2 ORDER BY demand_max")?;
    let demands: Vec<(u64, i64, u64)> = statement
        .query_map([period.from, period.to], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<Result<_, _>>()?;
    let seconds: i64 = demands.iter().map(|(_, span, _)| span).sum();
    if seconds == 0 {
        bail!("nothing was recorded in this period");
    }
    let quantile = |share: f64| {
        let mut passed = 0;
        demands
            .iter()
            .find(|(_, span, _)| {
                passed += span;
                passed as f64 >= share * seconds as f64
            })
            .map_or(0, |(demand, _, _)| *demand)
    };
    let over = SIZES_GIB
        .into_iter()
        .map(|gibibytes| Over {
            gibibytes,
            share: demands
                .iter()
                .filter(|(demand, _, _)| *demand > gibibytes * GIBIBYTE as u64)
                .map(|(_, span, _)| span)
                .sum::<i64>() as f64
                / seconds as f64,
        })
        .collect();
    Ok(connection.query_row(
        "SELECT max(tmpfs), sum(cpu_stall_ms), sum(memory_stall_ms), sum(io_stall_ms), sum(swap_in), sum(refault), sum(oom_kills)
         FROM system WHERE time >= ?1 AND time < ?2",
        [period.from, period.to],
        |row| {
            Ok(Summary {
                seconds,
                memory_total: demands.iter().map(|(_, _, total)| *total).max().unwrap_or_default(),
                demand_median: quantile(0.5),
                demand_p95: quantile(0.95),
                demand_max: quantile(1.0),
                over,
                tmpfs_max: row.get(0)?,
                cpu_stall_seconds: row.get::<_, f64>(1)? / 1000.0,
                memory_stall_seconds: row.get::<_, f64>(2)? / 1000.0,
                io_stall_seconds: row.get::<_, f64>(3)? / 1000.0,
                swap_in: row.get(4)?,
                refault: row.get(5)?,
                oom_kills: row.get(6)?,
            })
        },
    )?)
}

fn timeline(connection: &Connection, period: Period, bucket: i64) -> Result<Vec<Point>> {
    let mut statement = connection.prepare(
        "SELECT time - time % ?3 AS moment, max(memory_total), CAST(avg(demand_mean) AS INTEGER), max(demand_max), max(tmpfs), max(swap_used),
                avg(cpu_percent), sum(cpu_stall_ms) / 10.0 / sum(span), sum(memory_stall_ms) / 10.0 / sum(span),
                sum(io_stall_ms) / 10.0 / sum(span), avg(gpu_percent), max(vram_used)
         FROM system WHERE time >= ?1 AND time < ?2 GROUP BY moment ORDER BY moment",
    )?;
    let points = statement.query_map([period.from, period.to, bucket], |row| {
        Ok(Point {
            time: row.get(0)?,
            memory_total: row.get(1)?,
            demand_mean: row.get(2)?,
            demand_max: row.get(3)?,
            tmpfs: row.get(4)?,
            swap_used: row.get(5)?,
            cpu_percent: row.get(6)?,
            cpu_stall_percent: row.get(7)?,
            memory_stall_percent: row.get(8)?,
            io_stall_percent: row.get(9)?,
            gpu_percent: row.get(10)?,
            vram_used: row.get(11)?,
        })
    })?;
    Ok(points.collect::<Result<_, _>>()?)
}

fn series(connection: &Connection, period: Period, bucket: i64) -> Result<Vec<Series>> {
    let mut statement = connection.prepare(&format!(
        "SELECT {OWNER} AS owner, time - time % ?3 AS moment, sum(memory_mean * span) FROM {JOINED}
         WHERE time >= ?1 AND time < ?2 GROUP BY owner, moment"
    ))?;
    let mut spans = connection.prepare("SELECT time - time % ?3 AS moment, sum(span) FROM system WHERE time >= ?1 AND time < ?2 GROUP BY moment")?;
    let spans: HashMap<i64, i64> = spans
        .query_map([period.from, period.to, bucket], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut owners: HashMap<String, BTreeMap<i64, u64>> = HashMap::new();
    let mut rows = statement.query([period.from, period.to, bucket])?;
    while let Some(row) = rows.next()? {
        let moment: i64 = row.get(1)?;
        let Some(span) = spans.get(&moment) else { continue };
        owners
            .entry(row.get(0)?)
            .or_default()
            .insert(moment, (row.get::<_, i64>(2)? / span).unsigned_abs());
    }
    let mut series: Vec<Series> = owners.into_iter().map(|(name, memory)| Series { name, memory }).collect();
    series.sort_by_key(|series| std::cmp::Reverse(series.memory.values().sum::<u64>()));
    let mut rest = Series {
        name: "other".to_owned(),
        memory: BTreeMap::new(),
    };
    for dropped in series.split_off(series.len().min(SERIES - 1)) {
        for (moment, memory) in dropped.memory {
            *rest.memory.entry(moment).or_default() += memory;
        }
    }
    series.push(rest);
    Ok(series)
}

fn ranked(connection: &Connection, period: Period, name: &str, condition: &str, titles: &HashMap<String, String>) -> Result<Vec<Ranked>> {
    let mut statement = connection.prepare(&format!(
        "SELECT name, sum(memory * span) / sum(span), max(peak), sum(cpu) / 3600000.0, sum(span), max(project) FROM (
             SELECT {name} AS name, time, span, sum(memory_mean) AS memory, sum(memory_max) AS peak, sum(cpu_ms) AS cpu, max(project.name) AS project
             FROM {JOINED} WHERE time >= ?1 AND time < ?2 AND {condition} GROUP BY 1, time
         ) GROUP BY name ORDER BY sum(memory * span) DESC LIMIT ?3"
    ))?;
    let rows = statement.query_map(params![period.from, period.to, RANKED], |row| {
        let name: String = row.get(0)?;
        Ok(Ranked {
            title: titles.get(&name).cloned(),
            name,
            memory_mean: row.get(1)?,
            memory_max: row.get(2)?,
            cpu_hours: row.get(3)?,
            active_seconds: row.get(4)?,
            project: known(row.get(5)?),
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn kills(connection: &Connection, period: Period, titles: &HashMap<String, String>) -> Result<Vec<KillRow>> {
    let mut statement = connection.prepare(
        "SELECT time, program.name, project.name, chat.name, resident FROM kills JOIN names project ON project.id = kills.project
         JOIN names chat ON chat.id = kills.chat JOIN names program ON program.id = kills.program
         WHERE time >= ?1 AND time < ?2 ORDER BY time DESC",
    )?;
    let rows = statement.query_map([period.from, period.to], |row| {
        let chat = known(row.get(3)?);
        Ok(KillRow {
            time: row.get(0)?,
            program: row.get(1)?,
            project: known(row.get(2)?),
            title: chat.as_ref().and_then(|chat| titles.get(chat).cloned()),
            chat,
            resident: row.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

impl View {
    pub fn read(connection: &Connection, machine: String, period: Period, titles: &HashMap<String, String>) -> Result<Self> {
        let minutes = (period.to - period.from) / BUCKETS / MINUTE;
        let bucket = (minutes + 1) * MINUTE;
        Ok(Self {
            machine,
            from: period.from,
            to: period.to,
            bucket,
            summary: summary(connection, period)?,
            timeline: timeline(connection, period, bucket)?,
            series: series(connection, period, bucket)?,
            projects: ranked(connection, period, OWNER, "1", titles)?,
            chats: ranked(connection, period, "chat.name", "usage.chat != 0", titles)?,
            programs: ranked(connection, period, "program.name", "1", titles)?,
            kills: kills(connection, period, titles)?,
        })
    }

    pub fn fill_titles(&mut self, titles: &HashMap<String, String>) {
        for chat in &mut self.chats {
            chat.title = chat.title.take().or_else(|| titles.get(&chat.name).cloned());
        }
        for kill in &mut self.kills {
            kill.title = kill.title.take().or_else(|| titles.get(kill.chat.as_ref()?).cloned());
        }
    }

    pub fn text(&self) -> String {
        let gib = |bytes: u64| bytes as f64 / GIBIBYTE;
        let summary = &self.summary;
        let hours = summary.seconds as f64 / 3600.0;
        let share = |seconds: f64| 100.0 * seconds / summary.seconds as f64;
        let mut text = format!(
            "{}: {hours:.1} h recorded, {:.0} GiB RAM\n\nMemory needed   median {:.1}, p95 {:.1}, max {:.1} GiB (/tmp and other tmpfs up to {:.1})\n",
            self.machine,
            gib(summary.memory_total),
            gib(summary.demand_median),
            gib(summary.demand_p95),
            gib(summary.demand_max),
            gib(summary.tmpfs_max),
        );
        let over: Vec<String> = summary
            .over
            .iter()
            .map(|over| format!("{} GiB {:.1}%", over.gibibytes, 100.0 * over.share))
            .collect();
        let _ = writeln!(text, "Time above      {}", over.join(", "));
        let _ = writeln!(
            text,
            "Work stalled    memory {:.2}%, CPU {:.2}%, disk {:.2}% of the time",
            share(summary.memory_stall_seconds),
            share(summary.cpu_stall_seconds),
            share(summary.io_stall_seconds)
        );
        let _ = writeln!(
            text,
            "Read back       {:.1} GiB from swap, {:.1} GiB of evicted memory in total\nOOM kills       {}",
            gib(summary.swap_in),
            gib(summary.refault),
            summary.oom_kills
        );
        for (title, rows) in [("Projects and apps", &self.projects), ("Chats", &self.chats), ("Programs", &self.programs)] {
            let _ = writeln!(text, "\n{:<52} {:>9} {:>9} {:>9} {:>9}", title, "mean GiB", "peak GiB", "CPU h", "active h");
            for row in rows.iter().take(12) {
                let name: String = row.title.as_ref().unwrap_or(&row.name).chars().take(52).collect();
                let _ = writeln!(
                    text,
                    "{name:<52} {:>9.2} {:>9.2} {:>9.2} {:>9.1}",
                    gib(row.memory_mean),
                    gib(row.memory_max),
                    row.cpu_hours,
                    row.active_seconds as f64 / 3600.0
                );
            }
        }
        text
    }
}
