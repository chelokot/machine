mod random;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use machine::queue::group::Group;
use machine::queue::guard::{Call, advice, first_time, heavy_in};
use machine::queue::health::{Gpu, Health, kernel_problems};
use machine::queue::plan::{Capacity, GIBIBYTE, Need, Obstacle, PATIENCE_SECONDS, Running, Waiting, decide, guess_or_seen, order};
use machine::queue::server::{Host, Queue};
use machine::queue::words::{kind, parse_bytes};
use machine::usage::store::Store;
use random::Random;

fn random_need(random: &mut Random) -> Need {
    Need {
        cores: random.below(200) as f64 / 10.0,
        memory: random.below(80) * GIBIBYTE,
        vram: if random.below(3) == 0 { random.below(30) * GIBIBYTE } else { 0 },
    }
}

fn idle() -> Capacity {
    Capacity {
        cores: 16.0,
        memory_total: 64 * GIBIBYTE,
        memory_available: 60 * GIBIBYTE,
        vram_total: 24 * GIBIBYTE,
        vram_available: 22 * GIBIBYTE,
    }
}

fn waiting(need: Need, since: i64) -> Waiting {
    Waiting {
        need,
        short: false,
        urgent: false,
        since,
    }
}

#[test]
fn admitted_commands_never_promise_more_than_the_machine_has() {
    let mut random = Random(42);
    for _ in 0..20_000 {
        let capacity = Capacity {
            memory_available: random.below(64) * GIBIBYTE,
            vram_available: random.below(24) * GIBIBYTE,
            ..idle()
        };
        let running: Vec<Running> = (0..random.below(5))
            .map(|_| Running {
                need: capacity.limit(random_need(&mut random)),
                memory_used: random.below(40) * GIBIBYTE,
                vram_used: random.below(10) * GIBIBYTE,
            })
            .collect();
        let queue: Vec<Waiting> = (0..random.below(8))
            .map(|_| Waiting {
                short: random.below(3) == 0,
                urgent: random.below(4) == 0,
                since: random.below(PATIENCE_SECONDS as u64) as i64,
                need: random_need(&mut random),
            })
            .collect();
        let decisions = decide(&capacity, &running, &queue, PATIENCE_SECONDS);
        let started: Vec<Need> = queue
            .iter()
            .zip(&decisions)
            .filter(|(_, decision)| decision.is_none())
            .map(|(job, _)| capacity.limit(job.need))
            .collect();
        if started.is_empty() {
            continue;
        }
        let new_memory: u64 = started.iter().map(|need| need.memory).sum();
        let owed: u64 = running.iter().map(|job| job.need.memory.saturating_sub(job.memory_used)).sum();
        let on_the_processor = |need: &&Need| need.vram == 0 && need.cores > 0.0;
        let cores: f64 = started
            .iter()
            .filter(on_the_processor)
            .chain(running.iter().map(|job| &job.need))
            .map(|need| need.cores)
            .sum();
        assert!(new_memory == 0 || new_memory + owed <= capacity.memory_available);
        assert!(started.iter().map(|need| need.vram).sum::<u64>() <= capacity.vram_available);
        assert!(cores <= capacity.cores + 1e-9 || !started.iter().any(|need| on_the_processor(&need)));
    }
}

#[test]
fn a_patient_command_starts_once_nothing_else_runs_however_big_it_is() {
    let mut random = Random(7);
    for _ in 0..2_000 {
        let capacity = Capacity {
            memory_available: random.below(64) * GIBIBYTE,
            vram_available: random.below(24) * GIBIBYTE,
            ..idle()
        };
        let queue: Vec<Waiting> = (0..1 + random.below(6))
            .map(|_| waiting(random_need(&mut random), random.below(100) as i64))
            .collect();
        assert_eq!(
            decide(&capacity, &[], &queue, PATIENCE_SECONDS + 100)[order(&queue, PATIENCE_SECONDS + 100)[0]],
            None
        );
    }
}

