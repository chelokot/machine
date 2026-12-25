mod random;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use machine::queue::server::{Queue, ThisMachine};
use machine::usage::kills;
use machine::usage::observe::{Minute, SMALL_PROGRAMS};
use machine::usage::process::{Owner, Processes, program};
use machine::usage::store::{HOUR, KilledProcess, MINUTES_KEPT_SECONDS, Store, SystemMinute, Usage};
use machine::usage::system::{Counters, Levels};
use machine::usage::view::{Period, View};
use machine::usage::web::Dashboard;
use random::Random;

const GIBIBYTE: u64 = 1024 * 1024 * 1024;

struct Fixture {
    directory: tempfile::TempDir,
}

struct Fake<'a> {
    pid: u32,
    parent: u32,
    arguments: &'a [&'a str],
    place: &'a Path,
    thread: Option<&'a str>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            directory: tempfile::tempdir().unwrap(),
        }
    }

    fn home(&self) -> PathBuf {
        self.directory.path().join("home")
    }

    fn folder(&self, path: &str) -> PathBuf {
        let folder = self.home().join(path);
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn start(&self, fake: &Fake) {
        let directory = self.directory.path().join("proc").join(fake.pid.to_string());
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("cmdline"), fake.arguments.join("\0")).unwrap();
        let thread = fake.thread.map(|thread| format!("T3CODE_THREAD_ID={thread}\0")).unwrap_or_default();
        fs::write(directory.join("environ"), format!("PATH=/usr/bin\0{thread}")).unwrap();
        fs::write(directory.join("status"), "Name:\tx\nRssAnon:\t  102400 kB\nVmSwap:\t  51200 kB\n").unwrap();
        symlink(fake.place, directory.join("cwd")).unwrap();
        self.spend(fake.pid, fake.parent, 0, 0);
    }

    fn spend(&self, pid: u32, parent: u32, own: u64, reaped: u64) {
        fs::write(
            self.directory.path().join(format!("proc/{pid}/stat")),
            format!("{pid} (a (b) c) S {parent} 0 0 0 -1 0 0 0 0 0 {own} 0 {reaped} 0 20 0 1 0 {pid} 0 0\n"),
        )
        .unwrap();
    }

    fn exit(&self, pid: u32) {
        fs::remove_dir_all(self.directory.path().join(format!("proc/{pid}"))).unwrap();
    }

    fn processes(&self) -> Processes {
        Processes::new(self.directory.path().to_owned(), self.home())
    }
}

fn owner(project: Option<&str>, chat: Option<&str>, program: &str) -> Owner {
    Owner {
        project: project.map(str::to_owned),
        chat: chat.map(str::to_owned),
        program: program.to_owned(),
    }
}

fn levels(needed: u64) -> Levels {
    Levels {
        memory_total_bytes: 32 * GIBIBYTE,
        memory_available_bytes: 32 * GIBIBYTE - needed,
        swap_used_bytes: 0,
        swap_resident_bytes: 0,
        tmpfs_bytes: 0,
        gpu_busy_percent: None,
        vram_used_bytes: None,
    }
}

fn minute(time: i64) -> SystemMinute {
    let fixture = Fixture::new();
    let mut minute = Minute::new(time, Counters::default());
    minute.add(levels(0), &fixture.processes(), HashMap::new());
    minute.finish(Counters::default()).unwrap().0
}

