use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use machine::desktop;
use machine::git::{Checkout, Repo};
use machine::handoff;
use machine::kube;
use machine::queue::guard::{self, Call};
use machine::queue::server::{Queue, ThisMachine};
use machine::queue::wire::{self, Ask, Declared, Request};
use machine::queue::{client, health, words};
use machine::record::{self, Action, Change, Manager};
use machine::serve::{self, Listener, Runner};
use machine::tools;
use machine::usage::store::Store;
use machine::usage::view::{self, Period, View};
use machine::usage::web::Dashboard;
use machine::usage::{self, observe, titles};

const DASHBOARD_RETRY: Duration = Duration::from_secs(30);

#[derive(Parser)]
#[command(version, about = "Declarative, self-recording Fedora Silverblue workstation")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    #[command(about = "Record a package manager invocation that already succeeded")]
    Record {
        manager: Manager,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    #[command(hide = true)]
    Apply { manager: Manager, action: Action, specs: Vec<String> },
    #[command(about = "Commit the current desktop state and tools installed in home to the repositories")]
    Capture,
    #[command(about = "List programs in home that no repository declares")]
    Status,
    #[command(about = "Capture local changes, pull the machine repository and apply it with home-manager")]
    Sync,
    #[command(about = "Clone the machine repository and apply a host configuration for the first time")]
    Bootstrap { host: String },
    #[command(about = "Serve this machine's status and run commands signed by the Loylex gateway, on the tailnet address only")]
    Serve {
        #[arg(long, help = "The gateway's P-256 public key, SEC1 in base64url")]
        key: String,
        #[arg(long)]
        port: u16,
        #[arg(long, help = "Run commands in this container instead of on the host")]
        container: Option<String>,
    },
    #[command(about = "Record what memory, CPU and GPU are spent on and serve the dashboard on the tailnet address")]
    Observe {
        #[arg(long)]
        port: u16,
        #[arg(long, help = "Another observed machine whose dashboard this one can show")]
        peer: Vec<String>,
        #[arg(long, help = "The HIP library used to check every minute that GPU compute still works")]
        hip: Option<PathBuf>,
    },
    #[command(about = "Run a heavy command when this machine has room for it")]
    Run {
        #[arg(long, help = "Processor threads it needs, used until a run of it has been measured")]
        cores: Option<f64>,
        #[arg(long, value_parser = words::parse_bytes, help = "Memory it needs, like 12G, used until a run of it has been measured")]
        memory: Option<u64>,
        #[arg(long, help = "It computes on the GPU")]
        gpu: bool,
        #[arg(long, value_parser = words::parse_bytes, help = "GPU memory it needs, like 6G, used until a run of it has been measured")]
        vram: Option<u64>,
        #[arg(long, value_name = "WHY", help = "Go before everything that is not urgent")]
        urgent: Option<String>,
        #[arg(long, value_name = "WHY", help = "Start immediately, past the queue; the reason is recorded")]
        direct: Option<String>,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    #[command(about = "Show agents the state of every machine: room, problems, queue, busy projects and open reports")]
    Brief,
    #[command(about = "Tell every agent about something broken on this machine, or that it is fixed")]
    Report {
        #[arg(required_unless_present = "fixed")]
        text: Option<String>,
        #[arg(long, value_name = "ID", conflicts_with = "text")]
        fixed: Option<i64>,
    },
    #[command(
        hide = true,
        about = "Claude Code PreToolUse hook: tell an agent once that a heavy command in a listed project bypassed the queue"
    )]
    Guard {
        #[arg(long, help = "A file with one project name per line")]
        projects: PathBuf,
    },
    #[command(hide = true, about = "Claude Code tool hook: ask a subagent whose context is past the limit for a handoff")]
    Handoff { tokens: u64 },
    #[command(hide = true)]
    ProbeGpu { library: PathBuf },
    #[command(
        hide = true,
        about = "Kubernetes credential plugin: run another plugin only when the credential it printed last is about to expire"
    )]
    KubeCredential {
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    #[command(about = "Summarize recorded memory, CPU and GPU usage by project, chat and program")]
    Usage {
        #[arg(long, default_value_t = 24)]
        hours: i64,
        #[arg(long)]
        json: bool,
    },
}

