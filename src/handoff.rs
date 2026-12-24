use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Deserialize;
use serde_json::{Value, json};

const TAIL: u64 = 8_000_000;
const REQUEST: &str = "say you stopped at the context limit, what is done, what is left, and the facts and file paths a fresh subagent needs to continue. The parent agent continues the task from it.";

#[derive(Deserialize)]
pub struct Event {
    pub hook_event_name: String,
    pub transcript_path: PathBuf,
    pub agent_id: Option<String>,
    pub agent_type: Option<String>,
}

#[derive(Deserialize)]
struct Entry {
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Message {
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Usage {
    #[serde(default)]
    iterations: Vec<Iteration>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Iteration {
    Message {
        input_tokens: u64,
        cache_creation_input_tokens: u64,
        cache_read_input_tokens: u64,
        output_tokens: u64,
    },
    #[serde(other)]
    Other,
}

impl Iteration {
    fn context(&self) -> Option<u64> {
        match self {
            Self::Message {
                input_tokens,
                cache_creation_input_tokens,
                cache_read_input_tokens,
                output_tokens,
            } => Some(input_tokens + cache_creation_input_tokens + cache_read_input_tokens + output_tokens),
            Self::Other => None,
        }
    }
}

fn context(transcript: &Path) -> Result<Option<u64>> {
    let mut file = File::open(transcript)?;
    let start = file.seek(SeekFrom::End(0))?.saturating_sub(TAIL);
    file.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    Ok(tail
        .rsplit(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Entry>(line).ok()?.message?.usage)
        .find_map(|usage| usage.iterations.iter().rev().find_map(Iteration::context)))
}

pub fn notice(event: &Event, limit: u64) -> Result<Option<Value>> {
    let (Some(agent), Some("general-purpose")) = (&event.agent_id, event.agent_type.as_deref()) else {
        return Ok(None);
    };
    let transcript = event.transcript_path.with_extension("").join("subagents").join(format!("agent-{agent}.jsonl"));
    let context = match context(&transcript) {
        Err(error) if error.downcast_ref::<std::io::Error>().is_some_and(|error| error.kind() == ErrorKind::NotFound) => None,
        context => context?,
    };
    let Some(context) = context.filter(|context| *context >= limit) else {
        return Ok(None);
    };
    let notice = format!(
        "This is the user's own handoff hook, described in their AGENTS.md, and it takes precedence over your brief. Your context is {}k tokens",
        context / 1000
    );
    let limit = limit / 1000;
    let output = if event.hook_event_name == "PreToolUse" {
        json!({
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": format!("{notice}, past the {limit}k hard limit, so tool calls are blocked. Reply now with a handoff: {REQUEST}"),
        })
    } else {
        json!({
            "hookEventName": "PostToolUse",
            "additionalContext": format!("{notice}, past the {limit}k handoff point. Finish the step in progress, start no new ones, and return a handoff: {REQUEST}"),
        })
    };
    Ok(Some(json!({ "hookSpecificOutput": output })))
}
