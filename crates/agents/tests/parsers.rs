use std::time::Duration;

use agents::{OutputFormat, OutputParser, RunEvent, parse_line};

fn parse_fixture(format: OutputFormat, name: &str) -> Vec<RunEvent> {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    let content = std::fs::read_to_string(path).unwrap();
    let mut parser = OutputParser::new(format);
    let mut events: Vec<RunEvent> = content.lines().flat_map(|line| parser.feed(line)).collect();
    events.extend(parser.finish());
    events
}

#[test]
fn claude_fixture() {
    let events = parse_fixture(OutputFormat::ClaudeStreamJson, "claude-stream.jsonl");
    assert!(events.contains(&RunEvent::Step("Reading hostname".to_string())));
    assert!(events.contains(&RunEvent::SessionId(
        "3f6a2c1e-6f53-4c8e-9a51-7c2b5d0e9a11".to_string()
    )));
    assert_eq!(
        events.last(),
        Some(&RunEvent::Final(
            "The first word in `/etc/hostname` is `HOST01`.".to_string()
        ))
    );
    assert!(events.contains(&RunEvent::Text(
        "The first word in `/etc/hostname` is `HOST01`.".to_string()
    )));
}

#[test]
fn copilot_fixture() {
    let events = parse_fixture(OutputFormat::CopilotJsonl, "copilot.jsonl");
    assert!(events.iter().any(
        |event| matches!(event, RunEvent::Step(step) if step.contains("Viewing file") && step.contains("/etc/hostname"))
    ));
    assert!(events.contains(&RunEvent::SessionId(
        "7d1e9b2a-3c4f-4a5b-8e6d-1f2a3b4c5d6e".to_string()
    )));
    assert!(
        matches!(events.last(), Some(RunEvent::Final(text)) if text.starts_with("I couldn't read"))
    );
}

#[test]
fn copilot_failure_without_text() {
    let events = parse_line(
        OutputFormat::CopilotJsonl,
        r#"{"type":"result","sessionId":"s","exitCode":1}"#,
    );
    assert!(matches!(events.last(), Some(RunEvent::Failed(_))));
}

#[test]
fn claude_tool_labels_and_failures() {
    let label = |name: &str, input: &str| {
        let line = format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"{name}","input":{input}}}]}}}}"#
        );
        parse_line(OutputFormat::ClaudeStreamJson, &line)
    };
    assert_eq!(
        label("WebFetch", r#"{"url":"https://example.com/a/b"}"#),
        vec![RunEvent::Step("Reading example.com".to_string())]
    );
    assert_eq!(
        label("Grep", r#"{"pattern":"foo"}"#),
        vec![RunEvent::Step("Searching \"foo\"".to_string())]
    );
    assert_eq!(
        label("Bash", r#"{"command":"ls"}"#),
        vec![RunEvent::Step("Running ls".to_string())]
    );
    assert_eq!(
        label("Mystery", "{}"),
        vec![RunEvent::Step("Mystery".to_string())]
    );
    assert_eq!(
        parse_line(
            OutputFormat::ClaudeStreamJson,
            r#"{"type":"result","subtype":"error_max_turns","is_error":true}"#
        ),
        vec![RunEvent::Failed("error_max_turns".to_string())]
    );
    assert!(parse_line(OutputFormat::ClaudeStreamJson, "not json").is_empty());
}

#[test]
fn text_format_accumulates() {
    let mut parser = OutputParser::new(OutputFormat::Text);
    assert_eq!(
        parser.feed("hello"),
        vec![RunEvent::Step("hello".to_string())]
    );
    assert!(parser.feed("").is_empty());
    parser.feed("world");
    assert_eq!(
        parser.finish(),
        vec![RunEvent::Final("hello\n\nworld".to_string())]
    );
}

#[test]
fn claude_api_error_becomes_an_api_retry() {
    let line = r#"{"type":"system","subtype":"api_error","error":{"message":"Connection error.","formatted":"No response from API","connection":{"code":"StreamNoResponse"},"noResponse":{"waitedMs":190000,"retryWaitMs":599000}},"session_id":"abc"}"#;
    let events = parse_line(OutputFormat::ClaudeStreamJson, line);
    assert_eq!(
        events,
        vec![RunEvent::ApiRetry {
            message: "No response from API".to_string(),
            retry_in: Some(Duration::from_millis(599_000)),
        }]
    );
}

#[test]
fn claude_api_error_without_a_delay_has_no_retry_time() {
    let line = r#"{"type":"system","subtype":"api_error","error":"Connection error."}"#;
    let events = parse_line(OutputFormat::ClaudeStreamJson, line);
    assert_eq!(
        events,
        vec![RunEvent::ApiRetry {
            message: "Connection error.".to_string(),
            retry_in: None,
        }]
    );
}

fn omp_line(value: serde_json::Value) -> String {
    value.to_string()
}

#[test]
fn omp_fixture() {
    let events = parse_fixture(OutputFormat::OmpJson, "omp-json.jsonl");
    let position = |wanted: &RunEvent| events.iter().position(|event| event == wanted);
    let session = position(&RunEvent::SessionId(
        "00000000-0000-4000-8000-000000000001".to_string(),
    ))
    .expect("session id");
    let step = position(&RunEvent::Step("read: skill://brainstorming".to_string()))
        .expect("step for the tool call");
    let last = events.len() - 1;
    assert_eq!(session, 0);
    assert!(session < step && step < last);
    assert_eq!(
        events[last],
        RunEvent::Final("Domain skills: none\nok".to_string())
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, RunEvent::Final(_)))
            .count(),
        1
    );
}