#[test]
fn a_process_belongs_to_the_repository_and_chat_it_was_started_for() {
    let fixture = Fixture::new();
    let main = fixture.folder("Documents/Projects/group/game/.git/worktrees/one");
    let worktree = fixture.folder(".t3/worktrees/game-copy/t3-0123abcd-0123456789abcdef");
    fs::write(worktree.join(".git"), format!("gitdir: {}\n", main.display())).unwrap();
    let plain = fixture.folder("Documents/Projects/notes/deep/inside");
    let hidden = fixture.folder(".gradle/daemon");
    let web = worktree.join("web");
    fs::create_dir_all(&web).unwrap();
    let start = |pid, parent, arguments, place, thread| {
        fixture.start(&Fake {
            pid,
            parent,
            arguments,
            place,
            thread,
        });
    };
    start(10, 1, &["/usr/bin/claude"], &worktree, Some("thread-1"));
    start(11, 10, &["/opt/chrome", "--headless"], Path::new("/"), None);
    start(12, 1, &["node", "vite"], &web, None);
    start(13, 1, &["python3", "a.py"], &plain, None);
    start(14, 1, &["/usr/bin/java"], &hidden, None);
    start(15, 1, &["/usr/bin/shell"], &fixture.home(), None);

    let mut processes = fixture.processes();
    processes.refresh();
    let identity = |pid: u32| {
        let owner = &processes.known[&pid].owner;
        (owner.project.as_deref(), owner.chat.as_deref())
    };

    assert_eq!(identity(10), (Some("game"), Some("thread-1")));
    assert_eq!(identity(11), (Some("game"), Some("thread-1")), "inherited from the agent that started it");
    assert_eq!(identity(12), (Some("game"), Some("t3-0123abcd-0123456789abcdef")), "known by its worktree");
    assert_eq!(identity(13), (Some("notes"), None));
    assert_eq!(identity(14), (None, None));
    assert_eq!(identity(15), (None, None));
}

#[test]
fn programs_are_named_after_what_they_run() {
    let cases: [(&str, &[&str], &str); 9] = [
        (
            "MainThread",
            &["/usr/bin/node-24", "--require", "x.cjs", "/a/node_modules/.bin/vite", "--port", "1"],
            "node vite",
        ),
        ("python3", &["python3", "-u", "train.py"], "python train.py"),
        ("python3", &["python3", "-m", "http.server"], "python http.server"),
        ("python3", &["python3", "-c", "print('secret')"], "python"),
        (
            "java",
            &["/jvm/java", "--add-opens=a=b", "-cp", "/x.jar", "org.gradle.GradleDaemon"],
            "java GradleDaemon",
        ),
        ("rustc", &["/toolchain/rustc", "--crate-name", "core"], "rustc"),
        ("MainThread", &["claude", "--verbose"], "claude"),
        ("postgres", &["postgres: writer process"], "postgres"),
        ("kworker/3:1-events", &[], "kworker"),
    ];
    for (command, arguments, expected) in cases {
        let arguments: Vec<String> = arguments.iter().map(|argument| (*argument).to_owned()).collect();
        assert_eq!(program(command, &arguments), expected);
    }
}

#[test]
fn cpu_time_is_counted_once_even_for_processes_nobody_saw() {
    let fixture = Fixture::new();
    let place = fixture.folder("Documents/Projects/build");
    for (pid, parent, name) in [(10, 1, "make"), (11, 10, "cc")] {
        fixture.start(&Fake {
            pid,
            parent,
            arguments: &[name],
            place: &place,
            thread: None,
        });
    }
    let mut processes = fixture.processes();
    let total = |spent: HashMap<Owner, u64>| spent.values().sum::<u64>();
    assert_eq!(total(processes.refresh()), 0, "time spent before the first look is not ours");

    fixture.spend(10, 1, 5, 0);
    fixture.spend(11, 10, 100, 0);
    assert_eq!(total(processes.refresh()), 105);

    fixture.exit(11);
    fixture.spend(10, 1, 5, 100 + 20 + 300);
    assert_eq!(
        total(processes.refresh()),
        320,
        "20 more ticks of cc and 300 of children that came and went between looks"
    );
    assert_eq!(total(processes.refresh()), 0);
}

#[derive(Clone, Copy)]
struct Life {
    parent: u32,
    own: u64,
    reaped: u64,
}