struct Account {
    name: String,
    uid: u32,
    gid: u32,
    home: PathBuf,
}

fn sudo_account() -> Result<Option<Account>> {
    let Ok(name) = env::var("SUDO_USER") else { return Ok(None) };
    if !rustix::process::geteuid().is_root() {
        return Ok(None);
    }
    let passwd = fs::read_to_string("/etc/passwd")?;
    let fields: Vec<&str> = passwd
        .lines()
        .map(|line| line.split(':').collect::<Vec<&str>>())
        .find(|fields| fields.len() == 7 && fields[0] == name)
        .with_context(|| format!("{name} is not in /etc/passwd"))?;
    Ok(Some(Account {
        uid: fields[2].parse()?,
        gid: fields[3].parse()?,
        home: PathBuf::from(fields[5]),
        name,
    }))
}

fn action_name(action: Action) -> &'static str {
    match action {
        Action::Add => "add",
        Action::Remove => "remove",
    }
}

fn home() -> Result<PathBuf> {
    Ok(PathBuf::from(env::var("HOME").context("HOME is not set")?))
}

fn record(manager: Manager, args: &[String]) -> Result<()> {
    let Some(change) = record::parse(manager, args) else { return Ok(()) };
    if env::var("MACHINE_RECORD").is_ok_and(|value| value == "0") {
        return Ok(());
    }
    let account = sudo_account()?;
    if account.is_none() && rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let mut command = Command::new(env::current_exe()?);
    command
        .args(["apply", manager.name(), action_name(change.action)])
        .args(&change.specs)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    if let Some(account) = &account {
        let runtime = format!("/run/user/{}", account.uid);
        command
            .uid(account.uid)
            .gid(account.gid)
            .current_dir(&account.home)
            .env_clear()
            .envs(env::vars().filter(|(name, _)| name == "PATH" || name.starts_with("MACHINE_")))
            .env("HOME", &account.home)
            .env("USER", &account.name)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={runtime}/bus"));
    }
    command.spawn()?;
    eprintln!(
        "machine: recording {} {} ({}) -> {}",
        action_name(change.action),
        change.specs.join(" "),
        manager.name(),
        manager.repo().name()
    );
    Ok(())
}

fn apply(change: Change) -> Result<()> {
    let home = home()?;
    let result = record::apply(&change.manager.repo().target(&home), &change);
    if let Err(error) = &result {
        let log = home.join(".local/state/machine/record.log");
        fs::create_dir_all(log.parent().context("log path has no parent")?)?;
        let mut file = OpenOptions::new().create(true).append(true).open(log)?;
        writeln!(
            file,
            "{} {} {}: {error:#}",
            change.manager.name(),
            action_name(change.action),
            change.specs.join(" ")
        )?;
    }
    result
}

fn switch(root: &Path, host: &str) -> Result<()> {
    let flake = format!("{}#{}@{host}", root.display(), env::var("USER").context("USER is not set")?);
    let status = Command::new("nix")
        .args([
            "run",
            &format!("{}#home-manager", root.display()),
            "--",
            "switch",
            "-b",
            "backup",
            "--flake",
            &flake,
        ])
        .status()
        .context("nix is not available")?;
    if !status.success() {
        bail!("home-manager switch --flake {flake} failed");
    }
    Ok(())
}

fn state(home: &Path) -> PathBuf {
    home.join(".local/state/machine")
}

fn capture(checkout: &Checkout, home: &Path, host: &str) -> Result<bool> {
    desktop::capture(&checkout.root, home, &state(home))?;
    checkout.commit(&desktop::CAPTURED, &format!("Capture desktop state of {host}"))
}

