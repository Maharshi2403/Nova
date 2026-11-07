//! Bounded diagnostic text. Private prompts are never a log source.
use regex::Regex;
use std::sync::{Mutex, OnceLock};
pub const MAX_LOG_BYTES: usize = 64 * 1024;
static SECRETS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

/// Shortest credential masked by exact match. Shorter values (test keys, typos) would
/// rewrite ordinary words, tool names and JSON enums throughout every transcript.
pub const MIN_SECRET_BYTES: usize = 8;

/// Register runtime credentials for exact masking, in addition to pattern masking.
pub fn register_secret(secret: &str) {
    if secret.len() < MIN_SECRET_BYTES || secret.len() > 4096 {
        return;
    }
    let mut secrets = SECRETS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !secrets.iter().any(|v| v == secret) {
        if secrets.len() == 128 {
            secrets.remove(0);
        }
        secrets.push(secret.into());
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    }
}

pub fn redact(input: &str) -> String {
    let mut result = redact_sensitive(input);
    if result.len() > MAX_LOG_BYTES {
        let mut end = MAX_LOG_BYTES - 12;
        while !result.is_char_boundary(end) {
            end -= 1;
        }
        result.truncate(end);
        result.push_str(" [truncated]");
    }
    result
}

/// Redact bounded transcript content without the diagnostic-log truncation limit.
/// Callers must enforce their own input size cap before invoking this function.
pub fn redact_sensitive(input: &str) -> String {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| Regex::new(r#"(?i)(bearer\s+[^\s"',;]+|\bsk-[a-z0-9_-]{8,}|(?:api[_-]?key|access[_-]?token|password|secret)\s*["']?\s*[:=]\s*["']?[^\s"',;}]+)"#).expect("static redaction expression"));
    let mut result = pattern.replace_all(input, "[REDACTED]").into_owned();
    if let Some(secrets) = SECRETS.get() {
        for secret in secrets.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            result = result.replace(secret, "[REDACTED]");
        }
    }
    result
}

pub fn redact_json(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => *text = redact(text),
        serde_json::Value::Array(items) => items.iter_mut().for_each(redact_json),
        serde_json::Value::Object(map) => {
            for (key, value) in map {
                if matches!(
                    key.to_ascii_lowercase().as_str(),
                    "prompt"
                        | "messages"
                        | "authorization"
                        | "api_key"
                        | "password"
                        | "secret"
                        | "token"
                ) {
                    *value = "[REDACTED]".into();
                } else {
                    redact_json(value);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod short_secret_tests {
    #[test]
    fn short_secrets_do_not_mask_ordinary_text() {
        super::register_secret("k");
        assert_eq!(
            super::redact_sensitive("tool_use keeps working"),
            "tool_use keeps working"
        );
        super::register_secret("long-enough-secret-123");
        assert_eq!(
            super::redact_sensitive("x long-enough-secret-123 y"),
            "x [REDACTED] y"
        );
    }
}
