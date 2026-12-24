use std::env;
use std::fs;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::wire::{Answer, Ask, Request, receive, send};
use crate::usage::now;

pub const REFUSED: u8 = 75;
const INSIDE: &str = "MACHINE_JOB";
const KILL_FIRST: &str = "900";
const RESTART_PATIENCE: Duration = Duration::from_secs(30);
const RECONNECT_POLL: Duration = Duration::from_millis(500);

struct Connection {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

enum Permission {
    Granted(Option<Connection>),
    Refused,
}

fn say(text: &str) {
    if !text.is_empty() {
        eprintln!("machine: {text}");
    }
}

fn connect(socket: &Path) -> Result<Connection> {
    let stream = UnixStream::connect(socket)?;
    Ok(Connection {
        reader: BufReader::new(stream.try_clone()?),
        stream,
    })
}

fn reconnect(socket: &Path, worth_waiting: impl Fn() -> bool) -> Option<Connection> {
    let deadline = Instant::now() + RESTART_PATIENCE;
    loop {
        match connect(socket) {
            Ok(connection) => return Some(connection),
            Err(_) if worth_waiting() && Instant::now() < deadline => thread::sleep(RECONNECT_POLL),
            Err(_) => return None,
        }
    }
}

fn permission(socket: &Path, request: &mut Request) -> Result<Permission> {
    let Ok(mut connection) = connect(socket) else {
        say("the queue is not running on this machine, starting right away");
        return Ok(Permission::Granted(None));
    };
    request.since = Some(now());
    loop {
        send(&connection.stream, &Ask::Run(Box::new(request.clone())))?;
        loop {
            match receive(&mut connection.reader) {
                Ok(Some(Answer::Waiting { text, .. })) => say(&text),
                Ok(Some(Answer::Started { text, .. })) => {
                    say(&text);
                    return Ok(Permission::Granted(Some(connection)));
                }
                Ok(Some(Answer::Refused { text })) => {
                    say(&text);
                    return Ok(Permission::Refused);
                }
                Ok(Some(Answer::Done { text })) => bail!("unexpected answer: {text}"),
                Ok(None) | Err(_) => break,
            }
        }
        let Some(again) = reconnect(socket, || true) else {
            say("the queue stopped and did not come back, starting right away");
            return Ok(Permission::Granted(None));
        };
        connection = again;
    }
}

struct Lease {
    stream: Mutex<UnixStream>,
    code: Mutex<Option<i32>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Lease {
    fn keep(&self, socket: &Path, mut reader: BufReader<UnixStream>, resumed: &Request) -> Result<Option<String>> {
        loop {
            match receive(&mut reader) {
                Ok(Some(Answer::Done { text })) => return Ok(Some(text)),
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => {
                    let Some(again) = reconnect(socket, || lock(&self.code).is_none()) else {
                        return Ok(None);
                    };
                    send(&again.stream, &Ask::Run(Box::new(resumed.clone())))?;
                    let mut stream = lock(&self.stream);
                    *stream = again.stream;
                    if let Some(code) = *lock(&self.code) {
                        send(&*stream, &Ask::Finished { code })?;
                    }
                    reader = again.reader;
                }
            }
        }
    }

    fn end(&self, code: i32) -> Result<()> {
        *lock(&self.code) = Some(code);
        send(&*lock(&self.stream), &Ask::Finished { code })
    }
}

fn supervise(socket: &Path, connection: Connection, request: Request, child: &mut Child) -> Result<i32> {
    let resumed = Request {
        started: Some(now()),
        ..request
    };
    let lease = Lease {
        stream: Mutex::new(connection.stream),
        code: Mutex::new(None),
    };
    thread::scope(|scope| {
        let keeper = scope.spawn(|| lease.keep(socket, connection.reader, &resumed));
        let status = child.wait()?;
        let code = status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or_default());
        let _ = lease.end(code);
        if let Ok(Ok(Some(text))) = keeper.join() {
            say(&text);
        }
        Ok(code)
    })
}

pub fn run(socket: &Path, mut request: Request) -> Result<i32> {
    let [program, arguments @ ..] = request.command.as_slice() else {
        bail!("no command given")
    };
    let mut command = Command::new(program);
    command.args(arguments);
    let failed = format!("cannot start {program}");
    if env::var_os(INSIDE).is_some() {
        return Err(command.exec()).context(failed);
    }
    let connection = match permission(socket, &mut request)? {
        Permission::Refused => return Ok(i32::from(REFUSED)),
        Permission::Granted(connection) => connection,
    };
    fs::write("/proc/self/oom_score_adj", KILL_FIRST)?;
    let Some(connection) = connection else {
        return Err(command.exec()).context(failed);
    };
    let mut child = command.env(INSIDE, "1").spawn().context(failed)?;
    supervise(socket, connection, request, &mut child)
}

pub fn ask(socket: &Path, question: &Ask) -> Result<String> {
    let mut connection = connect(socket).context("the queue is not running on this machine")?;
    send(&connection.stream, question)?;
    match receive(&mut connection.reader)? {
        Some(Answer::Done { text }) => Ok(text),
        other => bail!("unexpected answer {other:?}"),
    }
}
