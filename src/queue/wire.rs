use std::env;
use std::io::{BufRead, Write};
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

const SOCKET: &str = "machine-queue.sock";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Declared {
    pub cores: Option<f64>,
    pub memory: Option<u64>,
    pub vram: Option<u64>,
    pub gpu: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Request {
    pub command: Vec<String>,
    pub directory: PathBuf,
    pub chat: Option<String>,
    pub declared: Declared,
    pub urgent: Option<String>,
    pub direct: Option<String>,
    pub since: Option<i64>,
    pub started: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "ask", rename_all = "snake_case")]
pub enum Ask {
    Run(Box<Request>),
    Finished { code: i32 },
    Brief,
    Report { text: String, directory: PathBuf, chat: Option<String> },
    Fixed { id: i64 },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "answer", rename_all = "snake_case")]
pub enum Answer {
    Waiting { since: i64, text: String },
    Started { waited: i64, text: String },
    Refused { text: String },
    Done { text: String },
}

pub fn runtime() -> PathBuf {
    env::var_os("XDG_RUNTIME_DIR").map_or_else(|| PathBuf::from(format!("/run/user/{}", rustix::process::getuid().as_raw())), PathBuf::from)
}

pub fn socket() -> PathBuf {
    runtime().join(SOCKET)
}

pub fn send(mut stream: impl Write, message: &impl Serialize) -> Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    stream.write_all(&line)?;
    Ok(())
}

pub fn receive<T: DeserializeOwned>(stream: &mut impl BufRead) -> Result<Option<T>> {
    let mut line = String::new();
    if stream.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    Ok(Some(serde_json::from_str(&line).with_context(|| format!("unexpected message {line}"))?))
}