#[test]
fn cpu_time_is_counted_once_however_process_trees_end() {
    const INIT: u32 = 1;
    for seed in 1..=60 {
        let fixture = Fixture::new();
        let place = fixture.folder("Documents/Projects/build");
        let start = |pid, parent| {
            fixture.start(&Fake {
                pid,
                parent,
                arguments: &["cc"],
                place: &place,
                thread: None,
            });
        };
        let mut random = Random(seed);
        let mut alive = BTreeMap::from([(INIT, Life { parent: 0, own: 0, reaped: 0 })]);
        start(INIT, 0);
        let mut processes = fixture.processes();
        processes.refresh();
        let (mut really_spent, mut counted) = (0, 0);
        for next in 2..200 {
            let chosen = *alive.keys().nth(random.below(alive.len() as u64) as usize).unwrap();
            match random.below(5) {
                0 | 1 => {
                    start(next, chosen);
                    alive.insert(
                        next,
                        Life {
                            parent: chosen,
                            own: 0,
                            reaped: 0,
                        },
                    );
                }
                2 | 3 => {
                    let ticks = random.below(100);
                    really_spent += ticks;
                    alive.get_mut(&chosen).unwrap().own += ticks;
                }
                _ if chosen != INIT => {
                    let ended = alive.remove(&chosen).unwrap();
                    fixture.exit(chosen);
                    alive.get_mut(&ended.parent).unwrap().reaped += ended.own + ended.reaped;
                    for orphan in alive.values_mut().filter(|life| life.parent == chosen) {
                        orphan.parent = INIT;
                    }
                }
                _ => {}
            }
            if random.below(6) == 0 {
                for (pid, life) in &alive {
                    fixture.spend(*pid, life.parent, life.own, life.reaped);
                }
                counted += processes.refresh().values().sum::<u64>();
                assert_eq!(counted, really_spent, "seed {seed}, step {next}");
            }
        }
    }
}

#[test]
fn demand_is_what_would_be_resident_without_swap() {
    let levels = Levels {
        swap_used_bytes: 24 * GIBIBYTE,
        swap_resident_bytes: 10 * GIBIBYTE,
        ..levels(28 * GIBIBYTE)
    };
    assert_eq!(levels.demand_bytes(), 42 * GIBIBYTE);
}

#[test]
fn a_minute_without_samples_is_not_recorded() {
    assert!(Minute::new(0, Counters::default()).finish(Counters::default()).is_none());
}

#[test]
fn small_programs_of_a_project_are_kept_as_one() {
    let fixture = Fixture::new();
    let place = fixture.folder("Documents/Projects/game");
    for (pid, name) in [(10, "big"), (11, "tiny"), (12, "little")] {
        fixture.start(&Fake {
            pid,
            parent: 1,
            arguments: &[name],
            place: &place,
            thread: None,
        });
        if pid != 10 {
            let status = fixture.directory.path().join(format!("proc/{pid}/status"));
            fs::write(status, "RssAnon:\t1024 kB\nVmSwap:\t0 kB\n").unwrap();
        }
    }
    let mut processes = fixture.processes();
    let mut minute = Minute::new(0, Counters::default());
    for (pid, name) in [(10, "big"), (11, "tiny"), (12, "little")] {
        fs::write(
            fixture.directory.path().join(format!("proc/{pid}/stat")),
            format!("{pid} ({name}) S 1 0 0 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {pid} 0 0\n"),
        )
        .unwrap();
    }
    let spent = processes.refresh();
    minute.add(levels(0), &processes, spent);
    let (_, usage) = minute.finish(Counters::default()).unwrap();

    assert_eq!(usage.len(), 2);
    assert_eq!(usage[&owner(Some("game"), None, "big")].memory_mean, 150 * 1024 * 1024);
    assert_eq!(usage[&owner(Some("game"), None, SMALL_PROGRAMS)].memory_mean, 2 * 1024 * 1024);
}

