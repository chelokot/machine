use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use machine::desktop;
use machine::git::{Checkout, Repo};
use machine::record::{self, Action, Change, Manager};
use machine::serve::{self, Listener, Runner};
use machine::tools;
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

fn observe(home: PathBuf, port: u16, peers: Vec<String>) -> Result<()> {
    let database = state(&home).join("usage.sqlite");
    fs::create_dir_all(state(&home))?;
    let machine = hostname()?;
    let dashboard = Dashboard {
        peers: peers.into_iter().filter(|peer| *peer != machine).collect(),
        machine,
        home: home.clone(),
        database: database.clone(),
        port,
    };
    thread::spawn(move || {
        let address = loop {
            match serve::tailnet_address() {
                Ok(address) => break address,
                Err(error) => eprintln!("machine: no dashboard yet: {error:#}"),
            }
            thread::sleep(DASHBOARD_RETRY);
        };
        if let Err(error) = dashboard.listen(SocketAddr::new(address, port)) {
            eprintln!("machine: {error:#}");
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

fn main() -> ExitCode {
    let result = match Cli::parse().command {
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
            switch(&checkout.root, &host)?;
            desktop::apply(&checkout.root, &state(&home))?;
            desktop::export_container_apps(&checkout.root, &home, &env::var("USER")?)
        }),
        Commands::Bootstrap { host } => home().and_then(|home| {
            let checkout = Checkout::open(&Repo::Machine.target(&home))?;
            checkout.pull()?;
            Checkout::open(&Repo::Agents.target(&home))?.pull()?;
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
        Commands::Observe { port, peer } => home().and_then(|home| observe(home, port, peer)),
        Commands::Usage { hours, json } => home().and_then(|home| usage(&home, hours, json)),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("machine: {error:#}");
            ExitCode::FAILURE
        }
    }
}