#[test]
fn omp_failure_becomes_failed() {
    let events = parse_fixture(OutputFormat::OmpJson, "omp-error.jsonl");
    let message = "Couldn't connect to 127.0.0.1:9 (connection refused). Check that the server is running and reachable.";
    assert!(events.contains(&RunEvent::Failed(message.to_string())));
    assert!(events.contains(&RunEvent::ApiRetry {
        message: message.to_string(),
        retry_in: Some(Duration::from_secs_f64(0.4474430905083808)),
    }));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, RunEvent::Final(_)))
    );
    let aborted = omp_line(serde_json::json!({
        "type": "message_end",
        "message": {"role": "assistant", "content": [], "stopReason": "aborted",
                    "errorMessage": "Previous OMP process exited before completing the turn."}
    }));
    assert_eq!(
        parse_line(OutputFormat::OmpJson, &aborted),
        vec![RunEvent::Failed(
            "Previous OMP process exited before completing the turn.".to_string()
        )]
    );
    let silent = omp_line(serde_json::json!({
        "type": "agent_end", "isTerminal": true,
        "messages": [{"role": "assistant", "content": [{"type": "thinking", "thinking": "x"}], "stopReason": "stop"}]
    }));
    assert!(matches!(
        parse_line(OutputFormat::OmpJson, &silent).as_slice(),
        [RunEvent::Failed(_)]
    ));
}

#[test]
fn omp_streaming_deltas_do_not_duplicate_the_final_text() {
    let events = parse_fixture(OutputFormat::OmpJson, "omp-json.jsonl");
    let texts: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            RunEvent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["Domain skills: none\nok"]);
    let delta = omp_line(serde_json::json!({
        "type": "message_update",
        "assistantMessageEvent": {"type": "text_delta", "contentIndex": 1, "delta": "ok"}
    }));
    assert!(parse_line(OutputFormat::OmpJson, &delta).is_empty());
    let retrying = omp_line(serde_json::json!({
        "type": "agent_end", "isTerminal": false,
        "messages": [{"role": "assistant", "content": [{"type": "text", "text": "partial"}], "stopReason": "stop"}]
    }));
    assert!(parse_line(OutputFormat::OmpJson, &retrying).is_empty());
}

#[test]
fn omp_unknown_and_garbage_lines_are_ignored() {
    for line in [
        "",
        "not json",
        "[1,2]",
        r#"{"type":"advisor_cost_changed"}"#,
        r#"{"type":"future_event","x":1}"#,
        r#"{"no_type":true}"#,
        r#"{"type":"message_end","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#,
        r#"{"type":"message_end"}"#,
        r#"{"type":"session"}"#,
    ] {
        assert!(parse_line(OutputFormat::OmpJson, line).is_empty(), "{line}");
    }
}

#[test]
fn omp_mcp_and_file_steps_are_labelled() {
    let events = parse_fixture(OutputFormat::OmpJson, "omp-mcp.jsonl");
    assert!(events.contains(&RunEvent::Step("read: note.txt".to_string())));
    assert!(events.contains(&RunEvent::Step(
        "bash: mcp__teams_write_message".to_string()
    )));
    assert_eq!(
        events.last(),
        Some(&RunEvent::Final("**pineapple**".to_string()))
    );
    let direct = omp_line(serde_json::json!({
        "type": "tool_execution_start", "toolCallId": "c", "toolName": "mcp__teams_write_message",
        "args": {"conversation_id": "19:abc", "session_id": "s"}
    }));
    assert_eq!(
        parse_line(OutputFormat::OmpJson, &direct),
        vec![RunEvent::Step(
            "mcp__teams_write_message: 19:abc".to_string()
        )]
    );
}
