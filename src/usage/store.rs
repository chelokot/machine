use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::process::Owner;

pub const MINUTE: i64 = 60;
pub const HOUR: i64 = 3600;
pub const MINUTES_KEPT_SECONDS: i64 = 14 * 24 * HOUR;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS names (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS system (
    time INTEGER PRIMARY KEY,
    span INTEGER NOT NULL,
    memory_total INTEGER NOT NULL,
    memory_available INTEGER NOT NULL,
    swap_used INTEGER NOT NULL,
    swap_resident INTEGER NOT NULL,
    tmpfs INTEGER NOT NULL,
    demand_mean INTEGER NOT NULL,
    demand_max INTEGER NOT NULL,
    cpu_percent REAL NOT NULL,
    cpu_stall_ms INTEGER NOT NULL,
    memory_stall_ms INTEGER NOT NULL,
    memory_full_stall_ms INTEGER NOT NULL,
    io_stall_ms INTEGER NOT NULL,
    swap_in INTEGER NOT NULL,
    refault INTEGER NOT NULL,
    gpu_percent REAL,
    vram_used INTEGER,
    oom_kills INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS usage (
    time INTEGER NOT NULL,
    project INTEGER NOT NULL,
    chat INTEGER NOT NULL,
    program INTEGER NOT NULL,
    span INTEGER NOT NULL,
    memory_mean INTEGER NOT NULL,
    memory_max INTEGER NOT NULL,
    swap_mean INTEGER NOT NULL,
    cpu_ms INTEGER NOT NULL,
    processes INTEGER NOT NULL,
    PRIMARY KEY (time, project, chat, program)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS kills (
    time INTEGER NOT NULL,
    pid INTEGER NOT NULL,
    project INTEGER NOT NULL,
    chat INTEGER NOT NULL,
    program INTEGER NOT NULL,
    resident INTEGER NOT NULL,
    PRIMARY KEY (time, pid)
) WITHOUT ROWID;
INSERT OR IGNORE INTO names (id, name) VALUES (0, '');
";

const ROLL_UP: &str = "
CREATE TEMP TABLE system_hours AS
SELECT time - time % 3600 AS hour, 3600, max(memory_total), min(memory_available), max(swap_used), max(swap_resident), max(tmpfs),
       CAST(avg(demand_mean) AS INTEGER), max(demand_max), avg(cpu_percent), sum(cpu_stall_ms), sum(memory_stall_ms),
       sum(memory_full_stall_ms), sum(io_stall_ms), sum(swap_in), sum(refault), avg(gpu_percent), max(vram_used), sum(oom_kills)
FROM system WHERE span = 60 AND time < ?1 GROUP BY hour;
";

const ROLL_UP_USAGE: &str = "
CREATE TEMP TABLE usage_hours AS
SELECT time - time % 3600 AS hour, project, chat, program, 3600, sum(memory_mean) / 60, max(memory_max), sum(swap_mean) / 60,
       sum(cpu_ms), max(processes)
FROM usage WHERE span = 60 AND time < ?1 GROUP BY hour, project, chat, program;
";

pub struct SystemMinute {
    pub time: i64,
    pub memory_total: u64,
    pub memory_available: u64,
    pub swap_used: u64,
    pub swap_resident: u64,
    pub tmpfs: u64,
    pub demand_mean: u64,
    pub demand_max: u64,
    pub cpu_percent: f64,
    pub cpu_stall_ms: u64,
    pub memory_stall_ms: u64,
    pub memory_full_stall_ms: u64,
    pub io_stall_ms: u64,
    pub swap_in: u64,
    pub refault: u64,
    pub gpu_percent: Option<f64>,
    pub vram_used: Option<u64>,
    pub oom_kills: u64,
}

#[derive(Clone, Copy, Default)]
pub struct Usage {
    pub memory_mean: u64,
    pub memory_max: u64,
    pub swap_mean: u64,
    pub cpu_ms: u64,
    pub processes: u64,
}

pub struct KilledProcess {
    pub time: i64,
    pub pid: u32,
    pub owner: Owner,
    pub resident: u64,
}

pub struct Store {
    pub connection: Connection,
}

fn name(transaction: &Transaction, name: Option<&str>) -> Result<i64> {
    let Some(name) = name else { return Ok(0) };
    let known = transaction
        .prepare_cached("SELECT id FROM names WHERE name = ?1")?
        .query_row([name], |row| row.get(0))
        .optional()?;
    if let Some(id) = known {
        return Ok(id);
    }
    transaction.prepare_cached("INSERT INTO names (name) VALUES (?1)")?.execute([name])?;
    Ok(transaction.last_insert_rowid())
}

fn owner(transaction: &Transaction, owner: &Owner) -> Result<[i64; 3]> {
    Ok([
        name(transaction, owner.project.as_deref())?,
        name(transaction, owner.chat.as_deref())?,
        name(transaction, Some(&owner.program))?,
    ])
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_secs(10))?;
        connection.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
        connection.execute_batch(SCHEMA)?;
        Ok(Self { connection })
    }

    pub fn write_minute(&mut self, system: &SystemMinute, usage: &HashMap<Owner, Usage>) -> Result<()> {
        let transaction = self.connection.transaction()?;
        transaction
            .prepare_cached("INSERT OR REPLACE INTO system VALUES (?1, 60, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)")?
            .execute(params![
                system.time,
                system.memory_total,
                system.memory_available,
                system.swap_used,
                system.swap_resident,
                system.tmpfs,
                system.demand_mean,
                system.demand_max,
                system.cpu_percent,
                system.cpu_stall_ms,
                system.memory_stall_ms,
                system.memory_full_stall_ms,
                system.io_stall_ms,
                system.swap_in,
                system.refault,
                system.gpu_percent,
                system.vram_used,
                system.oom_kills,
            ])?;
        for (key, usage) in usage {
            let [project, chat, program] = owner(&transaction, key)?;
            transaction
                .prepare_cached("INSERT OR REPLACE INTO usage VALUES (?1, ?2, ?3, ?4, 60, ?5, ?6, ?7, ?8, ?9)")?
                .execute(params![
                    system.time,
                    project,
                    chat,
                    program,
                    usage.memory_mean,
                    usage.memory_max,
                    usage.swap_mean,
                    usage.cpu_ms,
                    usage.processes
                ])?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn write_kill(&mut self, kill: &KilledProcess) -> Result<()> {
        let transaction = self.connection.transaction()?;
        let [project, chat, program] = owner(&transaction, &kill.owner)?;
        transaction.execute(
            "INSERT OR IGNORE INTO kills VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![kill.time, kill.pid, project, chat, program, kill.resident],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn roll_up(&mut self, now: i64) -> Result<()> {
        let cutoff = (now - MINUTES_KEPT_SECONDS).div_euclid(HOUR) * HOUR;
        let transaction = self.connection.transaction()?;
        transaction.execute(ROLL_UP, [cutoff])?;
        transaction.execute(ROLL_UP_USAGE, [cutoff])?;
        transaction.execute("DELETE FROM system WHERE span = 60 AND time < ?1", [cutoff])?;
        transaction.execute("DELETE FROM usage WHERE span = 60 AND time < ?1", [cutoff])?;
        transaction.execute_batch(
            "INSERT INTO system SELECT * FROM system_hours;
             INSERT INTO usage SELECT * FROM usage_hours;
             DROP TABLE system_hours;
             DROP TABLE usage_hours;",
        )?;
        transaction.commit()?;
        Ok(())
    }
}
