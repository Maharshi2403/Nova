//! CC-02/CC-04: Rust owns the agent transcript served through `model.turn`.
//! A loopback OpenAI-compatible fake stands in for the provider; no network, no spend.
use harness_core::{
    domain::{Task, TaskLimits},
    messages::ToolRequest,
    registry::{ModelDefinition, PrivacyClass},
};
use harness_runtime::{
    engine::default_python,
    live::LiveBroker,
    provider_config::{CredentialRef, ProviderKind, ProviderProfile},
};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

/// Replies to every request with `reply`; records request bodies.
async fn fake(reply: Value) -> (u16, Arc<Mutex<Vec<Value>>>) {
    fake_script(vec![(200, reply)]).await
}

/// Serves `script` in order, repeating the last reply.
async fn fake_script(script: Vec<(u16, Value)>) -> (u16, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                let n = socket.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).into_owned();
                if let Some(split) = text.find("\r\n\r\n") {
                    let length = text[..split]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if buf.len() >= split + 4 + length {
                        log.lock()
                            .unwrap()
                            .push(serde_json::from_slice(&buf[split + 4..]).unwrap());
                        break;
                    }
                }
            }
            let index = log.lock().unwrap().len().saturating_sub(1);
            let (status, reply) = script[index.min(script.len() - 1)].clone();
            let body = reply.to_string();
            let response = format!(
                "HTTP/1.1 {status} Scripted\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.ok();
        }
    });
    (port, seen)
}

fn text_reply() -> Value {
    json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"hello"}}],
        "usage":{"prompt_tokens":100,"completion_tokens":5}})
}

fn python() -> PathBuf {
    std::path::absolute(default_python(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../intelligence/.venv"),
    ))
    .unwrap()
}

fn broker(port: u16, cap: f64) -> LiveBroker {
    let mut plan: harness_core::plan::PlanProposal = serde_json::from_str(include_str!(
        "../../../tests/fixtures/plans/valid_plan.json"
    ))
    .unwrap();
    let mut spec = plan.tasks.remove(0);
    spec.limits = TaskLimits {
        max_tool_calls: 50,
        max_output_tokens: 100_000,
        timeout_seconds: 600,
        cost_cap_usd: cap,
    };
    let mut task = Task::new(harness_core::domain::RunId::new("r").unwrap(), spec).unwrap();
    task.attempt = 1; // leased attempts start at 1; envelopes reject attempt 0
    let model = ModelDefinition {
        id: "fake/coder".into(),
        provider: "fake".into(),
        model_id: "coder".into(),
        supported_tools: vec!["repo.patch".into(), "repo.read".into()],
        structured_output: true,
        context_window: 200_000,
        max_output_tokens: 4000,
        input_usd_per_million_tokens: 1.0,
        output_usd_per_million_tokens: 2.0,
        cached_input_usd_per_million_tokens: None,
        cache_write_usd_per_million_tokens: None,
        available: true,
        privacy: PrivacyClass::Private,
    };
    LiveBroker::new(model, &task, python(), "fixture-key".into()).with_profile(ProviderProfile {
        id: "fake".into(),
        kind: ProviderKind::Compatible,
        base_url: format!("http://127.0.0.1:{port}/v1"),
        credential: CredentialRef::Environment {
            variable: "UNUSED".into(),
        },
    })
}

fn turn(arguments: Value) -> ToolRequest {
    ToolRequest {
        tool: "model.turn".into(),
        arguments: arguments.as_object().unwrap().clone(),
    }
}

fn first(seq: u32, text: &str) -> Value {
    json!({
        "model_id":"coder","expect_seq":seq,
        "append":[{"role":"user","content":[{"type":"text","text":text}]}],
        "system":"You are Nova.",
        "tools":[{"name":"Read","description":"Read a file","input_schema":{"type":"object"}}],
        "max_output_tokens":1000,"timeout_seconds":30.0,"retry_attempt":1
    })
}

fn next(seq: u32, text: &str) -> Value {
    json!({
        "model_id":"coder","expect_seq":seq,
        "append":[{"role":"user","content":[{"type":"text","text":text}]}],
        "max_output_tokens":1000,"timeout_seconds":30.0,"retry_attempt":1
    })
}

