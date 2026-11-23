//! CC-01: cross-language agent-turn fixtures (shared with intelligence/tests).
use std::fs;
use std::path::{Path, PathBuf};

use harness_core::agent::*;
use serde_json::{Value, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixtures(kind: &str) -> Vec<(String, String, Value)> {
    let dir = repo_root().join("tests/fixtures/agent").join(kind);
    let mut out: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .map(|p| {
            let doc: Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                doc["kind"].as_str().unwrap().to_owned(),
                doc["value"].clone(),
            )
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(!out.is_empty());
    out
}

fn schema_accepts(kind: &str, value: &Value) -> bool {
    let mut schema: Value = serde_json::from_str(
        &fs::read_to_string(repo_root().join("schemas/agent-turn.schema.json")).unwrap(),
    )
    .unwrap();
    schema["$ref"] = json!(format!("#/$defs/{kind}"));
    jsonschema::validator_for(&schema).unwrap().is_valid(value)
}

/// Full Rust-side acceptance: serde shape plus semantic rules. Returns the round trip.
fn rust_accepts(kind: &str, value: &Value) -> Result<Value, String> {
    let s = |e: &dyn std::fmt::Display| e.to_string();
    match kind {
        "turn_request" => {
            let r: TurnRequest = serde_json::from_value(value.clone()).map_err(|e| s(&e))?;
            if let Some(tools) = &r.tools {
                validate_tools(tools).map_err(|e| s(&e))?;
            }
            if let Some(system) = &r.system {
                validate_system(system).map_err(|e| s(&e))?;
            }
            if r.expect_seq == 0 {
                validate_transcript(&r.append).map_err(|e| s(&e))?;
            }
            Ok(serde_json::to_value(r).unwrap())
        }
        "turn_result" => {
            let r: TurnResult = serde_json::from_value(value.clone()).map_err(|e| s(&e))?;
            Ok(serde_json::to_value(r).unwrap())
        }
        "transcript" => {
            let t: Vec<AgentMessage> = serde_json::from_value(value.clone()).map_err(|e| s(&e))?;
            validate_transcript(&t).map_err(|e| s(&e))?;
            Ok(serde_json::to_value(t).unwrap())
        }
        other => panic!("unknown fixture kind {other}"),
    }
}

/// Serde fills optional fields with defaults; compare ignoring absent-vs-default.
fn normalized(mut value: Value) -> Value {
    fn walk(v: &mut Value) {
        match v {
            Value::Object(map) => {
                map.retain(|k, x| !(x.is_null() || (k == "is_error" && x == &json!(false))));
                map.values_mut().for_each(walk);
            }
            Value::Array(items) => items.iter_mut().for_each(walk),
            _ => {}
        }
    }
    walk(&mut value);
    value
}

#[test]
fn valid_agent_fixtures_pass_schema_serde_and_semantics() {
    for (name, kind, value) in fixtures("valid") {
        assert!(schema_accepts(&kind, &value), "schema rejected {name}");
        let round = rust_accepts(&kind, &value).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(
            normalized(round),
            normalized(value),
            "round trip changed {name}"
        );
    }
}

#[test]
fn invalid_agent_fixtures_are_rejected_by_rust_itself() {
    for (name, kind, value) in fixtures("invalid") {
        assert!(rust_accepts(&kind, &value).is_err(), "rust accepted {name}");
    }
}

fn read_tool() -> Vec<ToolSpec> {
    vec![ToolSpec {
        name: "Read".into(),
        description: "Read a file".into(),
        input_schema: json!({"type":"object"}).as_object().unwrap().clone(),
    }]
}

#[test]
fn assistant_turn_cannot_call_tools_that_were_not_offered() {
    let content = vec![ContentBlock::ToolUse {
        thought_signature: None,
        id: "a".into(),
        name: "Bash".into(),
        input: Default::default(),
    }];
    assert!(validate_assistant_turn(&content, StopReason::ToolUse, &read_tool()).is_err());
    let content = vec![ContentBlock::ToolUse {
        thought_signature: None,
        id: "a".into(),
        name: "Read".into(),
        input: Default::default(),
    }];
    assert!(validate_assistant_turn(&content, StopReason::ToolUse, &read_tool()).is_ok());
}

#[test]
fn tool_use_stop_reason_requires_tool_calls() {
    let content = vec![ContentBlock::Text {
        text: "done".into(),
    }];
    assert!(validate_assistant_turn(&content, StopReason::ToolUse, &read_tool()).is_err());
    assert!(validate_assistant_turn(&content, StopReason::EndTurn, &read_tool()).is_ok());
}

#[test]
fn oversize_block_rejected() {
    let big = "x".repeat(MAX_BLOCK_BYTES + 1);
    let transcript = vec![AgentMessage {
        role: Role::User,
        content: vec![ContentBlock::Text { text: big }],
    }];
    assert!(matches!(
        validate_transcript(&transcript),
        Err(ContractError::Block(0, _))
    ));
}

#[test]
fn trailing_unanswered_tool_use_is_allowed_until_answered() {
    let transcript: Vec<AgentMessage> = serde_json::from_value(json!([
        {"role":"user","content":[{"type":"text","text":"go"}]},
        {"role":"assistant","content":[{"type":"tool_use","id":"a","name":"Read","input":{}}]}
    ]))
    .unwrap();
    assert!(validate_transcript(&transcript).is_ok());
}

#[test]
fn server_tool_blocks_are_assistant_only_and_typed() {
    use harness_core::agent::{AgentMessage, ContentBlock, Role, validate_transcript};
    let server = |kind: &str| ContentBlock::ServerTool {
        block: serde_json::json!({"type": kind, "id": "srv1"})
            .as_object()
            .unwrap()
            .clone(),
    };
    let user = AgentMessage {
        role: Role::User,
        content: vec![ContentBlock::Text { text: "hi".into() }],
    };
    let assistant = |block| AgentMessage {
        role: Role::Assistant,
        content: vec![block],
    };
    assert!(validate_transcript(&[user.clone(), assistant(server("server_tool_use"))]).is_ok());
    assert!(
        validate_transcript(&[user.clone(), assistant(server("web_search_tool_result"))]).is_ok()
    );
    assert!(validate_transcript(&[user.clone(), assistant(server("code_execution"))]).is_err());
    let from_user = AgentMessage {
        role: Role::User,
        content: vec![server("server_tool_use")],
    };
    assert!(validate_transcript(&[from_user]).is_err());
    let json = serde_json::to_value(server("server_tool_use")).unwrap();
    assert_eq!(json["type"], "server_tool");
    assert_eq!(json["block"]["type"], "server_tool_use");
}