fn capture_tools(home: &Path, host: &str) -> Result<()> {
    let checkout = Checkout::open(&Repo::Dev.target(home))?;
    checkout.pull()?;
    tools::capture(&checkout.root, home, &state(home))?;
    if checkout.commit(&tools::CAPTURED, &format!("Capture tools installed on {host}"))? {
        checkout.push()?;
    }
    Ok(())
}

fn status(home: &Path) -> Result<()> {
    let undeclared = tools::undeclared(home, &env::var("PATH").context("PATH is not set")?)?;
    if undeclared.is_empty() {
        println!("Everything installed in home is declared.");
    } else {
        println!("Installed in home but not declared:");
        for line in undeclared {
            println!("  {line}");
        }
    }
    Ok(())
}

fn host(home: &Path) -> Result<String> {
    let path = home.join(".config/machine/host");
    Ok(fs::read_to_string(&path)
        .with_context(|| format!("{} is missing, run machine bootstrap <host> first", path.display()))?
        .trim()
        .to_owned())
}

fn hostname() -> Result<String> {
    Ok(fs::read_to_string("/proc/sys/kernel/hostname")?.trim().to_owned())
}

fn observe(home: PathBuf, port: u16, peers: Vec<String>, hip: Option<PathBuf>) -> Result<()> {
    let database = state(&home).join("usage.sqlite");
    fs::create_dir_all(state(&home))?;
    let machine = hostname()?;
    let peers: Vec<String> = peers.into_iter().filter(|peer| *peer != machine).collect();
    drop(Store::open(&database)?);
    let queue = Arc::new(Queue::new(machine.clone(), home.clone(), &database, Box::new(ThisMachine))?.with_peers(peers.clone(), port));
    let watch = Arc::clone(&queue.watch);
    let watched_home = home.clone();
    thread::spawn(move || watch.run(Path::new("/"), &watched_home, hip));
    let listening = Arc::clone(&queue);
    thread::spawn(move || {
        if let Err(error) = listening.listen(&wire::socket()) {
            eprintln!("machine: no queue: {error:#}");
        }
    });
    let dashboard = Dashboard {
        peers,
        queue,
        machine,
        home: home.clone(),
        database: database.clone(),
        port,
    };
    let dashboard = Arc::new(dashboard);
    thread::spawn(move || {
        loop {
            let served = serve::tailnet_address().and_then(|address| Arc::clone(&dashboard).listen(SocketAddr::new(address, port)));
            if let Err(error) = served {
                eprintln!("machine: no dashboard yet: {error:#}");
            }
            thread::sleep(DASHBOARD_RETRY);
        }
    });
    observe::run(Path::new("/"), home, &database)
}

fn usage(home: &Path, hours: i64, json: bool) -> Result<()> {
    let to = usage::now();
    let connection = view::open(&state(home).join("usage.sqlite"))?;
    let period = Period { from: to - hours * 3600, to };
    let view = View::read(&connection, hostname()?, period, &titles::read(home)?)?;
    println!("{}", if json { serde_json::to_string(&view)? } else { view.text() });
    Ok(())
}

fn chat() -> Option<String> {
    env::var("T3CODE_THREAD_ID").ok()
}

fn report(text: Option<String>, fixed: Option<i64>) -> Result<()> {
    let question = match (text, fixed) {
        (_, Some(id)) => Ask::Fixed { id },
        (text, None) => Ask::Report {
            text: text.context("say what is broken")?,
            directory: env::current_dir()?,
            chat: chat(),
        },
    };
    println!("{}", client::ask(&wire::socket(), &question)?);
    Ok(())
}

fn guard(projects: &Path) -> Result<()> {
    if !projects.exists() {
        return Ok(());
    }
    let call: Call = serde_json::from_reader(std::io::stdin())?;
    let projects: Vec<String> = fs::read_to_string(projects)?
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    if let Some(advice) = guard::advice(&call, &projects)
        && guard::first_time(&call, &wire::runtime().join("machine-told"))?
    {
        println!("{advice}");
    }
    Ok(())
}