fn error(response: &harness_core::messages::ToolResponse) -> String {
    response.error.clone().unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn transcript_grows_in_rust_and_prefix_is_pinned() {
    let (port, seen) = fake(text_reply()).await;
    let mut live = broker(port, 1.0);
    let (r, usage) = live.turn(&turn(first(0, "hi"))).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.result.as_ref().unwrap()["seq"], 2);
    assert_eq!(usage.unwrap().output_tokens, Some(5));
    let (r, _) = live.turn(&turn(next(2, "again"))).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(live.transcript().len(), 4);
    // The provider saw the whole conversation, rebuilt by Rust from its own transcript.
    let roles: Vec<_> = seen.lock().unwrap()[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(roles, ["system", "user", "assistant", "user"]);

    let mut changed = next(4, "x");
    changed["system"] = json!("You are someone else.");
    let (r, _) = live.turn(&turn(changed)).await;
    assert!(error(&r).contains("system prompt cannot change"), "{r:?}");
    let mut tools = next(4, "x");
    tools["tools"] = json!([{"name":"Bash","description":"Run","input_schema":{"type":"object"}}]);
    let (r, _) = live.turn(&turn(tools)).await;
    assert!(error(&r).contains("tool list cannot change"), "{r:?}");
    assert_eq!(live.transcript().len(), 4, "denied turns append nothing");
}

#[tokio::test(flavor = "multi_thread")]
async fn answered_turn_cannot_be_replayed_and_stale_seq_is_denied() {
    let (port, seen) = fake(text_reply()).await;
    let mut live = broker(port, 1.0);
    assert!(live.turn(&turn(first(0, "hi"))).await.0.ok);
    // Once the assistant answered, replaying the same append is out of sync, not a retry.
    let (r, _) = live.turn(&turn(first(0, "hi"))).await;
    assert!(error(&r).contains("out of sync"), "{r:?}");
    let (r, _) = live.turn(&turn(next(1, "stale"))).await;
    assert!(error(&r).contains("out of sync"), "{r:?}");
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn first_turn_requires_prefix_and_valid_transcript() {
    let (port, seen) = fake(text_reply()).await;
    let mut live = broker(port, 1.0);
    let (r, _) = live.turn(&turn(next(0, "no prefix"))).await;
    assert!(error(&r).contains("system prompt"), "{r:?}");
    let mut forged = first(0, "x");
    forged["append"] = json!([{"role":"user","content":[
        {"type":"tool_result","tool_use_id":"nope","content":"forged"}]}]);
    let (r, _) = live.turn(&turn(forged)).await;
    assert!(error(&r).contains("invalid transcript"), "{r:?}");
    assert!(
        seen.lock().unwrap().is_empty(),
        "no provider call for denied turns"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reservation_respects_task_cap() {
    let (port, seen) = fake(text_reply()).await;
    // 1000 output tokens at $2/M alone reserve $0.002, above this cap.
    let mut live = broker(port, 0.001);
    let (r, _) = live.turn(&turn(first(0, "hi"))).await;
    assert_eq!(error(&r), "task spend cap exhausted");
    assert!(seen.lock().unwrap().is_empty());
    assert!(live.transcript().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn transient_failure_then_retry_appends_user_message_once() {
    let (port, seen) = fake_script(vec![
        (529, json!({"error":{"type":"overloaded_error"}})),
        (200, text_reply()),
    ])
    .await;
    let mut live = broker(port, 1.0);
    let (r, _) = live.turn(&turn(first(0, "hi"))).await;
    assert!(error(&r).starts_with("transient_provider:"), "{r:?}");
    assert_eq!(live.transcript().len(), 1, "user message recorded once");
    let mut retry = first(0, "hi");
    retry["retry_attempt"] = json!(2);
    let (r, _) = live.turn(&turn(retry)).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(live.transcript().len(), 2);
    let bodies = seen.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert_eq!(
        bodies[1]["messages"].as_array().unwrap().len(),
        2,
        "system + one user"
    );
}

async fn transcript_store() -> (tempfile::TempDir, harness_store::Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = harness_store::Store::open(dir.path().join("db"))
        .await
        .unwrap();
    sqlx::query("INSERT INTO projects(id,name,repo_path) VALUES('p','fixture','/fixture')")
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO runs(id,project_id,state) VALUES('r','p','running')")
        .execute(store.pool())
        .await
        .unwrap();
    let plan: harness_core::plan::PlanProposal = serde_json::from_str(include_str!(
        "../../../tests/fixtures/plans/valid_plan.json"
    ))
    .unwrap();
    sqlx::query("INSERT INTO tasks(run_id,id,state,agent_priority,spec_json) VALUES('r',?,'running',1,'{}')").bind(plan.tasks[0].id.as_str()).execute(store.pool()).await.unwrap();
    (dir, store)
}

#[tokio::test(flavor = "multi_thread")]
async fn transcript_restores_after_broker_restart() {
    let (_dir, store) = transcript_store().await;
    let (port, seen) = fake(text_reply()).await;
    let mut first_broker = broker(port, 1.0).with_transcript_store(store.clone());
    let (r, _) = first_broker.turn(&turn(first(0, "first turn"))).await;
    assert!(r.ok, "{r:?}");
    drop(first_broker);
    let mut resumed = broker(port, 1.0).with_transcript_store(store.clone());
    let (r, _) = resumed.turn(&turn(next(2, "second turn"))).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(resumed.transcript().len(), 4);
    assert_eq!(
        seen.lock().unwrap()[1]["messages"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    let id: String = sqlx::query_scalar("SELECT id FROM agents")
        .fetch_one(store.pool())
        .await
        .unwrap();
    let snapshot = store.load_agent(&id).await.unwrap();
    assert_eq!(snapshot.messages.len(), 4);
    assert_eq!(snapshot.calls, 2);
    assert_eq!(snapshot.output_tokens, 10);
}

#[tokio::test(flavor = "multi_thread")]
async fn restored_transcript_keeps_spend_cap_binding() {
    let (_dir, store) = transcript_store().await;
    let (port, seen) = fake(text_reply()).await;
    let mut original = broker(port, 1.0).with_transcript_store(store.clone());
    assert!(original.turn(&turn(first(0, "hi"))).await.0.ok);
    let spent: f64 = sqlx::query_scalar("SELECT reserved_usd FROM agents")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert!(spent > 0.0);
    drop(original);
    let mut restored = broker(port, spent).with_transcript_store(store);
    let response = restored.turn(&turn(next(2, "again"))).await.0;
    assert_eq!(error(&response), "task spend cap exhausted");
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "restart must not reset task spend"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn persisted_turn_redacts_before_provider_dispatch() {
    let (_dir, store) = transcript_store().await;
    let (port, seen) = fake(text_reply()).await;
    let secret = "synthetic-cc02-dispatch-credential";
    harness_core::redaction::register_secret(secret);
    let mut live = broker(port, 1.0).with_transcript_store(store.clone());
    let response = live
        .turn(&turn(first(0, &format!("Read {secret}"))))
        .await
        .0;
    assert!(response.ok, "{response:?}");
    assert!(!seen.lock().unwrap()[0].to_string().contains(secret));
    let raw: String = sqlx::query_scalar("SELECT json FROM transcript_blocks WHERE role='user'")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert!(!raw.contains(secret));
    assert!(raw.contains("[REDACTED]"));
}

#[tokio::test(flavor = "multi_thread")]
async fn assembled_request_respects_grant() {
    let (_dir, store) = transcript_store().await;
    let (port, seen) = fake(text_reply()).await;
    let mut live = broker(port, 0.10).with_transcript_store(store.clone());
    let mut request = first(0, "hi");
    request["system"] = json!("a".repeat(80_000));
    assert!(live.turn(&turn(request)).await.0.ok);
    // Delta alone is affordable; the prefix plus persisted conversation is not.
    let response = live.turn(&turn(next(2, &"b".repeat(40_000)))).await.0;
    assert_eq!(error(&response), "task spend cap exhausted");
    assert_eq!(seen.lock().unwrap().len(), 1);
    let id: String = sqlx::query_scalar("SELECT id FROM agents")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(store.load_agent(&id).await.unwrap().messages.len(), 2);
}

/// CC-12: a broker routed at the main tier, with a pricier strong tier on the same provider.
fn routed(port: u16, cap: f64, strong_input_price: f64) -> LiveBroker {
    use harness_core::{
        registry::ModelRegistry,
        routing::RoutingPolicy,
        routing_tiers::{ModelTier, RoutingDecision},
    };
    let live = broker(port, cap);
    let main = live.model.clone();
    let mut strong = main.clone();
    strong.id = "fake/strong".into();
    strong.model_id = "strong".into();
    strong.input_usd_per_million_tokens = strong_input_price;
    let registry: ModelRegistry =
        serde_json::from_value(json!({"models":[main.clone(), strong]})).unwrap();
    let policy = RoutingPolicy {
        low_model: main.id.clone(),
        medium_model: main.id.clone(),
        high_model: "fake/strong".into(),
    };
    let decision = RoutingDecision {
        role: "coder".into(),
        tier: ModelTier::Main,
        model: main.id.clone(),
        reason: "Medium/Low -> main: planner Medium/Low".into(),
        score: 3,
    };
    live.with_routing(policy, registry, &decision)
}

#[tokio::test(flavor = "multi_thread")]
async fn routing_event_emitted_with_reason() {
    let (port, seen) = fake(text_reply()).await;
    let mut live = routed(port, 1.0, 3.0);
    let events = live.take_route_events();
    assert_eq!(events.len(), 1, "initial choice is explainable");
    assert_eq!(events[0].tier.as_str(), "main");
    assert!(live.turn(&turn(first(0, "hi"))).await.0.ok);
    assert!(live.take_route_events().is_empty(), "no signal, no switch");
    for _ in 0..3 {
        live.observe_tool(true, false);
    }
    // The worker keeps naming its assigned model; Rust answers with the stronger one.
    let (r, usage) = live.turn(&turn(next(2, "again"))).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(usage.unwrap().model_id, "strong");
    assert_eq!(seen.lock().unwrap()[1]["model"], "strong");
    let events = live.take_route_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].tier.as_str(), "strong");
    assert_eq!(events[0].model, "fake/strong");
    assert_eq!(events[0].reason, "escalated: repeated_tool_errors");
    assert_eq!(live.transcript().len(), 4, "transcript survives the switch");
}

#[tokio::test(flavor = "multi_thread")]
async fn escalation_respects_budget() {
    let (port, seen) = fake(text_reply()).await;
    let mut live = routed(port, 0.05, 1_000_000.0);
    assert!(live.turn(&turn(first(0, "hi"))).await.0.ok);
    live.observe_tool(true, true);
    live.observe_tool(true, true);
    let (r, _) = live.turn(&turn(next(2, "again"))).await;
    let reason = error(&r);
    assert!(
        reason.starts_with("blocked: escalation to the strong tier"),
        "{reason}"
    );
    assert!(reason.contains("two_failed_fix_rounds"), "{reason}");
    assert_eq!(seen.lock().unwrap().len(), 1, "no dispatch past the budget");
}

/// CC-08: an OpenAI-compatible tool-call reply.
fn tool_reply(id: &str, name: &str, input: Value) -> (u16, Value) {
    (
        200,
        json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,
            "tool_calls":[{"id":id,"type":"function","function":{"name":name,"arguments":input.to_string()}}]}}],
            "usage":{"prompt_tokens":100,"completion_tokens":5}}),
    )
}

fn result_turn(seq: u32, id: &str, content: &str, is_error: bool) -> Value {
    json!({
        "model_id":"coder","expect_seq":seq,
        "append":[{"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":content,"is_error":is_error}]}],
        "max_output_tokens":1000,"timeout_seconds":30.0,"retry_attempt":1
    })
}

