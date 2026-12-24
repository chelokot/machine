use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use super::plan::Need;

const RUNS_CONSIDERED: usize = 5;
const MEMORY_MARGIN_PERCENT: u64 = 120;
const LEAST_CORES: f64 = 0.1;
const REPORTS_KEPT_SECONDS: i64 = 3 * 24 * 3600;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS runs (
    id INTEGER PRIMARY KEY,
    time INTEGER NOT NULL,
    project TEXT,
    chat TEXT,
    command TEXT NOT NULL,
    kind TEXT NOT NULL,
    waited INTEGER NOT NULL,
    ran INTEGER NOT NULL,
    cpu_ms INTEGER NOT NULL,
    memory_max INTEGER NOT NULL,
    vram_max INTEGER NOT NULL,
    code INTEGER,
    urgent TEXT,
    direct TEXT
);
CREATE INDEX IF NOT EXISTS runs_by_command ON runs (project, command, id);
CREATE INDEX IF NOT EXISTS runs_by_kind ON runs (project, kind, id);
CREATE TABLE IF NOT EXISTS reports (
    id INTEGER PRIMARY KEY,
    time INTEGER NOT NULL,
    project TEXT,
    chat TEXT,
    text TEXT NOT NULL,
    fixed INTEGER
);
";

pub struct Run {
    pub time: i64,
    pub project: Option<String>,
    pub chat: Option<String>,
    pub command: String,
    pub kind: String,
    pub waited: i64,
    pub ran: i64,
    pub cpu_ms: u64,
    pub memory_max: u64,
    pub vram_max: u64,
    pub code: Option<i32>,
    pub urgent: Option<String>,
    pub direct: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Typical {
    pub need: Need,
    pub seconds: i64,
}

pub struct Report {
    pub id: i64,
    pub time: i64,
    pub project: Option<String>,
    pub text: String,
}

pub struct History {
    connection: Connection,
}

impl History {
    pub fn open(path: &Path) -> Result<Self> {
        let connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_secs(10))?;
        connection.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
        connection.execute_batch(SCHEMA)?;
        Ok(Self { connection })
    }

    pub fn add(&self, run: &Run) -> Result<()> {
        self.connection.execute(
            "INSERT INTO runs (time, project, chat, command, kind, waited, ran, cpu_ms, memory_max, vram_max, code, urgent, direct)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                run.time,
                run.project,
                run.chat,
                run.command,
                run.kind,
                run.waited,
                run.ran,
                run.cpu_ms,
                run.memory_max,
                run.vram_max,
                run.code,
                run.urgent,
                run.direct
            ],
        )?;
        Ok(())
    }

    fn typical_of(&self, column: &str, project: Option<&str>, value: &str) -> Result<Option<Typical>> {
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT ran, cpu_ms, memory_max, vram_max FROM runs
             WHERE project IS ?1 AND {column} = ?2 AND code = 0 ORDER BY id DESC LIMIT {RUNS_CONSIDERED}"
        ))?;
        let runs: Vec<(i64, u64, u64, u64)> = statement
            .query_map(params![project, value], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
            .collect::<Result<_, _>>()?;
        if runs.is_empty() {
            return Ok(None);
        }
        let mut seconds: Vec<i64> = runs.iter().map(|run| run.0).collect();
        seconds.sort_unstable();
        let mut cores: Vec<f64> = runs.iter().map(|run| run.1 as f64 / 1000.0 / run.0.max(1) as f64).collect();
        cores.sort_by(f64::total_cmp);
        let highest = |value: fn(&(i64, u64, u64, u64)) -> u64| runs.iter().map(value).max().unwrap_or_default() * MEMORY_MARGIN_PERCENT / 100;
        Ok(Some(Typical {
            need: Need {
                cores: cores[cores.len() / 2].max(LEAST_CORES),
                memory: highest(|run| run.2),
                vram: highest(|run| run.3),
            },
            seconds: seconds[seconds.len() / 2],
        }))
    }

    pub fn typical(&self, project: Option<&str>, command: &str, kind: &str) -> Result<Option<Typical>> {
        Ok(match self.typical_of("command", project, command)? {
            Some(typical) => Some(typical),
            None => self.typical_of("kind", project, kind)?,
        })
    }

    pub fn report(&self, time: i64, project: Option<&str>, chat: Option<&str>, text: &str) -> Result<i64> {
        self.connection.execute(
            "INSERT INTO reports (time, project, chat, text) VALUES (?1, ?2, ?3, ?4)",
            params![time, project, chat, text],
        )?;
        Ok(self.connection.last_insert_rowid())
    }

    pub fn fix(&self, id: i64, time: i64) -> Result<Option<String>> {
        Ok(self
            .connection
            .query_row(
                "UPDATE reports SET fixed = ?2 WHERE id = ?1 AND fixed IS NULL RETURNING text",
                params![id, time],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn open_reports(&self, now: i64) -> Result<Vec<Report>> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT id, time, project, text FROM reports WHERE fixed IS NULL AND time > ?1 ORDER BY id")?;
        let reports = statement
            .query_map([now - REPORTS_KEPT_SECONDS], |row| {
                Ok(Report {
                    id: row.get(0)?,
                    time: row.get(1)?,
                    project: row.get(2)?,
                    text: row.get(3)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(reports)
    }

    pub fn active_projects(&self, since: i64) -> Result<Vec<String>> {
        let mut statement = self.connection.prepare_cached(
            "SELECT names.name FROM usage JOIN names ON names.id = usage.project
             WHERE usage.time >= ?1 AND usage.project != 0 GROUP BY names.name HAVING sum(cpu_ms) > 1000 ORDER BY sum(cpu_ms) DESC LIMIT 8",
        )?;
        let projects = statement.query_map([since], |row| row.get(0))?.collect::<Result<_, _>>()?;
        Ok(projects)
    }
}