fn kube_credential(command: &[String]) -> Result<()> {
    let identity: Vec<(String, String)> = env::vars().filter(|(name, _)| name.starts_with("AWS_")).collect();
    print!("{}", kube::credential(command, &identity, &wire::runtime().join("machine-kube"))?);
    Ok(())
}

fn handoff(tokens: u64) -> Result<()> {
    if let Some(notice) = handoff::notice(&serde_json::from_reader(std::io::stdin())?, tokens)? {
        println!("{notice}");
    }
    Ok(())
}

fn finish(result: Result<ExitCode>) -> ExitCode {
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("machine: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let result = match Cli::parse().command {
        Commands::Run {
            cores,
            memory,
            gpu,
            vram,
            urgent,
            direct,
            command,
        } => {
            return finish(env::current_dir().map_err(Into::into).and_then(|directory| {
                let request = Request {
                    command,
                    directory,
                    chat: chat(),
                    declared: Declared { cores, memory, vram, gpu },
                    urgent,
                    direct,
                    since: None,
                    started: None,
                };
                Ok(ExitCode::from(u8::try_from(client::run(&wire::socket(), request)?)?))
            }));
        }
        Commands::Brief => client::ask(&wire::socket(), &Ask::Brief).map(|brief| println!("{brief}")),
        Commands::Report { text, fixed } => report(text, fixed),
        Commands::Guard { projects } => guard(&projects),
        Commands::Handoff { tokens } => handoff(tokens),
        Commands::ProbeGpu { library } => health::probe(&library),
        Commands::KubeCredential { command } => kube_credential(&command),
        Commands::Record { manager, args } => record(manager, &args),
        Commands::Apply { manager, action, specs } => apply(Change { manager, action, specs }),
        Commands::Capture => home().and_then(|home| {
            let host = host(&home)?;
            let checkout = Checkout::open(&Repo::Machine.target(&home))?;
            capture(&checkout, &home, &host)?;
            checkout.pull()?;
            checkout.push()?;
            capture_tools(&home, &host)
        }),
        Commands::Status => home().and_then(|home| status(&home)),
        Commands::Sync => home().and_then(|home| {
            let host = host(&home)?;
            let checkout = Checkout::open(&Repo::Machine.target(&home))?;
            capture(&checkout, &home, &host)?;
            checkout.pull()?;
            checkout.push()?;
            capture_tools(&home, &host)?;
            Checkout::open(&Repo::Agents.target(&home))?.pull()?;
            Checkout::open(&Repo::Oriane.target(&home))?.pull()?;
            switch(&checkout.root, &host)?;
            desktop::apply(&checkout.root, &state(&home))?;
            desktop::export_container_apps(&checkout.root, &home, &env::var("USER")?)
        }),
        Commands::Bootstrap { host } => home().and_then(|home| {
            let checkout = Checkout::open(&Repo::Machine.target(&home))?;
            checkout.pull()?;
            Checkout::open(&Repo::Agents.target(&home))?.pull()?;
            Checkout::open(&Repo::Oriane.target(&home))?.pull()?;
            switch(&checkout.root, &host)?;
            desktop::apply(&checkout.root, &state(&home))?;
            desktop::export_container_apps(&checkout.root, &home, &env::var("USER")?)
        }),
        Commands::Serve { key, port, container } => home().and_then(|home| {
            let listener = Listener::bind(
                SocketAddr::new(serve::tailnet_address()?, port),
                serve::verifying_key(&key)?,
                Runner { container, home },
            )?;
            eprintln!("machine: serving on {}", listener.address());
            listener.run();
            Ok(())
        }),
        Commands::Observe { port, peer, hip } => home().and_then(|home| observe(home, port, peer, hip)),
        Commands::Usage { hours, json } => home().and_then(|home| usage(&home, hours, json)),
    };
    finish(result.map(|()| ExitCode::SUCCESS))
}