/// Six assistant turns: Write, a failing Bash check, then four large Reads.
async fn long_conversation() -> (LiveBroker, Arc<Mutex<Vec<Value>>>) {
    long_conversation_with(None).await
}

async fn long_conversation_with(
    store: Option<harness_store::Store>,
) -> (LiveBroker, Arc<Mutex<Vec<Value>>>) {
    let mut script = vec![
        tool_reply("c1", "Write", json!({"file_path":"app.py","content":"x"})),
        tool_reply("c2", "Bash", json!({"command":"python -m pytest -q"})),
    ];
    for i in 3..=6 {
        script.push(tool_reply(
            &format!("c{i}"),
            "Read",
            json!({"file_path":"big.py"}),
        ));
    }
    script.push((
        200,
        json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant",
            "content":"SUMMARY: wrote app.py; pytest fails in test_add."}}],
            "usage":{"prompt_tokens":900,"completion_tokens":40}}),
    ));
    let (port, seen) = fake_script(script).await;
    let mut live = broker(port, 1.0);
    if let Some(store) = store {
        live = live.with_transcript_store(store);
    }
    let mut task = first(
        0,
        "# Task: fix add\n## Acceptance commands\n- python -m pytest -q",
    );
    task["tools"] = json!([
        {"name":"Read","description":"Read a file","input_schema":{"type":"object"}},
        {"name":"Write","description":"Write a file","input_schema":{"type":"object"}},
        {"name":"Bash","description":"Run","input_schema":{"type":"object"}}]);
    assert!(live.turn(&turn(task)).await.0.ok);
    let results = [
        ("c1", "app.py updated.".to_owned(), false),
        (
            "c2",
            format!(
                "exit code: 1\nstdout:\n{}\nFAILED test_add - assert 1 == 2",
                ".".repeat(60_000)
            ),
            true,
        ),
        ("c3", "x".repeat(200), false),
        ("c4", "y".repeat(200), false),
        ("c5", "z".repeat(200), false),
    ];
    for (i, (id, content, is_error)) in results.iter().enumerate() {
        let (r, _) = live
            .turn(&turn(result_turn(2 + 2 * i as u32, id, content, *is_error)))
            .await;
        assert!(r.ok, "{r:?}");
    }
    assert_eq!(live.transcript().len(), 12);
    (live, seen)
}