#[test]
fn small_commands_pass_a_big_one_only_until_it_has_waited_long_enough() {
    let small = Need {
        cores: 1.0,
        memory: GIBIBYTE,
        vram: 0,
    };
    let big = Need { cores: 16.0, ..small };
    let running = [Running {
        need: Need { cores: 8.0, ..small },
        memory_used: GIBIBYTE,
        vram_used: 0,
    }];
    let queue = [waiting(big, 0), waiting(small, 10)];
    assert_eq!(decide(&idle(), &running, &queue, 20), [Some(Obstacle::Cores), None]);
    assert_eq!(
        decide(&idle(), &running, &queue, PATIENCE_SECONDS + 1),
        [Some(Obstacle::Cores), Some(Obstacle::Turn)]
    );
}

#[test]
fn a_render_does_not_wait_for_the_processor_and_urgent_work_does_not_pass_it_forever() {
    let render = Need {
        cores: 2.0,
        memory: GIBIBYTE,
        vram: 4 * GIBIBYTE,
    };
    let build = Need {
        cores: 16.0,
        vram: 0,
        ..render
    };
    let running = [Running {
        need: build,
        memory_used: GIBIBYTE,
        vram_used: 0,
    }];
    let urgent = Waiting {
        need: build,
        short: false,
        urgent: true,
        since: 100,
    };
    let both = [urgent, waiting(render, 0)];
    assert_eq!(decide(&idle(), &running, &both, 200), [Some(Obstacle::Cores), None]);
    assert_eq!(order(&both, 200), [0, 1]);
    assert_eq!(order(&both, PATIENCE_SECONDS + 1), [1, 0]);
    let patient = [waiting(build, 0), waiting(render, 10), waiting(build, 20)];
    assert_eq!(
        decide(&idle(), &running, &patient, PATIENCE_SECONDS + 1),
        [Some(Obstacle::Cores), None, Some(Obstacle::Turn)]
    );
}

#[test]
fn short_commands_go_before_long_ones_but_not_before_urgent_or_patient_ones() {
    let need = Need {
        cores: 12.0,
        memory: GIBIBYTE,
        vram: 0,
    };
    let short = Waiting {
        short: true,
        ..waiting(need, 30)
    };
    let urgent = Waiting {
        urgent: true,
        ..waiting(need, 20)
    };
    let queue = [waiting(need, 0), waiting(need, 10), urgent, short];
    assert_eq!(order(&queue, 40), [2, 3, 0, 1]);
    assert_eq!(order(&queue, PATIENCE_SECONDS + 5), [0, 2, 3, 1]);
    assert_eq!(decide(&idle(), &[], &[waiting(need, 0), short], 40), [Some(Obstacle::Cores), None]);
}

#[test]
fn a_guess_about_gpu_memory_holds_others_back_only_for_a_minute() {
    let capacity = Capacity {
        vram_available: 9 * GIBIBYTE,
        ..idle()
    };
    let render = Need {
        cores: 4.0,
        memory: GIBIBYTE,
        vram: 4 * GIBIBYTE,
    };
    let after = |ran: i64| {
        let running = Running {
            need: Need {
                vram: guess_or_seen(8 * GIBIBYTE, 0, ran),
                ..render
            },
            memory_used: GIBIBYTE,
            vram_used: 0,
        };
        decide(&capacity, &[running], &[waiting(render, 0)], 1)
    };
    assert_eq!(after(5), [Some(Obstacle::Vram)]);
    assert_eq!(after(60), [None]);
}

#[test]
fn a_guess_about_cores_holds_others_back_only_for_a_minute() {
    let script = Need {
        cores: 4.0,
        memory: GIBIBYTE,
        vram: 0,
    };
    let after = |ran: i64, seen: f64| {
        let running = Running {
            need: Need {
                cores: guess_or_seen(script.cores, seen, ran),
                ..script
            },
            memory_used: GIBIBYTE,
            vram_used: 0,
        };
        decide(&idle(), &[running; 4], &[waiting(script, 0)], 1)
    };
    assert_eq!(after(5, 0.5), [Some(Obstacle::Cores)]);
    assert_eq!(after(60, 0.5), [None]);
    assert_eq!(after(60, 4.0), [Some(Obstacle::Cores)], "a script that does use its cores keeps them");
}

