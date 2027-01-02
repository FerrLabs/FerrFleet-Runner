use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use ferrfleet_shared::ExecutorEvent;
use serde_json::Value;

use crate::claude_stream::translate;
use crate::claude_version::{MINIMUM, Version};
use crate::subcommands::read_result_argument;
use crate::usage::UsageLedger;

fn fake_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../fake")
}

struct Stub {
    stdout: String,
    success: bool,
    recorded_result: Option<Value>,
}

fn recorder_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("fake-claude-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("ferrfleet-runner");
    std::fs::write(
        &script,
        "#!/bin/sh\n[ \"$1\" = result ] && printf '%s' \"$2\" > \"$(dirname \"$0\")/recorded\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    dir
}

fn run_stub(prompt: &str) -> Stub {
    let recorder = recorder_dir();
    let path = format!(
        "{}:{}",
        recorder.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut child = Command::new(fake_dir().join("claude"))
        .args(["-p", "--output-format", "stream-json", "--verbose"])
        .env("PATH", path)
        .env("FAKE_CLAUDE_SCENARIOS", fake_dir().join("scenarios"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(prompt.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let recorded_result = std::fs::read_to_string(recorder.join("recorded"))
        .ok()
        .map(|arg| read_result_argument(&arg).unwrap());
    std::fs::remove_dir_all(&recorder).unwrap();
    Stub {
        stdout: String::from_utf8(output.stdout).unwrap(),
        success: output.status.success(),
        recorded_result,
    }
}

fn parse_stream(stdout: &str) -> Vec<ExecutorEvent> {
    let mut usage = UsageLedger::default();
    stdout
        .lines()
        .flat_map(|line| translate(line, &mut usage).unwrap())
        .collect()
}

fn run_scenario(name: &str) -> (Stub, Vec<ExecutorEvent>) {
    let stub = run_stub(&format!("Do the task.\nfake-scenario:{name}\nThanks."));
    let events = parse_stream(&stub.stdout);
    (stub, events)
}

fn provider_signals(events: &[ExecutorEvent]) -> Vec<bool> {
    events
        .iter()
        .filter_map(|event| match event {
            ExecutorEvent::Error {
                provider_signal, ..
            } => Some(*provider_signal),
            _ => None,
        })
        .collect()
}

fn every_scenario_opens_one_session(events: &[ExecutorEvent]) {
    let sessions = events
        .iter()
        .filter(|event| matches!(event, ExecutorEvent::SessionStarted { session_id, .. } if !session_id.is_empty()))
        .count();
    assert_eq!(sessions, 1);
}

#[test]
fn success_replays_a_tool_round_trip_and_ends_clean() {
    let (stub, events) = run_scenario("success");

    assert!(stub.success);
    every_scenario_opens_one_session(&events);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ExecutorEvent::Delta { .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ExecutorEvent::ToolUse { tool_name, .. } if tool_name == "Bash"))
    );
    assert!(events.iter().any(|e| matches!(
        e,
        ExecutorEvent::ToolResult {
            is_error: false,
            ..
        }
    )));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ExecutorEvent::Usage { .. }))
    );
    assert_eq!(provider_signals(&events), Vec::<bool>::new());
    assert!(stub.recorded_result.is_none());
}

#[test]
fn failure_is_an_application_error_and_exits_non_zero() {
    let (stub, events) = run_scenario("failure");

    assert!(!stub.success);
    every_scenario_opens_one_session(&events);
    assert_eq!(provider_signals(&events), vec![false]);
}

#[test]
fn rate_limit_is_read_as_a_provider_failure() {
    let (stub, events) = run_scenario("rate-limit");

    assert!(!stub.success);
    every_scenario_opens_one_session(&events);
    assert_eq!(provider_signals(&events), vec![true]);
}

#[test]
fn session_limit_announces_the_reset_time_and_exits_non_zero() {
    let (stub, events) = run_scenario("session-limit");

    assert!(!stub.success);
    every_scenario_opens_one_session(&events);
    assert!(events.iter().any(|e| matches!(e, ExecutorEvent::AssistantMessage { content, .. } if content.contains("session limit · resets 10:20pm (UTC)"))));
}

#[test]
fn question_records_questions_a_reader_can_answer() {
    let (stub, events) = run_scenario("question");

    assert!(stub.success);
    every_scenario_opens_one_session(&events);
    assert_eq!(provider_signals(&events), Vec::<bool>::new());
    let result = stub.recorded_result.unwrap();
    assert!(result["body"].as_str().is_some_and(|body| !body.is_empty()));
    let questions = result["questions"].as_array().unwrap();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0]["kind"], "single");
    assert!(questions[0]["options"].as_array().unwrap().len() >= 2);
}

#[test]
fn structured_records_a_ferrtrack_create_reply() {
    let (stub, events) = run_scenario("structured");

    assert!(stub.success);
    every_scenario_opens_one_session(&events);
    let result = stub.recorded_result.unwrap();
    assert_eq!(result["action"], "create");
    let issue = result["issue"].as_object().unwrap();
    for key in [
        "project",
        "title",
        "kind",
        "priority",
        "labels",
        "body",
        "acceptance_criteria",
        "related",
    ] {
        assert!(issue.contains_key(key), "issue is missing {key}");
    }
}

#[test]
fn an_unknown_or_missing_marker_falls_back_to_success() {
    let success = run_scenario("success").0;

    for prompt in [
        "fake-scenario:does-not-exist",
        "fake-scenario:../failure",
        "no marker here",
        "",
    ] {
        let stub = run_stub(prompt);
        assert!(stub.success, "{prompt:?}");
        assert_eq!(stub.stdout, success.stdout, "{prompt:?}");
    }
}

#[test]
fn the_stub_version_passes_the_runner_version_check() {
    let output = Command::new(fake_dir().join("claude"))
        .arg("--version")
        .output()
        .unwrap();

    assert!(output.status.success());
    let version = Version::parse(&String::from_utf8(output.stdout).unwrap()).unwrap();
    assert!(version >= MINIMUM);
}
