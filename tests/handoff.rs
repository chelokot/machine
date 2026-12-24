use std::fs;
use std::path::PathBuf;

use machine::handoff::{Event, notice};
use serde_json::{Value, json};

struct Session(tempfile::TempDir);

impl Session {
    fn with(lines: &[Value]) -> Self {
        let root = tempfile::tempdir().unwrap();
        let subagents = root.path().join("session/subagents");
        fs::create_dir_all(&subagents).unwrap();
        let transcript: String = lines.iter().map(|line| format!("{line}\n")).collect();
        fs::write(subagents.join("agent-a1.jsonl"), transcript).unwrap();
        Self(root)
    }

    fn call(&self, hook: &str, agent_type: Option<&str>) -> Event {
        Event {
            hook_event_name: hook.to_owned(),
            transcript_path: self.0.path().join("session.jsonl"),
            agent_id: agent_type.map(|_| "a1".to_owned()),
            agent_type: agent_type.map(str::to_owned),
        }
    }
}

fn answer(cached: u64) -> Value {
    json!({"type": "assistant", "message": {"usage": {"iterations": [
        {"type": "message", "input_tokens": 1, "cache_creation_input_tokens": 2, "cache_read_input_tokens": cached, "output_tokens": 3},
        {"type": "advisor_message", "input_tokens": 900_000}
    ]}}})
}

fn tool_result() -> Value {
    json!({"type": "user", "message": {"role": "user", "content": "\"usage\""}})
}

#[test]
fn a_subagent_past_the_limit_is_told_before_and_after_a_call() {
    let session = Session::with(&[answer(10_000), answer(320_000), tool_result()]);

    let after = notice(&session.call("PostToolUse", Some("general-purpose")), 300_000).unwrap().unwrap();
    assert!(
        after["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("Your context is 320k tokens, past the 300k handoff point")
    );

    let before = notice(&session.call("PreToolUse", Some("general-purpose")), 310_000).unwrap().unwrap();
    assert_eq!(before["hookSpecificOutput"]["permissionDecision"], "deny");
}

#[test]
fn only_the_last_answer_counts() {
    let session = Session::with(&[answer(320_000), answer(20_000), tool_result()]);
    assert_eq!(notice(&session.call("PreToolUse", Some("general-purpose")), 300_000).unwrap(), None);
}

#[test]
fn the_main_conversation_other_agents_and_new_subagents_work_on() {
    let session = Session::with(&[answer(900_000)]);
    assert_eq!(notice(&session.call("PreToolUse", None), 300_000).unwrap(), None);
    assert_eq!(notice(&session.call("PreToolUse", Some("Explore")), 300_000).unwrap(), None);

    let unwritten = Event {
        transcript_path: PathBuf::from("/nonexistent/session.jsonl"),
        ..session.call("PreToolUse", Some("general-purpose"))
    };
    assert_eq!(notice(&unwritten, 300_000).unwrap(), None);
}
