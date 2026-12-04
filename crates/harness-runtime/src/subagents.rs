//! Subagent definitions and limits for the Task tool (CC-13).
//!
//! Rust decides every spawn: depth ≤ [`MAX_DEPTH`], an output-token share of the
//! parent's remaining allowance, a tool subset per type, and a model tier that never
//! exceeds the type's default unless a definition says `model: inherit`.

use harness_core::routing_tiers::ModelTier;
use std::path::Path;

/// Deepest subagent level (the task's own agent is depth 0).
pub const MAX_DEPTH: u32 = 2;
/// Concurrent subagents per run or chat batch.
pub const MAX_CONCURRENT: usize = 32;
/// Fraction of the parent's remaining output tokens a spawn batch may use.
pub const OUTPUT_FRACTION: f64 = 0.25;
/// Bytes of a child's final message returned to the parent.
pub const MAX_RESULT_BYTES: usize = 16 * 1024;
/// Subagents in one Task batch.
pub const MAX_BATCH: usize = 32;
/// Custom definitions read from `.nova/agents`.
const MAX_CUSTOM_AGENTS: usize = 32;
const MAX_DEFINITION_BYTES: u64 = 32 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TierChoice {
    Fixed(ModelTier),
    /// The parent's current tier (`model: inherit`).
    Inherit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentDefinition {
    pub name: String,
    pub description: String,
    /// Model-facing tool names this type may use.
    pub tools: Vec<String>,
    pub tier: TierChoice,
    /// Role instructions appended to the shared subagent prompt.
    pub system: String,
    /// Read-only types never receive write grants.
    pub read_only: bool,
}

const READ_TOOLS: [&str; 4] = ["Read", "Glob", "Grep", "Bash"];
const WRITE_TOOLS: [&str; 7] = ["Read", "Glob", "Grep", "Bash", "Edit", "MultiEdit", "Write"];
/// Tools a team role may also use (chat only; daemon agents never get them).
const ROLE_TOOLS: [&str; 9] = [
    "Read",
    "Glob",
    "Grep",
    "Bash",
    "Edit",
    "MultiEdit",
    "Write",
    "WebFetch",
    "WebSearch",
];

fn owned(tools: &[&str]) -> Vec<String> {
    tools.iter().map(|t| (*t).to_owned()).collect()
}

/// Built-in subagent types.
pub fn builtin(name: &str) -> Option<AgentDefinition> {
    let (description, tools, tier, read_only, system): (&str, &[&str], _, _, &str) = match name {
        "explore" => (
            "Fast read-only search of the codebase",
            &READ_TOOLS,
            ModelTier::Fast,
            true,
            "You are an explore subagent. Search and read to answer the question you were \
             given. You cannot edit files, and Bash is limited to read-only commands. Reply \
             with a concise report: the answer, the relevant file:line references and \
             anything uncertain. Do not paste whole files.",
        ),
        "reviewer" => (
            "Read-only review of a change, returning a verdict",
            &READ_TOOLS,
            ModelTier::Main,
            true,
            "You are a reviewer subagent. Inspect the change you were asked to review, run \
             the relevant tests or linters if allowed, and reply with a verdict line \
             `VERDICT: approve` or `VERDICT: request_changes`, followed by numbered, \
             specific items with file:line references.",
        ),
        "debugger" => (
            "Investigates a failure and fixes its root cause",
            &WRITE_TOOLS,
            ModelTier::Main,
            false,
            "You are a debugger subagent. Reproduce the failure, find the root cause, make \
             the smallest fix within scope and verify it. Reply with the cause, the fix and \
             how you verified it.",
        ),
        "general" => (
            "General-purpose agent for a self-contained side task",
            &WRITE_TOOLS,
            ModelTier::Main,
            false,
            "You are a general-purpose subagent working on one side task for the main \
             agent. Do exactly what was asked and reply with a concise report of what you \
             found or changed.",
        ),
        _ => return None,
    };
    Some(AgentDefinition {
        name: name.into(),
        description: description.into(),
        tools: owned(tools),
        tier: TierChoice::Fixed(tier),
        system: system.into(),
        read_only,
    })
}

/// Parse a `.nova/agents/<name>.md` definition: `---` frontmatter with `name`,
/// `description`, optional `tools` (comma list) and `model`
/// (`fast|main|strong|inherit`), then the system prompt body.
pub fn parse_definition(text: &str) -> Result<AgentDefinition, String> {
    parse_with(text, false, &WRITE_TOOLS)
}

/// A team role (`<team>/agents/*.md`): Nova's strict format, plus the web tools.
pub fn parse_role(text: &str) -> Result<AgentDefinition, String> {
    parse_with(text, false, &ROLE_TOOLS)
}

/// `claude`: a Claude Code definition. Extra frontmatter is ignored, model aliases map to
/// tiers, and tools Nova lacks are dropped.
fn parse_with(text: &str, claude: bool, available: &[&str]) -> Result<AgentDefinition, String> {
    let rest = text
        .strip_prefix("---")
        .ok_or("agent definition must start with --- frontmatter")?;
    let (front, body) = rest
        .split_once("\n---")
        .ok_or("agent definition frontmatter is not closed")?;
    #[derive(serde::Deserialize)]
    struct Front {
        name: String,
        description: String,
        #[serde(default)]
        tools: Option<String>,
        #[serde(default)]
        model: Option<String>,
    }
    if !claude {
        // Nova's own definitions stay strict so typos are reported.
        let keys: serde_yaml_ng::Mapping =
            serde_yaml_ng::from_str(front).map_err(|e| format!("invalid frontmatter: {e}"))?;
        if let Some(key) = keys
            .keys()
            .filter_map(|k| k.as_str())
            .find(|k| !matches!(*k, "name" | "description" | "tools" | "model"))
        {
            return Err(format!("invalid frontmatter: unknown field {key}"));
        }
    }
    let front: Front =
        serde_yaml_ng::from_str(front).map_err(|e| format!("invalid frontmatter: {e}"))?;
    if front.name.is_empty()
        || front.name.len() > 64
        || !front
            .name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("agent name must be 1-64 letters, digits, - or _".into());
    }
    if builtin(&front.name).is_some() {
        return Err(format!("{} is a built-in agent type", front.name));
    }
    let tools = match front.tools {
        None => owned(&READ_TOOLS),
        Some(list) => {
            let tools: Vec<String> = list
                .split(',')
                .map(|t| t.trim().to_owned())
                .filter(|t| !t.is_empty())
                .collect();
            let tools: Vec<String> = if claude {
                tools
                    .into_iter()
                    .filter(|t| available.contains(&t.as_str()))
                    .collect()
            } else {
                tools
            };
            if let Some(bad) = tools.iter().find(|t| !available.contains(&t.as_str())) {
                return Err(format!("unknown or unavailable tool {bad:?}"));
            }
            tools
        }
    };
    let model = front.model.as_deref().map(|m| match (claude, m) {
        (true, "haiku") => "fast",
        (true, "sonnet") => "main",
        (true, "opus") => "strong",
        (_, other) => other,
    });
    let tier = match model {
        None | Some("main") => TierChoice::Fixed(ModelTier::Main),
        Some("fast") => TierChoice::Fixed(ModelTier::Fast),
        Some("strong") => TierChoice::Fixed(ModelTier::Strong),
        Some("inherit") => TierChoice::Inherit,
        Some(other) => return Err(format!("unknown model tier {other:?}")),
    };
    let body = body.trim_start_matches(['-', '\r', '\n']).trim();
    if body.is_empty() || body.len() > 16 * 1024 {
        return Err("agent system prompt must be 1..=16 KiB".into());
    }
    let read_only = !tools
        .iter()
        .any(|t| matches!(t.as_str(), "Edit" | "MultiEdit" | "Write"));
    Ok(AgentDefinition {
        name: front.name,
        description: front.description.chars().take(500).collect(),
        tools,
        tier,
        system: body.into(),
        read_only,
    })
}