#[test]
fn heavy_commands_are_found_wherever_agents_put_them() {
    for (script, found) in [
        ("cargo build --release", Some("cargo build")),
        ("cd web && RUSTFLAGS=-g nice -n 15 cargo +nightly test", Some("cargo test")),
        ("timeout 900 blender -b scene.blend -a", Some("blender")),
        ("ssh server 'cd /srv/game && cargo test --release'", Some("cargo test")),
        ("ssh server \"bash -lc 'pnpm run build'\"", Some("pnpm build")),
        ("ssh server bash -s <<'E'\ncd x\n./gradlew assemble\nE\n", Some("gradlew")),
        ("podman exec -w /x dev npx vite build", Some("vite build")),
        ("for i in 1 2; do cargo bench; done", Some("cargo bench")),
        ("podman build -t x .", Some("podman build")),
        ("git commit -m 'Make cargo build faster'", None),
        ("rg 'cargo build' docs | head", None),
        ("cat > notes.md <<'E'\ncargo build\nE\nls", None),
        ("blender --version; cargo --version", None),
        ("echo cargo build", None),
        ("cargo fmt # then cargo build", None),
        ("machine run -- cargo build", None),
        ("ssh server 'machine run --gpu -- blender -b x.blend'", None),
        ("ls make", None),
        ("bun install", None),
    ] {
        assert_eq!(heavy_in(script).as_deref(), found, "{script}");
    }
}

#[test]
fn the_guard_advises_in_listed_projects_and_never_stops_a_command() {
    let call = |cwd: &str, command: &str| -> Call {
        serde_json::from_value(serde_json::json!({"session_id": "a", "cwd": cwd, "tool_input": {"command": command}})).unwrap()
    };
    let projects = ["game".to_owned()];
    let output = advice(&call("/home/me/game", "cargo build"), &projects).unwrap();
    assert!(output["hookSpecificOutput"]["additionalContext"].as_str().unwrap().contains("machine run"));
    assert!(output["hookSpecificOutput"].get("permissionDecision").is_none());
    assert!(advice(&call("/home/me", "ssh pc 'cd game && cargo build'"), &projects).is_some());
    assert!(advice(&call("/home/me/site", "cargo build"), &projects).is_none());
    assert!(advice(&call("/home/me/game", "git status"), &projects).is_none());
}

#[test]
fn every_agent_is_advised_once() {
    let told = tempfile::tempdir().unwrap();
    let call = |agent: Option<&str>| -> Call {
        serde_json::from_value(serde_json::json!({"session_id": "a", "agent_id": agent, "cwd": "/", "tool_input": {"command": "make"}})).unwrap()
    };
    let heard = [None, None, Some("helper"), Some("helper")].map(|agent| first_time(&call(agent), told.path()).unwrap());
    assert_eq!(heard, [true, false, true, false]);
}

#[test]
fn commands_are_recognised_by_what_they_do() {
    let kind_of = |words: &[&str]| kind(&words.iter().map(|word| (*word).to_owned()).collect::<Vec<_>>());
    assert_eq!(kind_of(&["cargo", "+nightly", "build", "-p", "core"]), "cargo build");
    assert_eq!(kind_of(&["bash", "-lc", "python3 train.py --seed 4"]), "python3 train.py");
    assert_eq!(
        kind_of(&["bash", "-eo", "pipefail", "-c", "cd web && export A=1; cargo test -p core | tail"]),
        "cargo test"
    );
    assert_eq!(kind_of(&["bash", "--noprofile", "--norc", "-c", "node boot.mjs"]), "node boot.mjs");
    assert_eq!(kind_of(&["/usr/bin/make"]), "make");
    assert_eq!(parse_bytes("1.5G").unwrap(), 3 << 29);
    assert!(parse_bytes("12").is_err());
}

