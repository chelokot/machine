use std::collections::BTreeMap;
use std::fs;
use std::io::BufReader;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use rustix::net::sockopt::socket_peercred;

use super::group::{Cgroup, Group};
use super::health::{Gpu, Watch};
use super::history::{History, Run, Typical};
use super::plan::{Capacity, GIBIBYTE, Need, Obstacle, Running, Waiting, decide, guess_or_seen, order};
use super::wire::{Answer, Ask, Request, receive, send};
use super::words::{bytes, duration, kind, runs_elsewhere, shown};
use crate::status::{gpus, kilobytes, read};
use crate::usage::now;
use crate::usage::process::{Places, worktree};
use crate::usage::web::ask;

const TICK: Duration = Duration::from_secs(1);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const PEER_TIMEOUT: Duration = Duration::from_secs(3);
const REMIND_SECONDS: i64 = 600;
const ACTIVE_SECONDS: i64 = 900;
const WORTH_TELLING_SECONDS: i64 = 3;
const SHORT_SECONDS: i64 = 30;
const INSIDE_ADVICE: &str =
    "this runs where the queue cannot measure or stop it, put `machine run` inside: podman exec ... bash -lc 'machine run -- <command>'";
const UNKNOWN: Need = Need {
    cores: 4.0,
    memory: 2 * GIBIBYTE,
    vram: 8 * GIBIBYTE,
};

pub trait Host: Send + Sync {
    fn capacity(&self, with_gpu: bool) -> Result<Capacity>;
    fn adopt(&self, pid: u32, description: &str) -> Result<Box<dyn Group>>;
}

pub struct ThisMachine;

impl Host for ThisMachine {
    fn capacity(&self, with_gpu: bool) -> Result<Capacity> {
        let root = Path::new("/");
        let meminfo = read(&root.join("proc/meminfo"))?;
        let gpu = with_gpu.then(|| gpus(root)).into_iter().flatten().max_by_key(|gpu| gpu.vram_total_bytes);
        let vram_total = gpu.as_ref().and_then(|gpu| gpu.vram_total_bytes).unwrap_or_default();
        let vram_used = gpu.and_then(|gpu| gpu.vram_used_bytes).unwrap_or_default();
        Ok(Capacity {
            cores: thread::available_parallelism()?.get() as f64,
            memory_total: kilobytes(&meminfo, "MemTotal")?,
            memory_available: kilobytes(&meminfo, "MemAvailable")?,
            vram_total,
            vram_available: vram_total.saturating_sub(vram_used),
        })
    }

    fn adopt(&self, pid: u32, description: &str) -> Result<Box<dyn Group>> {
        Ok(Box::new(Cgroup::adopt(pid, description)?))
    }
}

struct Job {
    request: Request,
    project: Option<String>,
    chat: Option<String>,
    line: String,
    kind: String,
    client: UnixStream,
    pid: u32,
    typical: Option<Typical>,
    need: Need,
    since: i64,
    started: Option<i64>,
    group: Option<Box<dyn Group>>,
    cpu_ms: u64,
    memory_used: u64,
    memory_max: u64,
    vram_used: u64,
    vram_max: u64,
    told: Option<i64>,
}

pub struct Queue {
    pub machine: String,
    pub host: Box<dyn Host>,
    pub watch: Arc<Watch>,
    peers: Vec<String>,
    port: u16,
    history: Mutex<History>,
    places: Mutex<Places>,
    jobs: Mutex<BTreeMap<u64, Job>>,
    changed: Condvar,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn need(request: &Request, typical: Option<Typical>) -> Need {
    let declared = &request.declared;
    let measured_vram = typical.map_or(0, |typical| typical.need.vram);
    Need {
        cores: typical.map(|typical| typical.need.cores).or(declared.cores).unwrap_or(UNKNOWN.cores),
        memory: typical.map(|typical| typical.need.memory).or(declared.memory).unwrap_or(UNKNOWN.memory),
        vram: match (measured_vram, declared.vram) {
            (0, Some(vram)) => vram,
            (0, None) if declared.gpu => UNKNOWN.vram,
            (measured, _) => measured,
        },
    }
}

impl Job {
    fn promised(&self, time: i64) -> Need {
        let Some(started) = self.started else { return self.need };
        let ran = time - started;
        let declared = &self.request.declared;
        let are_cores_guessed = declared.cores.is_none() && self.typical.is_none() && self.group.is_some();
        let is_vram_guessed = declared.vram.is_none() && self.typical.is_none_or(|typical| typical.need.vram == 0);
        Need {
            cores: if are_cores_guessed {
                guess_or_seen(self.need.cores, self.cpu_ms as f64 / 1000.0 / ran.max(1) as f64, ran)
            } else {
                self.need.cores
            },
            vram: if is_vram_guessed {
                guess_or_seen(self.need.vram, self.vram_max, ran)
            } else {
                self.need.vram
            },
            ..self.need
        }
    }

