use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::json;
use tiny_http::{Header, Request, Response, Server};

use crate::queue::server::Queue;

use super::view::{self, Period, View};
use super::{now, titles};

const PAGE: &str = include_str!("dashboard.html");
const PEER_TIMEOUT: Duration = Duration::from_secs(15);

pub struct Dashboard {
    pub machine: String,
    pub home: PathBuf,
    pub database: PathBuf,
    pub port: u16,
    pub peers: Vec<String>,
    pub queue: Arc<Queue>,
}

pub fn ask(peer: &str, port: u16, path: &str, timeout: Duration) -> Result<String> {
    let address = (peer, port).to_socket_addrs()?.next().with_context(|| format!("{peer} has no address"))?;
    let mut stream = TcpStream::connect_timeout(&address, timeout).with_context(|| format!("{peer} is not reachable"))?;
    stream.set_read_timeout(Some(timeout))?;
    write!(stream, "GET {path} HTTP/1.0\r\nHost: {peer}\r\nConnection: close\r\n\r\n")?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let (head, body) = response.split_once("\r\n\r\n").context("the peer sent no response")?;
    if head.split_whitespace().nth(1) != Some("200") {
        bail!("{peer}: {body}");
    }
    Ok(body.to_owned())
}

impl Dashboard {
    fn view(&self, query: &HashMap<&str, &str>) -> Result<View> {
        let seconds: i64 = query.get("seconds").context("seconds is missing")?.parse()?;
        let to = query.get("to").map_or(Ok(now()), |to| to.parse())?;
        let titles = titles::read(&self.home)?;
        let machine = query.get("machine").copied().unwrap_or(&self.machine);
        if machine != self.machine {
            let peer = self
                .peers
                .iter()
                .find(|peer| *peer == machine)
                .with_context(|| format!("{machine} is not a known machine"))?;
            let mut view: View = serde_json::from_str(&ask(peer, self.port, &format!("/usage?seconds={seconds}&to={to}"), PEER_TIMEOUT)?)?;
            view.fill_titles(&titles);
            return Ok(view);
        }
        View::read(&view::open(&self.database)?, self.machine.clone(), Period { from: to - seconds, to }, &titles)
    }

    fn respond(&self, request: Request) {
        let url = request.url().to_owned();
        let (path, query) = url.split_once('?').unwrap_or((&url, ""));
        let query: HashMap<&str, &str> = query.split('&').filter_map(|pair| pair.split_once('=')).collect();
        let (status, kind, body) = match path {
            "/" => (200, "text/html; charset=utf-8", PAGE.to_owned()),
            "/machines" => {
                let machines: Vec<&String> = std::iter::once(&self.machine).chain(&self.peers).collect();
                (200, "application/json", json!(machines).to_string())
            }
            "/usage" => match self.view(&query) {
                Ok(view) => (200, "application/json", serde_json::to_string(&view).expect("a view serializes")),
                Err(error) => (500, "application/json", json!({"error": format!("{error:#}")}).to_string()),
            },
            "/brief" => match self.queue.brief() {
                Ok(brief) => (200, "text/plain; charset=utf-8", brief),
                Err(error) => (500, "text/plain; charset=utf-8", format!("{error:#}")),
            },
            _ => (404, "application/json", json!({"error": "not found"}).to_string()),
        };
        let header = Header::from_bytes("Content-Type", kind).expect("a valid header");
        if let Err(error) = request.respond(Response::from_string(body).with_status_code(status).with_header(header)) {
            eprintln!("machine: cannot reply: {error}");
        }
    }

    pub fn listen(self: Arc<Self>, address: SocketAddr) -> Result<()> {
        let server = Server::http(address).map_err(|error| anyhow!("cannot listen on {address}: {error}"))?;
        eprintln!("machine: usage dashboard on http://{address}");
        for request in server.incoming_requests() {
            let dashboard = Arc::clone(&self);
            thread::spawn(move || dashboard.respond(request));
        }
        Ok(())
    }
}
