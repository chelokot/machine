use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{Value, json};

use super::words::{base_name, is_shell};

const WRAPPERS: [&str; 10] = ["sudo", "nice", "ionice", "timeout", "env", "time", "nohup", "setsid", "exec", "command"];
const RUNNERS: [&str; 6] = ["npx", "bunx", "pnpx", "uvx", "npm", "pnpm"];
const PACKAGE_MANAGERS: [&str; 4] = ["npm", "pnpm", "yarn", "bun"];
const REMOTE: [&str; 4] = ["ssh", "podman", "docker", "distrobox"];
const ALWAYS_HEAVY: [&str; 12] = [
    "blender",
    "gradle",
    "gradlew",
    "ninja",
    "make",
    "vitest",
    "jest",
    "pytest",
    "ffmpeg",
    "webpack",
    "trunk",
    "wasm-pack",
];
const HEAVY_SUBCOMMANDS: [(&str, &[&str]); 7] = [
    (
        "cargo",
        &[
            "build", "b", "test", "t", "run", "r", "check", "c", "clippy", "bench", "doc", "install", "nextest",
        ],
    ),
    ("vite", &["build"]),
    ("next", &["build"]),
    ("playwright", &["test"]),
    ("nix", &["build", "develop"]),
    ("go", &["build", "test"]),
    ("cmake", &["--build"]),
];
const HARMLESS_FLAGS: [&str; 4] = ["--version", "-V", "--help", "-h"];

#[derive(Deserialize)]
pub struct Call {
    pub tool_name: String,
    pub tool_input: Input,
    pub cwd: PathBuf,
}

#[derive(Deserialize)]
pub struct Input {
    #[serde(default)]
    pub command: String,
}

#[derive(Default)]
struct Lexer {
    commands: Vec<Vec<String>>,
    words: Vec<String>,
    word: Option<String>,
}

impl Lexer {
    fn end_word(&mut self) {
        self.words.extend(self.word.take());
    }

    fn end_command(&mut self) {
        self.end_word();
        if !self.words.is_empty() {
            self.commands.push(std::mem::take(&mut self.words));
        }
    }

    fn push(&mut self, letter: char) {
        self.word.get_or_insert_default().push(letter);
    }
}

fn is_interpreted(words: &[String]) -> bool {
    words.iter().any(|word| REMOTE.contains(&base_name(word)) || is_shell(word))
}