#[test]
fn unreadable_and_failing_storage_is_a_problem_but_a_quiet_journal_is_not() {
    assert!(kernel_problems(false, "-- No entries --\n", "").is_empty());
    assert!(kernel_problems(false, "", "No journal files were found.")[0].contains("cannot be read"));
    assert!(kernel_problems(true, "BTRFS error a\nBTRFS error b\n", "")[0].contains("2 storage"));
}

#[derive(Default)]
struct Seen {
    adopted: AtomicU64,
    stopped: Mutex<Vec<u32>>,
}

struct FakeGroup {
    seen: Arc<Seen>,
}

impl Group for FakeGroup {
    fn cpu_ms(&self) -> Result<u64> {
        Ok(16_000)
    }

    fn memory(&self) -> Result<u64> {
        Ok(2 * GIBIBYTE)
    }

    fn vram(&self) -> u64 {
        0
    }

    fn stop_everything_but(&self, keep: u32) -> Result<usize> {
        self.seen.stopped.lock().unwrap().push(keep);
        Ok(0)
    }
}

struct FakeHost {
    seen: Arc<Seen>,
}

impl Host for FakeHost {
    fn capacity(&self, _: bool) -> Result<Capacity> {
        Ok(idle())
    }

    fn adopt(&self, _: u32, _: &str) -> Result<Box<dyn Group>> {
        self.seen.adopted.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FakeGroup { seen: Arc::clone(&self.seen) }))
    }
}

struct Pc {
    directory: tempfile::TempDir,
    queue: Arc<Queue>,
    seen: Arc<Seen>,
}

impl Pc {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("usage.sqlite");
        drop(Store::open(&database).unwrap());
        let seen = Arc::new(Seen::default());
        let host = Box::new(FakeHost { seen: Arc::clone(&seen) });
        let queue = Arc::new(Queue::new("pc".to_owned(), directory.path().to_owned(), &database, host).unwrap());
        let socket = directory.path().join("machine-queue.sock");
        let listening = Arc::clone(&queue);
        let path = socket.clone();
        thread::spawn(move || listening.listen(&path));
        until(|| socket.exists());
        Self { directory, queue, seen }
    }

    fn project(&self) -> PathBuf {
        let project = self.directory.path().join("Documents/Projects/game");
        std::fs::create_dir_all(&project).unwrap();
        project
    }

    fn start(&self, arguments: &[&str]) -> Child {
        machine(self.directory.path(), &self.project(), arguments).spawn().unwrap()
    }

    fn brief(&self) -> String {
        self.queue.brief().unwrap()
    }
}

fn machine(runtime: &Path, directory: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_machine"));
    command
        .args(arguments)
        .current_dir(directory)
        .env("XDG_RUNTIME_DIR", runtime)
        .env_remove("MACHINE_JOB")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn until(ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(Instant::now() < deadline, "nothing happened in 20 seconds");
        thread::sleep(Duration::from_millis(20));
    }
}