/// Custom definitions from `<root>/.nova/agents/*.md` (invalid files are skipped and
/// reported). Symlinks are ignored.
pub fn load_custom(root: &Path) -> (Vec<AgentDefinition>, Vec<String>) {
    let mut defs = Vec::new();
    let mut errors = Vec::new();
    load_dir(&root.join(".nova/agents"), false, &mut defs, &mut errors);
    if crate::claude_compat::enabled() {
        load_dir(&root.join(".claude/agents"), true, &mut defs, &mut errors);
    }
    (defs, errors)
}

fn load_dir(dir: &Path, claude: bool, defs: &mut Vec<AgentDefinition>, errors: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
        .collect();
    paths.sort();
    for path in paths
        .into_iter()
        .take(MAX_CUSTOM_AGENTS.saturating_sub(defs.len()))
    {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.len() > MAX_DEFINITION_BYTES {
            errors.push(format!("{name}: not a regular file of at most 32 KiB"));
            continue;
        }
        match std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|t| parse_with(&t, claude, &WRITE_TOOLS))
        {
            // A `.nova` definition silently takes precedence over a `.claude` one.
            Ok(def) if claude && defs.iter().any(|d: &AgentDefinition| d.name == def.name) => {}
            Ok(def) if defs.iter().any(|d: &AgentDefinition| d.name == def.name) => {
                errors.push(format!("{name}: duplicate agent name {}", def.name));
            }
            Ok(def) => defs.push(def),
            Err(e) => errors.push(format!("{name}: {e}")),
        }
    }
}

