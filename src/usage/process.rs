use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::iter::successors;
use std::path::{Component, Path, PathBuf};

use crate::status::field;

const THREAD_VARIABLE: &str = "T3CODE_THREAD_ID";
const WORKTREE_PREFIX: &str = "t3-";
const KERNEL_THREADS_PARENT: u32 = 2;
const INTERPRETERS: [&str; 7] = ["node", "python", "java", "bun", "deno", "ruby", "perl"];
const OPTIONS_WITH_VALUE: [&str; 9] = ["-r", "--require", "--import", "--loader", "-cp", "-classpath", "--class-path", "-X", "-W"];

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Owner {
    pub project: Option<String>,
    pub chat: Option<String>,
    pub program: String,
}

#[derive(Clone, Debug)]
pub struct Process {
    pub parent: u32,
    pub started: u64,
    pub command: String,
    pub owner: Owner,
    pub busy_ticks: u64,
    pub reaped_ticks: u64,
    pub resident_bytes: u64,
    pub swapped_bytes: u64,
}

struct Stat {
    parent: u32,
    started: u64,
    command: String,
    busy_ticks: u64,
    reaped_ticks: u64,
}

fn stat(directory: &Path) -> Option<Stat> {
    let text = fs::read_to_string(directory.join("stat")).ok()?;
    let (head, tail) = text.rsplit_once(')')?;
    let fields: Vec<&str> = tail.split_whitespace().collect();
    let number = |index: usize| fields.get(index)?.parse::<u64>().ok();
    Some(Stat {
        parent: u32::try_from(number(1)?).ok()?,
        started: number(19)?,
        command: head.split_once('(')?.1.to_owned(),
        busy_ticks: number(11)? + number(12)?,
        reaped_ticks: number(13)? + number(14)?,
    })
}

fn memory(directory: &Path) -> Option<(u64, u64)> {
    let status = fs::read_to_string(directory.join("status")).ok()?;
    let bytes = |key: &str| {
        field(&status, key, ':')?
            .trim_end_matches(" kB")
            .parse::<u64>()
            .ok()
            .map(|kilobytes| kilobytes * 1024)
    };
    Some((bytes("RssAnon")?, bytes("VmSwap")?))
}

fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub fn program(command: &str, arguments: &[String]) -> String {
    let Some(executable) = arguments.first() else {
        return command.split(['/', ':']).next().unwrap_or(command).to_owned();
    };
    let executable = base_name(executable.split_whitespace().next().unwrap_or(executable));
    let Some(interpreter) = INTERPRETERS.into_iter().find(|name| executable.starts_with(name)) else {
        return if command == "MainThread" { executable } else { command }.to_owned();
    };
    let mut rest = arguments[1..].iter();
    while let Some(argument) = rest.next() {
        if OPTIONS_WITH_VALUE.contains(&argument.as_str()) {
            rest.next();
        } else if argument == "-m" {
            return rest.next().map_or(interpreter.to_owned(), |module| format!("{interpreter} {module}"));
        } else if matches!(argument.as_str(), "-c" | "-e" | "-p" | "-" | "--eval") {
            break;
        } else if !argument.starts_with('-') {
            let script = base_name(argument);
            let script = if interpreter == "java" {
                script.rsplit('.').next().unwrap_or(script)
            } else {
                script
            };
            return format!("{interpreter} {script}");
        }
    }
    interpreter.to_owned()
}

pub fn worktree(path: &Path) -> Option<String> {
    path.components().find_map(|component| {
        let name = component.as_os_str().to_str()?;
        let (first, second) = name.strip_prefix(WORKTREE_PREFIX)?.split_once('-')?;
        let hexadecimal = |part: &str, length: usize| part.len() == length && part.bytes().all(|byte| byte.is_ascii_hexdigit());
        (hexadecimal(first, 8) && hexadecimal(second, 16)).then(|| name.to_owned())
    })
}

fn name(path: &Path) -> Option<String> {
    path.file_name().and_then(OsStr::to_str).map(str::to_owned)
}

fn repository(directory: &Path) -> Option<String> {
    let git = directory.join(".git");
    if git.is_dir() {
        return name(directory);
    }
    let link = fs::read_to_string(git).ok()?;
    let target = Path::new(link.strip_prefix("gitdir: ")?.trim());
    target
        .ancestors()
        .find(|ancestor| ancestor.file_name() == Some(OsStr::new(".git")))?
        .parent()
        .and_then(name)
}

pub struct Places {
    home: PathBuf,
    projects: HashMap<PathBuf, Option<String>>,
}

impl Places {
    pub fn new(home: PathBuf) -> Self {
        Self {
            home,
            projects: HashMap::new(),
        }
    }

    fn root(&self, path: &Path) -> Option<PathBuf> {
        let mounted = path.strip_prefix("/var/mnt").ok().and_then(|inside| inside.components().next());
        if let Some(volume) = mounted {
            return Some(Path::new("/var/mnt").join(volume));
        }
        [self.home.join("Documents/Projects"), self.home.join(".t3"), self.home.clone()]
            .into_iter()
            .find(|root| path.starts_with(root))
    }

    fn resolve(&self, path: &Path) -> Option<String> {
        let root = self.root(path)?;
        let Component::Normal(first) = path.strip_prefix(&root).ok()?.components().next()? else {
            return None;
        };
        if first.to_str()?.starts_with('.') {
            return None;
        }
        path.ancestors()
            .take_while(|ancestor| *ancestor != root)
            .find_map(repository)
            .or_else(|| first.to_str().map(str::to_owned))
    }

