//! TodoWrite lists validated by Rust and recorded as `todo.updated` events (CC-09).

/// Most todos accepted from one TodoWrite.
pub const MAX_TODOS: usize = 50;
/// Characters per todo field.
pub const MAX_TODO_CHARS: usize = 500;

/// Validate a full-replacement todo list (CC-09): bounded, known statuses, ≤1 in_progress.
pub fn validate(
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let todos = arguments
        .get("todos")
        .and_then(|v| v.as_array())
        .ok_or("todos must be a list")?;
    if todos.len() > MAX_TODOS {
        return Err(format!("at most {MAX_TODOS} todos are allowed"));
    }
    let mut in_progress = 0;
    let mut clean = Vec::with_capacity(todos.len());
    for todo in todos {
        let field = |name: &str| {
            todo.get(name)
                .and_then(|v| v.as_str())
                .filter(|v| !v.trim().is_empty() && v.chars().count() <= MAX_TODO_CHARS)
                .ok_or(format!(
                    "each todo needs a non-empty {name} of at most {MAX_TODO_CHARS} characters"
                ))
        };
        let (content, status) = (field("content")?, field("status")?);
        // activeForm is optional for the model; the UI falls back to the content.
        let active = match todo.get("activeForm").and_then(|v| v.as_str()) {
            None | Some("") => content,
            Some(_) => field("activeForm")?,
        };
        match status {
            "pending" | "completed" => {}
            "in_progress" => in_progress += 1,
            other => return Err(format!("unknown todo status {other:?}")),
        }
        clean.push(serde_json::json!({
            "content": harness_core::redaction::redact_sensitive(content),
            "activeForm": harness_core::redaction::redact_sensitive(active),
            "status": status,
        }));
    }
    if in_progress > 1 {
        return Err("at most one todo can be in_progress".into());
    }
    Ok(serde_json::json!({ "todos": clean }))
}
