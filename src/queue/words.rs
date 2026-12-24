use anyhow::{Context, Result};

use super::guard::heavy_in;

const SHELLS: [&str; 4] = ["bash", "sh", "zsh", "fish"];

pub fn duration(seconds: i64) -> String {
    match seconds {
        ..60 => format!("{seconds} s"),
        60..5400 => format!("{} min", (seconds + 30) / 60),
        5400..172_800 => format!("{:.1} h", seconds as f64 / 3600.0),
        _ => format!("{:.1} days", seconds as f64 / 86400.0),
    }
}

pub fn bytes(bytes: u64) -> String {
    let gibibytes = bytes as f64 / (1u64 << 30) as f64;
    if gibibytes < 0.95 {
        format!("{} MiB", bytes >> 20)
    } else {
        format!("{gibibytes:.1} GiB")
    }
}

pub fn parse_bytes(text: &str) -> Result<u64> {
    let digits = text.trim_end_matches(|letter: char| letter.is_ascii_alphabetic());
    let unit: u64 = match text[digits.len()..].to_ascii_uppercase().as_str() {
        "M" | "MB" | "MIB" => 1 << 20,
        "G" | "GB" | "GIB" => 1 << 30,
        _ => anyhow::bail!("{text} is not an amount of memory like 800M or 12G"),
    };
    let amount: f64 = digits.parse().with_context(|| format!("{text} is not an amount of memory like 800M or 12G"))?;
    Ok((amount * unit as f64) as u64)
}

pub fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub fn is_shell(program: &str) -> bool {
    SHELLS.contains(&base_name(program))
}

pub fn kind(command: &[String]) -> String {
    let script = command.split_first().filter(|(program, _)| is_shell(program)).and_then(|(_, rest)| {
        rest.iter()
            .skip_while(|word| !(word.starts_with('-') && !word.starts_with("--") && word.ends_with('c')))
            .nth(1)
    });
    if let Some(heavy) = script.and_then(|script| heavy_in(script)) {
        return heavy;
    }
    let words: Vec<&str> = match script {
        Some(script) => script.split_whitespace().collect(),
        None => command.iter().map(String::as_str).collect(),
    };
    let program = words.first().map_or("", |word| base_name(word));
    let subject = words[1.min(words.len())..].iter().find(|word| !word.starts_with(['-', '+']));
    match subject.map(|subject| subject.trim_end_matches(';')) {
        Some(subject) => format!("{program} {}", base_name(subject)),
        None => program.to_owned(),
    }
}

pub fn runs_elsewhere(command: &[String]) -> bool {
    let words: Vec<&str> = command.iter().take(2).map(|word| base_name(word)).collect();
    matches!(words[..], ["ssh" | "distrobox", ..] | ["podman" | "docker", "exec" | "run"])
}

pub fn shown(command: &[String]) -> String {
    const LONGEST: usize = 120;
    let line = command.join(" ").split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() > LONGEST {
        format!("{}…", line.chars().take(LONGEST).collect::<String>())
    } else {
        line
    }
}