fn error(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_command_that_does_not_fit_waits_for_the_one_that_runs_and_both_keep_their_results() {
    let pc = Pc::new();
    let gate = pc.directory.path().join("gate");
    let first = pc.start(&[
        "run",
        "--cores",
        "16",
        "--",
        "sh",
        "-c",
        &format!("until [ -e {} ]; do sleep 0.05; done; echo built", gate.display()),
    ]);
    until(|| pc.brief().contains("running: `until"));
    let second = pc.start(&["run", "--cores", "16", "--", "sh", "-c", "echo tested; exit 7"]);
    until(|| pc.brief().contains("waiting: `echo tested`"));
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(pc.seen.adopted.load(Ordering::SeqCst), 1);
    std::fs::write(&gate, "").unwrap();

    let first = first.wait_with_output().unwrap();
    assert_eq!((first.status.code(), first.stdout.as_slice()), (Some(0), b"built\n".as_slice()));
    let second = second.wait_with_output().unwrap();
    assert_eq!((second.status.code(), second.stdout.as_slice()), (Some(7), b"tested\n".as_slice()));
    assert!(error(&second).contains("the processor is taken"), "{}", error(&second));
    assert!(!pc.brief().contains("running:"));
}

#[test]
fn a_killed_command_frees_its_place_and_takes_its_children_with_it() {
    let pc = Pc::new();
    let mut first = pc.start(&["run", "--cores", "16", "--", "sleep", "60"]);
    until(|| pc.brief().contains("running: `sleep 60`"));
    let second = pc.start(&["run", "--cores", "16", "--", "echo", "next"]);
    until(|| pc.brief().contains("waiting: `echo next`"));
    first.kill().unwrap();
    first.wait().unwrap();
    assert_eq!(second.wait_with_output().unwrap().stdout, b"next\n");
    assert!(pc.seen.stopped.lock().unwrap().contains(&first.id()));
}

#[test]
fn the_queue_learns_what_a_command_needs() {
    let pc = Pc::new();
    let build = ["run", "--cores", "16", "--", "sh", "-c", "sleep 2"];
    assert!(pc.start(&build).wait().unwrap().success());
    let again: Vec<Child> = (0..2).map(|_| pc.start(&build)).collect();
    until(|| pc.brief().matches("usually 2 s").count() == 2);
    for run in again {
        assert!(run.wait_with_output().unwrap().status.success());
    }
}

#[test]
fn work_done_elsewhere_teaches_nothing_and_is_asked_to_queue_there() {
    let pc = Pc::new();
    let ssh = pc.directory.path().join("ssh");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_machine"), &ssh).unwrap();
    let remote = ["run", "--", ssh.to_str().unwrap(), "run", "--", "sleep", "2"];
    assert!(pc.start(&remote).wait().unwrap().success());
    let again = pc.start(&remote);
    until(|| pc.brief().contains("running: `ssh run`"));
    assert!(!pc.brief().contains("usually"));
    assert!(error(&again.wait_with_output().unwrap()).contains("put `machine run` inside"));
}

#[test]
fn gpu_work_is_refused_while_the_gpu_hangs_and_other_work_goes_on() {
    let pc = Pc::new();
    pc.queue.watch.set(Health {
        gpu: Gpu::HungSince(0),
        problems: Vec::new(),
    });
    assert!(pc.brief().contains("GPU compute has been hung"));
    let render = pc.start(&["run", "--gpu", "--", "echo", "rendered"]).wait_with_output().unwrap();
    assert_eq!((render.status.code(), render.stdout.len()), (Some(75), 0));
    assert!(error(&render).contains("Waiting will not help"));
    assert!(pc.start(&["run", "--", "true"]).wait().unwrap().success());
}

#[test]
fn a_reason_to_go_past_the_queue_is_accepted_at_once() {
    let pc = Pc::new();
    let mut running = pc.start(&["run", "--cores", "16", "--", "sleep", "60"]);
    until(|| pc.brief().contains("running: `sleep 60`"));
    let direct = pc
        .start(&["run", "--direct", "fixing production", "--", "echo", "now"])
        .wait_with_output()
        .unwrap();
    assert_eq!(direct.stdout, b"now\n");
    running.kill().unwrap();
    running.wait().unwrap();
}

#[test]
fn a_report_reaches_every_agent_until_it_is_fixed() {
    let pc = Pc::new();
    let say = |arguments: &[&str]| String::from_utf8(pc.start(arguments).wait_with_output().unwrap().stdout).unwrap();
    assert!(say(&["report", "The registry mirror is down"]).contains("report 1"));
    assert!(say(&["brief"]).contains("by game): The registry mirror is down"));
    assert!(say(&["report", "--fixed", "1"]).contains("closed"));
    assert!(!say(&["brief"]).contains("mirror"));
}

#[test]
fn without_a_queue_commands_still_run() {
    let directory = tempfile::tempdir().unwrap();
    let output = machine(directory.path(), directory.path(), &["run", "--", "sh", "-c", "echo ok; exit 3"])
        .output()
        .unwrap();
    assert_eq!((output.status.code(), output.stdout.as_slice()), (Some(3), b"ok\n".as_slice()));
    assert!(error(&output).contains("the queue is not running"));
}