pub fn commands(script: &str) -> Vec<Vec<String>> {
    let mut lexer = Lexer::default();
    let mut letters = script.chars().peekable();
    let mut bodies: Vec<(String, bool)> = Vec::new();
    while let Some(letter) = letters.next() {
        match letter {
            '\'' => letters.by_ref().take_while(|inside| *inside != '\'').for_each(|inside| lexer.push(inside)),
            '"' => {
                while let Some(inside) = letters.next() {
                    match inside {
                        '"' => break,
                        '\\' => letters.next().into_iter().for_each(|escaped| lexer.push(escaped)),
                        _ => lexer.push(inside),
                    }
                }
            }
            '\\' => letters
                .next()
                .filter(|escaped| *escaped != '\n')
                .into_iter()
                .for_each(|escaped| lexer.push(escaped)),
            '#' if lexer.word.is_none() => while letters.next_if(|inside| *inside != '\n').is_some() {},
            '<' if letters.next_if_eq(&'<').is_some() => {
                if letters.next_if_eq(&'<').is_some() {
                    continue;
                }
                letters.next_if_eq(&'-');
                while letters.next_if_eq(&' ').is_some() {}
                let mut marker = String::new();
                while let Some(inside) = letters.next_if(|inside| !inside.is_whitespace() && !";|&)".contains(*inside)) {
                    marker.extend((!"'\"\\".contains(inside)).then_some(inside));
                }
                lexer.end_word();
                bodies.push((marker, is_interpreted(&lexer.words)));
            }
            '\n' => {
                lexer.end_command();
                for (marker, interpreted) in bodies.drain(..) {
                    let mut body = String::new();
                    loop {
                        let line: String = letters.by_ref().take_while(|inside| *inside != '\n').collect();
                        if line.trim() == marker || (line.is_empty() && letters.peek().is_none()) {
                            break;
                        }
                        body += &line;
                        body.push('\n');
                    }
                    if interpreted {
                        lexer.commands.extend(commands(&body));
                    }
                }
            }
            ';' | '|' | '&' | '(' | ')' | '`' | '{' | '}' => lexer.end_command(),
            _ if letter.is_whitespace() => lexer.end_word(),
            _ => lexer.push(letter),
        }
    }
    lexer.end_command();
    lexer.commands
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=')
        .is_some_and(|(name, _)| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'))
}

fn unwrapped(words: &[String]) -> &[String] {
    let mut rest = words;
    let mut wrapped = false;
    while let [first, tail @ ..] = rest {
        let name = base_name(first);
        let keyword = matches!(name, "if" | "then" | "while" | "do" | "else" | "!" | "until");
        let argument_of_wrapper = wrapped && (first.starts_with('-') || first.starts_with(|letter: char| letter.is_ascii_digit()));
        if WRAPPERS.contains(&name) {
            wrapped = true;
        } else if !keyword && !argument_of_wrapper && !is_assignment(first) {
            break;
        }
        rest = tail;
    }
    rest
}

fn heavy(words: &[String]) -> Option<String> {
    let words = unwrapped(words);
    let [program, arguments @ ..] = words else { return None };
    let program = base_name(program);
    if arguments.iter().any(|argument| HARMLESS_FLAGS.contains(&argument.as_str())) {
        return None;
    }
    let mut plain = arguments.iter().filter(|argument| !argument.starts_with(['-', '+']));
    let subcommand = plain.next().map(String::as_str);
    if is_shell(program) {
        let script = arguments.iter().position(|argument| argument.starts_with('-') && argument.ends_with('c'))? + 1;
        return arguments.get(script).and_then(|script| heavy_in(script));
    }
    if REMOTE.contains(&program) {
        if matches!(program, "podman" | "docker") && subcommand == Some("build") {
            return Some(format!("{program} build"));
        }
        return (1..arguments.len()).find_map(|start| heavy(&arguments[start..]).or_else(|| heavy_in(&arguments[start])));
    }
    if ALWAYS_HEAVY.contains(&program) {
        return Some(program.to_owned());
    }
    if let Some((_, heavy)) = HEAVY_SUBCOMMANDS.iter().find(|(name, _)| *name == program) {
        return arguments
            .iter()
            .find(|argument| heavy.contains(&argument.as_str()))
            .map(|argument| format!("{program} {argument}"));
    }
    if PACKAGE_MANAGERS.contains(&program) {
        let script = if subcommand == Some("run") {
            plain.next().map(String::as_str)
        } else {
            subcommand
        };
        if let Some(script) = script.filter(|script| script.starts_with("build") || script.starts_with("test")) {
            return Some(format!("{program} {script}"));
        }
    }
    if RUNNERS.contains(&program) || program == "bun" {
        let inner = arguments
            .iter()
            .position(|argument| !argument.starts_with('-') && !matches!(argument.as_str(), "exec" | "x" | "run"))?;
        return heavy(&arguments[inner..]);
    }
    None
}

pub fn heavy_in(script: &str) -> Option<String> {
    if script.contains("machine run") {
        return None;
    }
    commands(script).iter().find_map(|words| heavy(words))
}

pub fn verdict(call: &Call, projects: &[String]) -> Option<Value> {
    if call.tool_name != "Bash" {
        return None;
    }
    let place = call.cwd.to_string_lossy();
    projects
        .iter()
        .find(|project| place.contains(project.as_str()) || call.tool_input.command.contains(project.as_str()))?;
    let found = heavy_in(&call.tool_input.command)?;
    Some(json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": format!(
                "Nothing was run. `{found}` is heavy and other agents share this machine, so start it through the queue: \
                 `machine run -- <command>`, or `machine run -- bash -c '<script>'` for several steps, on the machine where it runs \
                 (`ssh <host> 'cd <directory> && machine run -- <command>'`). Add `--gpu` when it computes on the GPU. It starts at once when there is room, \
                 otherwise it tells you what it waits for. If the queue is wrong for this case, use `machine run --direct \"<why>\" -- <command>`: \
                 it starts immediately and the reason helps to fix the queue."
            ),
        }
    }))
}