/// Poll every future to completion on the current task (no `Send` + `'static` spawn
/// needed), returning results in input order.
pub async fn join_all<F: std::future::Future + Unpin>(mut futures: Vec<F>) -> Vec<F::Output> {
    let mut done: Vec<Option<F::Output>> = futures.iter().map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (slot, future) in done.iter_mut().zip(futures.iter_mut()) {
            if slot.is_none() {
                match std::pin::Pin::new(future).poll(cx) {
                    std::task::Poll::Ready(output) => *slot = Some(output),
                    std::task::Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
    done.into_iter().flatten().collect()
}

/// Built-in type names, in the order they are listed.
pub const BUILTIN_TYPES: [&str; 4] = ["explore", "general", "debugger", "reviewer"];

/// Resolve a subagent type for a chat lead: as [`resolve`], except that `general` and
/// `debugger` may also search and read the web (docs, error messages, APIs).
pub fn resolve_for_chat(name: &str, custom: &[AgentDefinition]) -> Option<AgentDefinition> {
    let mut def = resolve(name, custom)?;
    if builtin(name).is_some() && matches!(name, "general" | "debugger") {
        def.tools
            .extend(["WebFetch".to_owned(), "WebSearch".to_owned()]);
    }
    Some(def)
}

/// The prompt section listing every type a chat lead can start, so it knows what it
/// can delegate to.
pub fn catalog(custom: &[AgentDefinition], max_parallel: usize) -> String {
    let mut lines = vec![
        "# Agents you can start with Task".to_owned(),
        format!(
            "Use these subagent_type values. Up to {max_parallel} run at once when you \
             put several Task calls in one response; more wait their turn."
        ),
    ];
    let defs = BUILTIN_TYPES
        .iter()
        .filter_map(|n| resolve_for_chat(n, custom))
        .chain(custom.iter().cloned());
    for def in defs {
        lines.push(format!(
            "- {}: {} ({}; tools: {})",
            def.name,
            def.description,
            if def.read_only {
                "read-only"
            } else {
                "can edit files"
            },
            def.tools.join(", ")
        ));
    }
    lines.join("\n")
}

/// Resolve a subagent type: built-ins first, then custom definitions.
pub fn resolve(name: &str, custom: &[AgentDefinition]) -> Option<AgentDefinition> {
    builtin(name).or_else(|| custom.iter().find(|d| d.name == name).cloned())
}

/// The tier a child runs on: its type's tier, or the parent's for `inherit`. A
/// child never runs above its parent's current tier.
pub fn child_tier(def: &AgentDefinition, parent: ModelTier) -> ModelTier {
    let tier = match def.tier {
        TierChoice::Fixed(tier) => tier,
        TierChoice::Inherit => parent,
    };
    let rank = |t: ModelTier| match t {
        ModelTier::Fast => 0,
        ModelTier::Main | ModelTier::Plan => 1,
        ModelTier::Strong => 2,
    };
    if rank(tier) > rank(parent) {
        parent
    } else {
        tier
    }
}

/// Broker grants for a child with the given model-facing tools.
pub fn broker_grants(tools: &[String], writes: bool, can_spawn: bool) -> Vec<String> {
    let mut grants: Vec<String> = ["task.describe", "model.turn", "model.compact"]
        .iter()
        .map(|t| (*t).to_owned())
        .collect();
    for tool in tools {
        let broker = match tool.as_str() {
            "Read" => "repo.read",
            "Glob" => "repo.glob",
            "Grep" => "repo.search",
            "Bash" => "cmd.run",
            "Edit" | "MultiEdit" | "Write" if writes => "repo.patch",
            "WebFetch" => "web.fetch",
            "WebSearch" => "web.search",
            _ => continue,
        };
        if !grants.iter().any(|g| g == broker) {
            grants.push(broker.into());
        }
    }
    if grants.iter().any(|g| g == "cmd.run") {
        grants.extend(["cmd.output".into(), "cmd.kill".into()]);
    }
    if can_spawn {
        grants.push("agent.spawn".into());
    }
    grants
}

/// The child's final assistant text, capped at [`MAX_RESULT_BYTES`].
pub fn final_text(transcript: &[harness_core::agent::AgentMessage]) -> String {
    let text = transcript
        .iter()
        .rev()
        .find(|m| m.role == harness_core::agent::Role::Assistant)
        .map(|m| {
            m.content
                .iter()
                .filter_map(|b| match b {
                    harness_core::agent::ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    if text.len() <= MAX_RESULT_BYTES {
        return text;
    }
    let mut end = MAX_RESULT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[subagent report truncated at 16 KB]", &text[..end])
}

/// Whether `argv` is a simple read-only inspection command (no shell, no writes).
/// Read-only subagents may run only these, plus exact acceptance argv.
pub fn is_read_only_command(argv: &[String]) -> bool {
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    let name = Path::new(program)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let has = |flags: &[&str]| {
        args.iter().any(|a| {
            flags
                .iter()
                .any(|f| a == f || a.starts_with(&format!("{f}=")))
        })
    };
    match name.as_str() {
        "ls" | "cat" | "head" | "tail" | "wc" | "pwd" | "which" | "file" | "stat" | "tree"
        | "grep" | "rg" | "du" => !has(&["-o", "--output", "--pre"]),
        "find" => !has(&[
            "-exec", "-execdir", "-ok", "-okdir", "-delete", "-fprint", "-fprintf", "-fls",
        ]),
        "git" => {
            matches!(
                args.first().map(String::as_str),
                Some("status" | "log" | "diff" | "show" | "blame" | "grep" | "ls-files")
            ) && !has(&["--output", "-o", "--ext-diff", "--textconv"])
        }
        _ => false,
    }
}