fn compact_request() -> ToolRequest {
    ToolRequest {
        tool: "model.compact".into(),
        arguments: serde_json::Map::new(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn compaction_preserves_changed_files_and_failing_tests() {
    let (mut live, seen) = long_conversation().await;
    let (r, _) = live.compact(&compact_request()).await;
    assert!(r.ok, "{r:?}");
    let result = r.result.unwrap();
    assert_eq!(result["compacted_messages"], 5);
    assert_eq!(result["seq"], 8, "summary + the last four assistant turns");
    let summary = serde_json::to_string(&live.transcript()[0]).unwrap();
    assert!(summary.contains("SUMMARY: wrote app.py"), "{summary}");
    assert!(summary.contains("- app.py"), "{summary}");
    assert!(
        summary.contains("python -m pytest -q -> exit code: 1 (failed)"),
        "{summary}"
    );
    assert!(summary.contains("FAILED test_add"), "{summary}");
    // The summariser saw the history as data and was offered no tools.
    let request = seen.lock().unwrap().last().unwrap().clone();
    assert!(request.get("tools").is_none(), "{request}");
    assert!(request["messages"].to_string().contains("FAILED test_add"));
}

#[tokio::test(flavor = "multi_thread")]
async fn compaction_never_drops_acceptance() {
    let (mut live, _) = long_conversation().await;
    assert!(live.compact(&compact_request()).await.0.ok);
    let first = serde_json::to_string(&live.transcript()[0]).unwrap();
    assert!(
        first.contains("## Acceptance commands\\n- python -m pytest -q"),
        "{first}"
    );
    assert_eq!(
        live.transcript()[0].content[0],
        harness_core::agent::ContentBlock::Text {
            text: "# Task: fix add\n## Acceptance commands\n- python -m pytest -q".into()
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn compacted_request_smaller_than_threshold() {
    let (mut live, seen) = long_conversation().await;
    let before = seen.lock().unwrap().last().unwrap().to_string().len();
    assert!(live.compact(&compact_request()).await.0.ok);
    // The worker continues with the new sequence; the next turn is much smaller.
    let (r, _) = live.turn(&turn(result_turn(8, "c6", "ok", false))).await;
    assert!(r.ok, "{r:?}");
    let after = seen.lock().unwrap().last().unwrap().to_string().len();
    assert!(after * 4 < before, "{after} vs {before}");
    let (r, _) = live
        .turn(&turn(result_turn(12, "c6", "stale", false)))
        .await;
    assert!(
        error(&r).contains("out of sync"),
        "the pre-compaction seq is stale"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn compaction_cost_recorded() {
    let (mut live, _) = long_conversation().await;
    let (r, usage) = live.compact(&compact_request()).await;
    assert!(r.ok, "{r:?}");
    let usage = usage.unwrap();
    assert_eq!(usage.input_tokens, Some(900));
    assert_eq!(usage.output_tokens, Some(40));
    // Registry prices: $1/M input, $2/M output.
    assert!((usage.cost_usd.unwrap() - (900.0 + 80.0) / 1e6).abs() < 1e-12);
    // Too little history is refused without a provider call.
    let (port, seen) = fake(text_reply()).await;
    let mut fresh = broker(port, 1.0);
    assert!(fresh.turn(&turn(first(0, "hi"))).await.0.ok);
    let (r, _) = fresh.compact(&compact_request()).await;
    assert!(error(&r).contains("nothing to compact"), "{r:?}");
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn compaction_persists_across_broker_restart() {
    let (_dir, store) = transcript_store().await;
    let (mut live, _) = long_conversation_with(Some(store.clone())).await;
    assert!(live.compact(&compact_request()).await.0.ok);
    let compacted = live.transcript().to_vec();
    drop(live);
    let id: String = sqlx::query_scalar("SELECT id FROM agents")
        .fetch_one(store.pool())
        .await
        .unwrap();
    let snapshot = store.load_agent(&id).await.unwrap();
    assert_eq!(
        snapshot.messages, compacted,
        "the store serves the compacted view"
    );
    assert_eq!(snapshot.calls, 7, "six turns plus the summary call");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_provider_turn_resumes_into_the_same_message() {
    use harness_core::agent::{AgentMessage, ContentBlock, Role};
    let (port, _) = fake(text_reply()).await;
    let paused = AgentMessage {
        role: Role::Assistant,
        content: vec![ContentBlock::ServerTool {
            block: json!({"type":"server_tool_use","id":"srvtoolu_1","name":"web_search",
                "input":{"query":"tokio"}})
            .as_object()
            .unwrap()
            .clone(),
        }],
    };
    let user = AgentMessage {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: "what is tokio?".into(),
        }],
    };
    let mut live = broker(port, 1.0).with_seed(vec![user.clone(), paused.clone()]);
    let mut resume = first(2, "unused");
    resume["append"] = json!([]);
    let (r, _) = live.turn(&turn(resume)).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.result.as_ref().unwrap()["seq"], 2, "no new message");
    assert_eq!(live.transcript().len(), 2);
    assert_eq!(
        live.transcript()[1].content.len(),
        2,
        "paused block plus the reply"
    );
    // Without a paused server block, a turn must still end with a user message.
    let mut plain = broker(port, 1.0).with_seed(vec![
        user,
        AgentMessage {
            role: Role::Assistant,
            content: vec![ContentBlock::Text { text: "hi".into() }],
        },
    ]);
    let mut again = first(2, "unused");
    again["append"] = json!([]);
    let (r, _) = plain.turn(&turn(again)).await;
    assert!(error(&r).contains("must end with a user message"), "{r:?}");
}

#[test]
fn native_search_reserves_its_search_fees() {
    use harness_core::agent::ToolSpec;
    let native = ToolSpec {
        name: "web_search".into(),
        description: "Search the web (run by the model provider).".into(),
        input_schema: json!({"type":"object","x-nova-native":"web_search_20250305"})
            .as_object()
            .unwrap()
            .clone()
            .into_iter()
            .collect(),
    };
    assert!(harness_runtime::live::native_search_offered(&[native]));
    assert!(!harness_runtime::live::native_search_offered(&[]));
    assert_eq!(harness_runtime::live::NATIVE_SEARCH_USD, 0.01);
}