    fn sample(&mut self) {
        let Some(group) = &self.group else { return };
        self.cpu_ms = group.cpu_ms().unwrap_or(self.cpu_ms);
        self.memory_used = group.memory().unwrap_or_default();
        self.memory_max = self.memory_max.max(self.memory_used);
        if self.need.vram > 0 {
            self.vram_used = group.vram();
            self.vram_max = self.vram_max.max(self.vram_used);
        }
    }

    fn tell(&self, answer: &Answer) {
        if let Err(error) = send(&self.client, answer) {
            eprintln!("machine: cannot answer {}: {error:#}", self.line);
        }
    }

    fn describe(&self, now: i64) -> String {
        let mut details = vec![];
        details.extend(self.project.clone());
        details.push(duration(now - self.started.unwrap_or(self.since)));
        if let Some(typical) = self.typical {
            details.push(format!("usually {}", duration(typical.seconds)));
        }
        format!("`{}` ({})", self.kind, details.join(", "))
    }
}

impl Queue {
    pub fn new(machine: String, home: PathBuf, database: &Path, host: Box<dyn Host>) -> Result<Self> {
        Ok(Self {
            machine,
            host,
            watch: Arc::default(),
            peers: Vec::new(),
            port: 0,
            history: Mutex::new(History::open(database)?),
            places: Mutex::new(Places::new(home)),
            jobs: Mutex::default(),
            changed: Condvar::new(),
        })
    }

    pub fn with_peers(self, peers: Vec<String>, port: u16) -> Self {
        Self { peers, port, ..self }
    }

    fn enter(&self, request: Request, client: UnixStream, pid: u32) -> Result<u64> {
        let project = lock(&self.places).project(&request.directory);
        let line = request.command.join(" ");
        let kind = kind(&request.command);
        let typical = if runs_elsewhere(&request.command) {
            None
        } else {
            lock(&self.history).typical(project.as_deref(), &line, &kind)?
        };
        let mut jobs = lock(&self.jobs);
        let id = jobs.last_key_value().map_or(1, |(last, _)| last + 1);
        jobs.insert(
            id,
            Job {
                project,
                chat: request.chat.clone().or_else(|| worktree(&request.directory)),
                line,
                kind,
                client,
                pid,
                need: need(&request, typical),
                typical,
                since: request.since.unwrap_or_else(now),
                started: None,
                group: None,
                cpu_ms: 0,
                memory_used: 0,
                memory_max: 0,
                vram_used: 0,
                vram_max: 0,
                told: None,
                request,
            },
        );
        drop(jobs);
        self.changed.notify_all();
        Ok(id)
    }

    fn start(&self, job: &mut Job, time: i64) {
        job.group = match self.host.adopt(job.pid, &shown(&job.request.command)) {
            Ok(group) => Some(group),
            Err(error) => {
                eprintln!("machine: {} runs unmeasured: {error:#}", job.line);
                None
            }
        };
        job.started = Some(job.request.started.unwrap_or(time));
        let waited = time - job.since;
        let mut notes = Vec::new();
        if waited >= TICK.as_secs() as i64 * 3 {
            notes.push(format!("started after waiting {}", duration(waited)));
        }
        if runs_elsewhere(&job.request.command) {
            notes.push(INSIDE_ADVICE.to_owned());
        }
        let text = notes.join("; ");
        job.tell(&Answer::Started { waited, text });
    }

    fn waiting_text(&self, jobs: &BTreeMap<u64, Job>, id: u64, ahead: usize, obstacle: Obstacle, time: i64) -> String {
        let job = &jobs[&id];
        let running: Vec<String> = jobs.values().filter(|job| job.started.is_some()).map(|job| job.describe(time)).collect();
        let mut text = format!(
            "waiting on {}: {}, {}.",
            self.machine,
            obstacle.text(),
            if ahead == 0 {
                "first in the queue".to_owned()
            } else {
                format!("{ahead} ahead in the queue")
            }
        );
        if !running.is_empty() {
            text += &format!(" Running now: {}.", running.join("; "));
        }
        text += &match job.typical {
            Some(typical) => format!(
                " This command usually takes {}, {:.1} cores and {}.",
                duration(typical.seconds),
                typical.need.cores,
                bytes(typical.need.memory)
            ),
            None => format!(
                " Nothing like it ran here before, so {:.0} cores and {} are set aside for it.",
                job.need.cores,
                bytes(job.need.memory)
            ),
        };
        if let Some(same) = jobs
            .values()
            .find(|other| other.pid != job.pid && other.line == job.line && other.project == job.project)
        {
            text += &format!(" The same command is already queued or running from {}.", same.request.directory.display());
        }
        text + " It starts by itself: run it in the background and do something else instead of polling."
    }

