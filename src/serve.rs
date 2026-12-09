use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, VerifyingKey};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tiny_http::{Header, Method, Request, Response, Server};

use crate::status;

pub const SIGNATURE_HEADER: &str = "Loylex-Signature";
pub const FRESHNESS_SECONDS: u64 = 60;
pub const OUTPUT_LIMIT: u64 = 64 * 1024;
pub const MAX_TIMEOUT_SECONDS: u64 = 3600;
const BODY_LIMIT: u64 = 64 * 1024;
const KILL_GRACE_SECONDS: u64 = 10;
const STATUS_SAMPLE: Duration = Duration::from_millis(500);

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Stamp {
    pub address: IpAddr,
    pub issued_at: u64,
    pub nonce: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusOrder {
    stamp: Stamp,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RunOrder {
    stamp: Stamp,
    command: String,
    cwd: Option<PathBuf>,
    timeout_seconds: u64,
}

trait Stamped {
    fn stamp(&self) -> &Stamp;
}

impl Stamped for StatusOrder {
    fn stamp(&self) -> &Stamp {
        &self.stamp
    }
}

impl Stamped for RunOrder {
    fn stamp(&self) -> &Stamp {
        &self.stamp
    }
}

pub fn verifying_key(encoded: &str) -> Result<VerifyingKey> {
    let point = URL_SAFE_NO_PAD.decode(encoded).context("the gateway key is not base64url")?;
    VerifyingKey::from_sec1_bytes(&point).map_err(|_| anyhow!("the gateway key is not a P-256 public key"))
}

pub fn tailnet_address() -> Result<IpAddr> {
    let output = Command::new("tailscale").args(["ip", "-4"]).output().context("tailscale is not available")?;
    if !output.status.success() {
        bail!("tailscale ip -4 failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .context("this machine has no tailnet address")?
        .parse()?)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("the clock is after 1970").as_secs()
}

pub struct Gate {
    key: VerifyingKey,
    address: IpAddr,
    started: u64,
    seen: Mutex<HashMap<String, u64>>,
}

impl Gate {
    pub fn new(key: VerifyingKey, address: IpAddr, started: u64) -> Self {
        Self {
            key,
            address,
            started,
            seen: Mutex::new(HashMap::new()),
        }
    }

    fn admit<T: DeserializeOwned + Stamped>(&self, path: &str, body: &[u8], signature: Option<&str>, now: u64) -> Result<T> {
        let signature = URL_SAFE_NO_PAD
            .decode(signature.context("unsigned request")?)
            .ok()
            .and_then(|bytes| Signature::from_slice(&bytes).ok())
            .context("malformed signature")?;
        let message = [path.as_bytes(), b"\n", body].concat();
        self.key.verify(&message, &signature).map_err(|_| anyhow!("bad signature"))?;
        let order: T = serde_json::from_slice(body).context("malformed order")?;
        let stamp = order.stamp();
        if stamp.address != self.address {
            bail!("signed for {}", stamp.address);
        }
        if stamp.issued_at < self.started || stamp.issued_at + FRESHNESS_SECONDS < now || stamp.issued_at > now + FRESHNESS_SECONDS {
            bail!("stale signature");
        }
        if !(16..=64).contains(&stamp.nonce.len()) || !stamp.nonce.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!("malformed nonce");
        }
        let mut seen = self.seen.lock().expect("no thread panics while holding the nonce lock");
        seen.retain(|_, issued_at| *issued_at + FRESHNESS_SECONDS >= now);
        if seen.insert(stamp.nonce.clone(), stamp.issued_at).is_some() {
            bail!("replayed signature");
        }
        Ok(order)
    }
}

pub struct Runner {
    pub container: Option<String>,
    pub home: PathBuf,
}

pub struct Outcome {
    pub exit_code: Option<i32>,
    pub output: String,
}

impl Runner {
    fn command(&self, command: &str, cwd: &Path, timeout: u64) -> Command {
        let limited = [
            format!("--kill-after={KILL_GRACE_SECONDS}"),
            timeout.to_string(),
            "bash".into(),
            "-lc".into(),
            command.into(),
        ];
        match &self.container {
            Some(container) => {
                let mut process = Command::new("podman");
                process.args(["exec", "--workdir"]).arg(cwd).args([container.as_str(), "timeout"]).args(limited);
                process
            }
            None => {
                let mut process = Command::new("timeout");
                process.args(limited).current_dir(cwd);
                process
            }
        }
    }

    pub fn run(&self, command: &str, cwd: Option<&Path>, timeout: u64) -> Result<Outcome> {
        let mut output = tempfile::tempfile()?;
        let mut child = self
            .command(command, cwd.unwrap_or(&self.home), timeout)
            .stdin(Stdio::null())
            .stdout(output.try_clone()?)
            .stderr(output.try_clone()?)
            .spawn()
            .context("cannot start the command")?;
        let deadline = Instant::now() + Duration::from_secs(timeout + 2 * KILL_GRACE_SECONDS);
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break Some(status);
            }
            if Instant::now() > deadline {
                child.kill()?;
                child.wait()?;
                break None;
            }
            thread::sleep(Duration::from_millis(100));
        };
        let size = output.seek(SeekFrom::End(0))?;
        output.seek(SeekFrom::Start(size.saturating_sub(OUTPUT_LIMIT)))?;
        let mut bytes = Vec::new();
        output.read_to_end(&mut bytes)?;
        Ok(Outcome {
            exit_code: status.and_then(|status| status.code()),
            output: String::from_utf8_lossy(&bytes).into_owned(),
        })
    }
}

