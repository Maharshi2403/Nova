//! CC-16: `nova -p` against a scripted OpenAI-compatible fake; stable JSON output.
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::Command,
};

fn python() -> PathBuf {
    let venv = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../intelligence/.venv");
    std::path::absolute(harness_runtime::engine::default_python(&venv)).unwrap()
}

/// Answers every request with the next reply (the last one repeats).
fn fake(replies: Vec<Value>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for (index, stream) in listener.incoming().enumerate() {
            let mut stream = stream.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                let n = stream.read(&mut chunk).unwrap_or(0);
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
                        break;
                    }
                }
            }
            let body = replies[index.min(replies.len() - 1)].to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    port
}

#[test]
fn headless_json_schema_stable() {
    let script = || {
        vec![
            json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,
            "tool_calls":[{"id":"c1","type":"function","function":{"name":"Read","arguments":"{\"file_path\":\"README.md\"}"}}]}}],
            "usage":{"prompt_tokens":100,"completion_tokens":10}}),
            json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"The README says hi."}}],
            "usage":{"prompt_tokens":120,"completion_tokens":8}}),
        ]
    };
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(repo.join("README.md"), "hi\n").unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let model = |id: &str, tier: &str| {
        json!({"id":format!("fake/{id}"),"provider":"fake","model_id":id,"display_name":id,
        "context_window":64000,"max_output_tokens":4000,"input_usd_per_million_tokens":1.0,
        "output_usd_per_million_tokens":2.0,"structured_output":true,"tier":tier,"metadata_source":"test"})
    };
    let configure = |port: u16| {
        std::fs::write(data.join("providers.json"), json!({
        "version":1,
        "providers":[{"id":"fake","kind":"compatible","base_url":format!("http://127.0.0.1:{port}/v1"),
            "credential":{"source":"environment","variable":"NOVA_HEADLESS_KEY"}}],
        "models":[model("small","low"), model("mid","medium"), model("large","high")],
        "routes":{},"python":python()
    }).to_string()).unwrap()
    };
    let run = |format: &str| {
        configure(fake(script()));
        Command::new(env!("CARGO_BIN_EXE_nova"))
            .args([
                "--daemon-dir",
                data.to_str().unwrap(),
                "-p",
                "What does the README say?",
                "--output-format",
                format,
            ])
            .current_dir(&repo)
            .env("NOVA_HEADLESS_KEY", "fixture-key")
            .env("NOVA_IGNORE_CLAUDE_CONFIG", "1")
            .output()
            .unwrap()
    };
    let output = run("json");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut keys: Vec<_> = report.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "cost_usd",
            "duration_ms",
            "error",
            "is_error",
            "num_turns",
            "output_tokens",
            "result",
            "session_id",
            "subtype",
            "total_cost_usd",
            "type",
            "usage"
        ]
    );
    assert_eq!(report["type"], "result");
    assert_eq!(report["result"], "The README says hi.");
    assert_eq!(report["is_error"], false);
    assert_eq!(report["num_turns"], 2);
    assert!(report["cost_usd"].as_f64().unwrap() > 0.0);
    // stream-json: one JSON event per line, ending with the same result object.
    let output = run("stream-json");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // Agent observability events are interleaved; the rest of the stream is unchanged.
    let agent = |l: &Value| l["type"] == "system" && l["subtype"] == "agent";
    let usage: Vec<&Value> = lines.iter().filter(|l| agent(l)).collect();
    assert_eq!(usage.len(), 2, "one lead usage event per model turn");
    assert_eq!(usage[0]["event"], "usage");
    assert_eq!(usage[0]["id"], "lead");
    assert!(usage[1]["turns"].as_u64().unwrap() >= 2);
    let lines: Vec<Value> = lines.into_iter().filter(|l| !agent(l)).collect();
    let kinds: Vec<_> = lines
        .iter()
        .map(|l| l["type"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        kinds,
        ["system", "assistant", "user", "assistant", "result"]
    );
    assert_eq!(lines[1]["summary"], "README.md");
    // text: just the answer.
    let output = run("text");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "The README says hi."
    );
}

#[test]
fn chat_repl_reads_messages_and_slash_commands() {
    let port = fake(vec![
        json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"Hello from Nova."}}],
        "usage":{"prompt_tokens":50,"completion_tokens":5}}),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let model = |id: &str, tier: &str| {
        json!({"id":format!("fake/{id}"),"provider":"fake","model_id":id,"display_name":id,
        "context_window":64000,"max_output_tokens":4000,"input_usd_per_million_tokens":1.0,
        "output_usd_per_million_tokens":2.0,"structured_output":true,"tier":tier,"metadata_source":"test"})
    };
    std::fs::write(data.join("providers.json"), json!({
        "version":1,
        "providers":[{"id":"fake","kind":"compatible","base_url":format!("http://127.0.0.1:{port}/v1"),
            "credential":{"source":"environment","variable":"NOVA_REPL_KEY"}}],
        "models":[model("small","low"), model("mid","medium"), model("large","high")],
        "routes":{},"python":python()
    }).to_string()).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_nova"))
        .args(["--daemon-dir", data.to_str().unwrap(), "chat"])
        .current_dir(&repo)
        .env("NOVA_REPL_KEY", "fixture-key")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"hi there\n/cost\n/mode acceptEdits\n/bogus\n/exit\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("Nova chat") && stdout.contains("model fake/mid"),
        "{stdout}"
    );
    assert!(stdout.contains("Hello from Nova."), "{stdout}");
    assert!(stdout.contains("output tokens"), "{stdout}");
    assert!(stdout.contains("permissions: acceptEdits"), "{stdout}");
    assert!(stdout.contains("Unknown command /bogus"), "{stdout}");
    assert!(
        stdout.contains("Resume with `nova chat --resume"),
        "{stdout}"
    );
    assert_eq!(std::fs::read_dir(data.join("sessions")).unwrap().count(), 1);
}