    fn refuse(&self, jobs: &mut BTreeMap<u64, Job>, id: u64, text: String) {
        if let Some(job) = jobs.remove(&id) {
            job.tell(&Answer::Refused { text });
        }
    }

    pub fn tick(&self) -> Result<()> {
        let mut jobs = lock(&self.jobs);
        let time = now();
        jobs.values_mut().for_each(Job::sample);
        let unconditional: Vec<u64> = jobs
            .iter()
            .filter(|(_, job)| job.started.is_none() && (job.request.direct.is_some() || job.request.started.is_some()))
            .map(|(id, _)| *id)
            .collect();
        for id in unconditional {
            if let Some(job) = jobs.get_mut(&id) {
                self.start(job, time);
            }
        }
        if jobs.values().all(|job| job.started.is_some()) {
            return Ok(());
        }
        let capacity = self.host.capacity(jobs.values().any(|job| job.need.vram > 0))?;
        let gpu_problem = match self.watch.read().gpu {
            Gpu::HungSince(since) => Some(format!(
                "GPU compute on {} has been hung for {}. Waiting will not help: it needs a reboot or a GPU reset, which is the operator's decision, and it is already recorded",
                self.machine,
                duration(time - since)
            )),
            _ if capacity.vram_total == 0 => Some(format!("{} has no GPU this queue can measure", self.machine)),
            _ => None,
        };
        if let Some(problem) = gpu_problem {
            let hopeless: Vec<u64> = jobs
                .iter()
                .filter(|(_, job)| job.started.is_none() && job.need.vram > 0)
                .map(|(id, _)| *id)
                .collect();
            for id in hopeless {
                self.refuse(&mut jobs, id, problem.clone());
            }
        }
        let running: Vec<Running> = jobs
            .values()
            .filter(|job| job.started.is_some())
            .map(|job| Running {
                need: capacity.limit(job.promised(time)),
                memory_used: job.memory_used,
                vram_used: job.vram_used,
            })
            .collect();
        let (ids, waiting): (Vec<u64>, Vec<Waiting>) = jobs
            .iter()
            .filter(|(_, job)| job.started.is_none())
            .map(|(id, job)| {
                let waiting = Waiting {
                    need: job.need,
                    short: job.typical.is_some_and(|typical| typical.seconds <= SHORT_SECONDS),
                    urgent: job.request.urgent.is_some(),
                    since: job.since,
                };
                (*id, waiting)
            })
            .unzip();
        let decisions = decide(&capacity, &running, &waiting, time);
        let mut ahead = 0;
        for index in order(&waiting, time) {
            let id = ids[index];
            match decisions[index] {
                None => {
                    if let Some(job) = jobs.get_mut(&id) {
                        self.start(job, time);
                    }
                }
                Some(obstacle) => {
                    if jobs[&id].told.is_none_or(|told| time - told >= REMIND_SECONDS) {
                        let text = self.waiting_text(&jobs, id, ahead, obstacle, time);
                        if let Some(job) = jobs.get_mut(&id) {
                            job.tell(&Answer::Waiting { since: job.since, text });
                            job.told = Some(time);
                        }
                    }
                    ahead += 1;
                }
            }
        }
        Ok(())
    }

    fn conclude(&self, id: u64, code: Option<i32>) -> Result<()> {
        let Some(mut job) = lock(&self.jobs).remove(&id) else { return Ok(()) };
        self.changed.notify_all();
        let Some(started) = job.started else { return Ok(()) };
        job.sample();
        let Some(group) = &job.group else {
            job.tell(&Answer::Done { text: String::new() });
            return Ok(());
        };
        let time = now();
        let ran = time - started;
        let cpu_ms = job.cpu_ms;
        let stopped = group.stop_everything_but(job.pid).unwrap_or_default();
        lock(&self.history).add(&Run {
            time,
            project: job.project.clone(),
            chat: job.chat.clone(),
            command: job.line.clone(),
            kind: job.kind.clone(),
            waited: started - job.since,
            ran,
            cpu_ms,
            memory_max: job.memory_max,
            vram_max: job.vram_max,
            code,
            urgent: job.request.urgent.clone(),
            direct: job.request.direct.clone(),
        })?;
        if code.is_some() {
            let mut text = format!(
                "{}, {} of processor, {} at most",
                duration(ran),
                duration((cpu_ms / 1000) as i64),
                bytes(job.memory_max)
            );
            if job.vram_max > 0 {
                text += &format!(", {} of GPU memory", bytes(job.vram_max));
            }
            if stopped > 0 {
                text += &format!("; stopped {stopped} {} it left behind", if stopped == 1 { "process" } else { "processes" });
            }
            if ran < WORTH_TELLING_SECONDS && job.vram_max == 0 && stopped == 0 {
                text.clear();
            }
            job.tell(&Answer::Done { text });
        }
        Ok(())
    }