#[test]
fn old_minutes_become_hours_without_losing_totals_or_peaks() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(&directory.path().join("usage.sqlite")).unwrap();
    let build = owner(Some("game"), Some("t3-1"), "rustc");
    for index in 0..60 {
        let mut system = minute(index * 60);
        system.demand_mean = 40 * GIBIBYTE;
        system.demand_max = if index == 30 { 90 * GIBIBYTE } else { 40 * GIBIBYTE };
        system.memory_stall_ms = 600;
        let usage = Usage {
            memory_mean: 6 * GIBIBYTE,
            memory_max: if index == 30 { 20 * GIBIBYTE } else { 6 * GIBIBYTE },
            cpu_ms: 60_000,
            ..Usage::default()
        };
        store
            .write_minute(
                &system,
                &if index <= 30 {
                    HashMap::from([(build.clone(), usage)])
                } else {
                    HashMap::new()
                },
            )
            .unwrap();
    }
    store
        .write_kill(&KilledProcess {
            time: 1800,
            pid: 7,
            owner: build,
            resident: 5,
        })
        .unwrap();
    let titles = HashMap::from([("t3-1".to_owned(), "Build the game".to_owned())]);
    let read = |store: &Store| View::read(&store.connection, "pc".to_owned(), Period { from: 0, to: HOUR }, &titles).unwrap();
    let rows = |store: &Store| -> i64 { store.connection.query_row("SELECT count(*) FROM usage", [], |row| row.get(0)).unwrap() };

    let before = read(&store);
    assert_eq!(rows(&store), 31);
    store.roll_up(MINUTES_KEPT_SECONDS + HOUR - 1).unwrap();
    assert_eq!(rows(&store), 31, "an hour is rolled up only once all of it is old");
    store.roll_up(MINUTES_KEPT_SECONDS + HOUR).unwrap();
    assert_eq!(rows(&store), 1);
    let after = read(&store);

    for view in [&before, &after] {
        assert_eq!(view.summary.seconds, HOUR);
        assert_eq!(view.summary.demand_max, 90 * GIBIBYTE);
        assert!((view.summary.memory_stall_seconds - 36.0).abs() < 1e-9);
        assert_eq!(view.projects[0].name, "game");
        assert_eq!(view.projects[0].memory_max, 20 * GIBIBYTE);
        assert!((view.projects[0].cpu_hours - 31.0 / 60.0).abs() < 1e-9);
        assert_eq!(view.chats[0].title.as_deref(), Some("Build the game"));
        assert_eq!(view.kills[0].title.as_deref(), Some("Build the game"));
    }
}

#[test]
fn kernel_kill_messages_are_parsed() {
    let kill = kills::parse(
        "1797972642.123456 kernel: Out of memory: Killed process 3917068 (Web Content (1)) total-vm:20877592kB, anon-rss:9766100kB, file-rss:16kB, shmem-rss:4kB, UID:1000",
    )
    .unwrap();
    assert_eq!((kill.time, kill.pid, kill.command.as_str()), (1_797_972_642, 3_917_068, "Web Content (1)"));
    assert_eq!(kill.resident_bytes, 9_766_100 * 1024);
}

#[test]
fn the_dashboard_can_be_started_again_after_its_port_was_taken() {
    let directory = tempfile::tempdir().unwrap();
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = taken.local_addr().unwrap();
    let home = directory.path().to_owned();
    let database = home.join("usage.sqlite");
    let queue = Queue::new("pc".to_owned(), home.clone(), &database, Box::new(ThisMachine)).unwrap();
    let dashboard = Arc::new(Dashboard {
        machine: "pc".to_owned(),
        home,
        database,
        queue: Arc::new(queue),
        port: address.port(),
        peers: vec!["laptop".to_owned()],
    });
    assert!(Arc::clone(&dashboard).listen(address).is_err());
    drop(taken);
    thread::spawn(move || dashboard.listen(address));

    let mut stream = (0..100)
        .find_map(|_| {
            thread::sleep(Duration::from_millis(20));
            TcpStream::connect(address).ok()
        })
        .unwrap();
    write!(stream, "GET /machines HTTP/1.0\r\nConnection: close\r\n\r\n").unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.ends_with(r#"["pc","laptop"]"#));
}