    pub fn project(&mut self, path: &Path) -> Option<String> {
        if let Some(project) = self.projects.get(path) {
            return project.clone();
        }
        let project = self.resolve(path);
        self.projects.insert(path.to_owned(), project.clone());
        project
    }
}

pub struct Processes {
    root: PathBuf,
    places: Places,
    pub known: HashMap<u32, Process>,
}

impl Processes {
    pub fn new(root: PathBuf, home: PathBuf) -> Self {
        Self {
            root,
            places: Places::new(home),
            known: HashMap::new(),
        }
    }

    fn identify(&mut self, pid: u32, stat: &Stat, parent: Option<&Owner>) -> Owner {
        let directory = self.root.join("proc").join(pid.to_string());
        let list = |file: &str| -> Vec<String> {
            fs::read(directory.join(file))
                .map(|bytes| {
                    bytes
                        .split(|byte| *byte == 0)
                        .filter(|part| !part.is_empty())
                        .map(|part| String::from_utf8_lossy(part).into_owned())
                        .collect()
                })
                .unwrap_or_default()
        };
        let place = fs::read_link(directory.join("cwd")).ok().map(|path| match path.to_str() {
            Some(text) => PathBuf::from(text.trim_end_matches(" (deleted)")),
            None => path,
        });
        let thread = list("environ")
            .iter()
            .find_map(|variable| variable.strip_prefix(THREAD_VARIABLE)?.strip_prefix('=').map(str::to_owned));
        Owner {
            project: place
                .as_deref()
                .and_then(|path| self.places.project(path))
                .or_else(|| parent.and_then(|parent| parent.project.clone())),
            chat: thread
                .or_else(|| place.as_deref().and_then(worktree))
                .or_else(|| parent.and_then(|parent| parent.chat.clone())),
            program: program(&stat.command, &list("cmdline")),
        }
    }

    fn owner(&mut self, pid: u32, stats: &HashMap<u32, Stat>, owners: &mut HashMap<u32, Owner>) -> Option<Owner> {
        if let Some(owner) = owners.get(&pid) {
            return Some(owner.clone());
        }
        let stat = stats.get(&pid)?;
        let known = self
            .known
            .get(&pid)
            .filter(|known| known.started == stat.started && known.command == stat.command);
        let owner = match known {
            Some(known) => known.owner.clone(),
            None => {
                let parent = if stat.parent == pid { None } else { self.owner(stat.parent, stats, owners) };
                self.identify(pid, stat, parent.as_ref())
            }
        };
        owners.insert(pid, owner.clone());
        Some(owner)
    }

    fn reaped_unseen(&self, stats: &HashMap<u32, Stat>) -> HashMap<u32, u64> {
        let mut unseen = HashMap::new();
        let mut exited = Vec::new();
        for (pid, process) in &self.known {
            match stats.get(pid).filter(|stat| stat.started == process.started) {
                Some(stat) => {
                    unseen.insert(*pid, stat.reaped_ticks.saturating_sub(process.reaped_ticks));
                }
                None => exited.push(process),
            }
        }
        for process in exited {
            let mut already_counted = process.busy_ticks + process.reaped_ticks;
            let ancestors = successors(Some(process.parent), |pid| self.known.get(pid).map(|ancestor| ancestor.parent));
            for ancestor in ancestors.take(self.known.len()) {
                if let Some(reaped) = unseen.get_mut(&ancestor) {
                    let inherited = already_counted.min(*reaped);
                    *reaped -= inherited;
                    already_counted -= inherited;
                }
            }
        }
        unseen
    }

    pub fn refresh(&mut self) -> HashMap<Owner, u64> {
        let stats: HashMap<u32, Stat> = fs::read_dir(self.root.join("proc"))
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let path = entry.ok()?.path();
                Some((path.file_name()?.to_str()?.parse().ok()?, stat(&path)?))
            })
            .collect();
        let mut owners = HashMap::new();
        let first = self.known.is_empty();
        let mut spent: HashMap<Owner, u64> = HashMap::new();
        let mut current = HashMap::new();
        let short_lived = self.reaped_unseen(&stats);
        for (pid, stat) in &stats {
            let Some(owner) = self.owner(*pid, &stats, &mut owners) else { continue };
            let kernel = *pid == KERNEL_THREADS_PARENT || stat.parent == KERNEL_THREADS_PARENT;
            let (resident_bytes, swapped_bytes) = if kernel {
                (0, 0)
            } else {
                memory(&self.root.join("proc").join(pid.to_string())).unwrap_or_default()
            };
            let before = self.known.get(pid).filter(|known| known.started == stat.started);
            let own = match before {
                Some(before) => stat.busy_ticks.saturating_sub(before.busy_ticks),
                None if first => 0,
                None => stat.busy_ticks,
            };
            let reaped = match before {
                Some(_) => short_lived[pid],
                None if first => 0,
                None => stat.reaped_ticks,
            };
            *spent.entry(owner.clone()).or_default() += own + reaped;
            current.insert(
                *pid,
                Process {
                    parent: stat.parent,
                    started: stat.started,
                    command: stat.command.clone(),
                    owner,
                    busy_ticks: stat.busy_ticks,
                    reaped_ticks: stat.reaped_ticks,
                    resident_bytes,
                    swapped_bytes,
                },
            );
        }
        self.known = current;
        spent
    }
}
