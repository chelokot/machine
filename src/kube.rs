use std::fs::{self, OpenOptions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{Read, Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;

const LEFT_FOR_THE_REQUEST: SignedDuration = SignedDuration::from_secs(60);

#[derive(Deserialize)]
struct Credential {
    status: Status,
}

#[derive(Deserialize)]
struct Status {
    #[serde(rename = "expirationTimestamp")]
    expires: Timestamp,
}

fn is_fresh(credential: &str) -> bool {
    serde_json::from_str::<Credential>(credential).is_ok_and(|credential| credential.status.expires > Timestamp::now() + LEFT_FOR_THE_REQUEST)
}

pub fn credential(command: &[String], identity: &[(String, String)], directory: &Path) -> Result<String> {
    let mut hasher = DefaultHasher::new();
    (command, identity).hash(&mut hasher);
    fs::create_dir_all(directory)?;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(directory.join(format!("{:016x}", hasher.finish())))?;
    file.lock()?;
    let mut kept = String::new();
    file.read_to_string(&mut kept)?;
    if is_fresh(&kept) {
        return Ok(kept);
    }
    let (program, args) = command.split_first().context("say which command prints the credential")?;
    let output = Command::new(program)
        .args(args)
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("{program} did not start"))?;
    if !output.status.success() {
        bail!("{program} gave no credential: {}", output.status);
    }
    let minted = String::from_utf8(output.stdout)?;
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(minted.as_bytes())?;
    Ok(minted)
}
