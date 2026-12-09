use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use machine::serve::{Listener, OUTPUT_LIMIT, Runner, SIGNATURE_HEADER, verifying_key};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use serde_json::{Value, json};

fn gateway_key() -> SigningKey {
    SigningKey::from_slice(&[7; 32]).unwrap()
}

fn public(key: &SigningKey) -> String {
    URL_SAFE_NO_PAD.encode(key.verifying_key().to_sec1_point(false).as_bytes())
}

fn start(home: &std::path::Path) -> SocketAddr {
    let listener = Listener::bind(
        "127.0.0.1:0".parse().unwrap(),
        verifying_key(&public(&gateway_key())).unwrap(),
        Runner {
            container: None,
            home: home.to_owned(),
        },
    )
    .unwrap();
    let address = listener.address();
    thread::spawn(move || listener.run());
    address
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

fn stamp(nonce: &str) -> Value {
    json!({"address": "127.0.0.1", "issuedAt": now(), "nonce": nonce})
}

fn post(address: SocketAddr, path: &str, body: &str, signature: Option<String>) -> (u16, Value) {
    let mut stream = TcpStream::connect(address).unwrap();
    let header = signature.map(|signature| format!("{SIGNATURE_HEADER}: {signature}\r\n")).unwrap_or_default();
    write!(
        stream,
        "POST {path} HTTP/1.0\r\nHost: {address}\r\nConnection: close\r\nContent-Length: {}\r\n{header}\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    (head.split_whitespace().nth(1).unwrap().parse().unwrap(), serde_json::from_str(body).unwrap())
}

fn sign(key: &SigningKey, path: &str, body: &str) -> String {
    let signature: Signature = key.sign(format!("{path}\n{body}").as_bytes());
    URL_SAFE_NO_PAD.encode(signature.to_bytes())
}

fn signed(address: SocketAddr, path: &str, body: Value) -> (u16, Value) {
    let body = body.to_string();
    post(address, path, &body, Some(sign(&gateway_key(), path, &body)))
}

fn run(address: SocketAddr, nonce: &str, command: &str, cwd: Option<&str>, timeout: u64) -> (u16, Value) {
    signed(
        address,
        "/run",
        json!({"stamp": stamp(nonce), "command": command, "cwd": cwd, "timeoutSeconds": timeout}),
    )
}

#[test]
fn runs_a_signed_command_and_returns_its_exit_code_and_combined_output() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    fs::write(work.path().join("marker"), "here\n").unwrap();
    let address = start(home.path());

    let (status, result) = run(
        address,
        "00000000000000000000000000000001",
        "pwd; cat marker; echo oops >&2; exit 3",
        work.path().to_str(),
        30,
    );
    assert_eq!(status, 200);
    assert_eq!(result["exitCode"], 3);
    assert_eq!(result["output"], format!("{}\nhere\noops\n", work.path().display()));

    let (status, result) = run(address, "00000000000000000000000000000002", "pwd", None, 30);
    assert_eq!((status, result["exitCode"].clone()), (200, json!(0)));
    assert_eq!(result["output"], format!("{}\n", home.path().display()));
}

#[test]
fn stops_a_command_at_its_timeout_and_keeps_only_the_tail_of_the_output() {
    let home = tempfile::tempdir().unwrap();
    let address = start(home.path());

    let started = Instant::now();
    let (status, result) = run(address, "00000000000000000000000000000003", "sleep 30", None, 1);
    assert_eq!((status, result["exitCode"].clone()), (200, json!(124)));
    assert!(started.elapsed().as_secs() < 10);

    let (_, result) = run(
        address,
        "00000000000000000000000000000004",
        "head -c 100000 /dev/zero | tr '\\0' a; echo end",
        None,
        30,
    );
    let output = result["output"].as_str().unwrap();
    assert_eq!(output.len() as u64, OUTPUT_LIMIT);
    assert!(output.ends_with("aend\n"));
}

#[test]
fn refuses_requests_the_gateway_did_not_sign_for_this_address_right_now() {
    let home = tempfile::tempdir().unwrap();
    let marker = home.path().join("ran");
    let address = start(home.path());
    let command = format!("touch {}", marker.display());
    let order = |stamp: Value| json!({"stamp": stamp, "command": command, "cwd": null, "timeoutSeconds": 5}).to_string();

    let body = order(stamp("00000000000000000000000000000005"));
    let stranger = SigningKey::from_slice(&[9; 32]).unwrap();
    let tampered = body.replace("touch", "rm -f");
    let refused = [
        post(address, "/run", &body, None),
        post(address, "/run", &body, Some(sign(&stranger, "/run", &body))),
        post(address, "/run", &tampered, Some(sign(&gateway_key(), "/run", &body))),
        post(address, "/status", &body, Some(sign(&gateway_key(), "/run", &body))),
        signed(
            address,
            "/run",
            json!({"stamp": {"address": "100.64.0.9", "issuedAt": now(), "nonce": "00000000000000000000000000000006"}, "command": command, "cwd": null, "timeoutSeconds": 5}),
        ),
        signed(
            address,
            "/run",
            json!({"stamp": {"address": "127.0.0.1", "issuedAt": now() - 120, "nonce": "00000000000000000000000000000007"}, "command": command, "cwd": null, "timeoutSeconds": 5}),
        ),
        signed(
            address,
            "/run",
            json!({"stamp": {"address": "127.0.0.1", "issuedAt": now() + 120, "nonce": "00000000000000000000000000000008"}, "command": command, "cwd": null, "timeoutSeconds": 5}),
        ),
    ];
    for (status, result) in refused {
        assert_eq!((status, result), (401, json!({"error": "unauthorized"})));
    }
    assert!(!marker.exists());

    assert_eq!(post(address, "/run", &body, Some(sign(&gateway_key(), "/run", &body))).0, 200);
    assert!(marker.exists());
    fs::remove_file(&marker).unwrap();
    assert_eq!(post(address, "/run", &body, Some(sign(&gateway_key(), "/run", &body))).0, 401);
    assert!(!marker.exists());
}

#[test]
fn reports_the_status_of_this_machine_to_the_gateway_only() {
    let home = tempfile::tempdir().unwrap();
    let address = start(home.path());

    let (status, snapshot) = signed(address, "/status", json!({"stamp": stamp("00000000000000000000000000000009")}));
    assert_eq!(status, 200);
    assert!(snapshot["memory"]["totalBytes"].as_u64().unwrap() > 0);
    assert!(snapshot["cpu"]["threads"].as_u64().unwrap() > 0);
    assert!(snapshot["disks"].is_array());

    let body = json!({"stamp": stamp("0000000000000000000000000000000a")}).to_string();
    assert_eq!(post(address, "/status", &body, None).0, 401);
    assert_eq!(
        post(
            address,
            "/status",
            &body,
            Some(sign(&SigningKey::from_slice(&[9; 32]).unwrap(), "/status", &body))
        )
        .0,
        401
    );
}