pub struct Node {
    gate: Gate,
    runner: Runner,
}

pub struct Listener {
    server: Server,
    node: Arc<Node>,
}

impl Listener {
    pub fn bind(address: SocketAddr, key: VerifyingKey, runner: Runner) -> Result<Self> {
        let server = Server::http(address).map_err(|error| anyhow!("cannot listen on {address}: {error}"))?;
        Ok(Self {
            server,
            node: Arc::new(Node {
                gate: Gate::new(key, address.ip(), now()),
                runner,
            }),
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.server.server_addr().to_ip().expect("the listener is bound to an IP address")
    }

    pub fn run(self) {
        for request in self.server.incoming_requests() {
            let node = Arc::clone(&self.node);
            thread::spawn(move || node.handle(request));
        }
    }
}

fn reply(request: Request, status: u16, body: String) {
    let content_type = Header::from_bytes("Content-Type", "application/json").expect("a valid header");
    if let Err(error) = request.respond(Response::from_string(body).with_status_code(status).with_header(content_type)) {
        eprintln!("machine: cannot reply: {error}");
    }
}

impl Node {
    fn handle(&self, mut request: Request) {
        let path = request.url().to_owned();
        if *request.method() != Method::Post || !matches!(path.as_str(), "/status" | "/run") {
            return reply(request, 404, json!({"error": "not found"}).to_string());
        }
        let signature = request
            .headers()
            .iter()
            .find(|header| header.field.equiv(SIGNATURE_HEADER))
            .map(|header| header.value.as_str().to_owned());
        let mut body = Vec::new();
        if request.as_reader().take(BODY_LIMIT + 1).read_to_end(&mut body).is_err() || body.len() as u64 > BODY_LIMIT {
            return reply(request, 413, json!({"error": "body too large"}).to_string());
        }
        let result = match path.as_str() {
            "/status" => self.gate.admit::<StatusOrder>(&path, &body, signature.as_deref(), now()).map(|_| self.status()),
            _ => self
                .gate
                .admit::<RunOrder>(&path, &body, signature.as_deref(), now())
                .map(|order| self.run(order)),
        };
        match result {
            Ok((status, body)) => reply(request, status, body),
            Err(error) => {
                eprintln!("machine: refused {path}: {error:#}");
                reply(request, 401, json!({"error": "unauthorized"}).to_string())
            }
        }
    }

    fn status(&self) -> (u16, String) {
        match status::snapshot(Path::new("/"), STATUS_SAMPLE, self.runner.container.as_deref()) {
            Ok(snapshot) => (200, serde_json::to_string(&snapshot).expect("a snapshot serializes")),
            Err(error) => (500, json!({"error": format!("{error:#}")}).to_string()),
        }
    }

    fn run(&self, order: RunOrder) -> (u16, String) {
        if order.command.trim().is_empty() || !(1..=MAX_TIMEOUT_SECONDS).contains(&order.timeout_seconds) {
            return (
                400,
                json!({"error": "command must be non-empty and the timeout between 1 and 3600 seconds"}).to_string(),
            );
        }
        if order.cwd.as_ref().is_some_and(|cwd| !cwd.is_absolute()) {
            return (400, json!({"error": "cwd must be absolute"}).to_string());
        }
        eprintln!("machine: running {:?} in {:?}", order.command, order.cwd);
        match self.runner.run(&order.command, order.cwd.as_deref(), order.timeout_seconds) {
            Ok(outcome) => (200, json!({"exitCode": outcome.exit_code, "output": outcome.output}).to_string()),
            Err(error) => (500, json!({"error": format!("{error:#}")}).to_string()),
        }
    }
}