    pub fn brief(&self) -> Result<String> {
        let time = now();
        let health = self.watch.read();
        let capacity = self.host.capacity(true)?;
        let mut text = format!(
            "{}: {:.0} threads, {} of {} memory free",
            self.machine,
            capacity.cores,
            bytes(capacity.memory_available),
            bytes(capacity.memory_total)
        );
        if capacity.vram_total > 0 {
            text += &format!(", {} of {} GPU memory free", bytes(capacity.vram_available), bytes(capacity.vram_total));
        }
        if health.gpu == Gpu::Works {
            text += ", GPU compute works";
        }
        for problem in health.texts(time) {
            text += &format!("\n  problem: {problem}");
        }
        let jobs = lock(&self.jobs);
        let list = |running: bool| -> Vec<String> {
            jobs.values()
                .filter(|job| job.started.is_some() == running)
                .map(|job| job.describe(time))
                .collect()
        };
        let (running, waiting) = (list(true), list(false));
        drop(jobs);
        if !running.is_empty() {
            text += &format!("\n  running: {}", running.join("; "));
        }
        if !waiting.is_empty() {
            text += &format!("\n  waiting: {}", waiting.join("; "));
        }
        let history = lock(&self.history);
        let active = history.active_projects(time - ACTIVE_SECONDS)?;
        if !active.is_empty() {
            text += &format!("\n  projects busy in the last {}: {}", duration(ACTIVE_SECONDS), active.join(", "));
        }
        for report in history.open_reports(time)? {
            let project = report.project.map(|project| format!(" by {project}")).unwrap_or_default();
            text += &format!("\n  report {} ({} ago{project}): {}", report.id, duration(time - report.time), report.text);
        }
        Ok(text)
    }

    fn brief_with_peers(&self) -> Result<String> {
        let peers: Vec<String> = thread::scope(|scope| {
            let asked: Vec<_> = self
                .peers
                .iter()
                .map(|peer| scope.spawn(move || ask(peer, self.port, "/brief", PEER_TIMEOUT).unwrap_or_else(|_| format!("{peer}: does not answer right now"))))
                .collect();
            asked.into_iter().filter_map(|peer| peer.join().ok()).collect()
        });
        Ok([vec![self.brief()?], peers].concat().join("\n"))
    }

    fn answer(&self, ask: Ask, stream: &UnixStream, reader: &mut BufReader<UnixStream>) -> Result<()> {
        let text = match ask {
            Ask::Run(request) => {
                let pid = u32::try_from(socket_peercred(stream)?.pid.as_raw_nonzero().get())?;
                let id = self.enter(*request, stream.try_clone()?, pid)?;
                let code = match receive(reader) {
                    Ok(Some(Ask::Finished { code })) => Some(code),
                    _ => None,
                };
                return self.conclude(id, code);
            }
            Ask::Finished { .. } => "nothing was running".to_owned(),
            Ask::Brief => self.brief_with_peers()?,
            Ask::Report { text, directory, chat } => {
                let project = lock(&self.places).project(&directory);
                let id = lock(&self.history).report(now(), project.as_deref(), chat.as_deref(), &text)?;
                format!("report {id} is shown to every agent until `machine report --fixed {id}`")
            }
            Ask::Fixed { id } => match lock(&self.history).fix(id, now())? {
                Some(text) => format!("closed: {text}"),
                None => format!("there is no open report {id}"),
            },
        };
        send(stream, &Answer::Done { text })
    }

    fn serve(&self, stream: &UnixStream) -> Result<()> {
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let Some(ask) = receive(&mut reader)? else { return Ok(()) };
        self.answer(ask, stream, &mut reader)
    }

    pub fn listen(self: &Arc<Self>, socket: &Path) -> Result<()> {
        if socket.exists() {
            fs::remove_file(socket)?;
        }
        let listener = UnixListener::bind(socket).with_context(|| format!("cannot listen on {}", socket.display()))?;
        let planner = Arc::clone(self);
        thread::spawn(move || {
            loop {
                if let Err(error) = planner.tick() {
                    eprintln!("machine: cannot plan the queue: {error:#}");
                }
                drop(planner.changed.wait_timeout(lock(&planner.jobs), TICK));
            }
        });
        for stream in listener.incoming() {
            let stream = stream?;
            let queue = Arc::clone(self);
            thread::spawn(move || {
                if let Err(error) = queue.serve(&stream) {
                    eprintln!("machine: queue client: {error:#}");
                }
            });
        }
        Ok(())
    }
}
