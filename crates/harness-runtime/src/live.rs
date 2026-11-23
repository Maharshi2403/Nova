//! Rust owns routing, per-call grants and credentials. Coder processes never get API keys.
/// Largest prompt a coder may send per model call (~64k tokens). Bounded by the 8 MiB
/// protocol frame, which carries the prompt JSON-escaped.
pub const MAX_CONTEXT_BYTES: usize = 256 * 1024;
/// Per model call, matching Claude Code's 10-minute API timeout; long responses need it.
pub const MODEL_CALL_TIMEOUT_SECONDS: f64 = 600.0;
/// Largest serialized `model.turn` provider request (system + tools + transcript). Stays
/// below the 8 MiB frame cap; agents must compact before reaching it.
pub const MAX_TRANSCRIPT_BYTES: usize = 6 * 1024 * 1024;
/// Conservative bytes-per-token used only for the context-window fit check.
const BYTES_PER_TOKEN_ESTIMATE: usize = 3;

use crate::worker::{Worker, WorkerSpec};
use harness_core::{
    agent::{
        AgentMessage, ProviderTurnRequest, ProviderTurnResult, Role, ToolSpec, TurnRequest,
        TurnResult, validate_assistant_turn, validate_system, validate_tools, validate_transcript,
    },
    domain::{Task, UseCase},
    messages::{PriceSource, ToolRequest, ToolResponse, Usage},
    protocol::{Envelope, MessageKind, ProtocolVersion},
    registry::{ModelDefinition, ModelRegistry},
    routing::RoutingPolicy,
    routing_tiers::{
        ComplexityAssessment, EscalationSignals, ModelTier, RoutingDecision, raise_assessment,
        tier_for_role,
    },
};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, time::Duration};

/// Price of one provider-run web search (Anthropic: $10 per 1,000).
pub const NATIVE_SEARCH_USD: f64 = 0.01;
/// Searches one turn may run (`max_uses` on the server tool).
pub const NATIVE_SEARCH_MAX_USES: u32 = 5;
/// The schema marker of the native web search tool spec (F-04a).
pub const NATIVE_SEARCH_MARKER: &str = "x-nova-native";

/// Whether the offered tools include the provider's own web search.
pub fn native_search_offered(tools: &[harness_core::agent::ToolSpec]) -> bool {
    tools
        .iter()
        .any(|t| t.input_schema.get(NATIVE_SEARCH_MARKER).is_some())
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LiveConfig {
    #[serde(default)]
    pub providers: std::collections::BTreeMap<String, crate::provider_config::ProviderKind>,
    #[serde(default)]
    pub roles: std::collections::BTreeMap<UseCase, RoutingPolicy>,
    pub registry: ModelRegistry,
    pub routing: RoutingPolicy,
    pub run_cap_microdollars: u64,
    pub daily_cap_microdollars: u64,
}

impl LiveConfig {
    pub fn policy(&self, task: &Task) -> &RoutingPolicy {
        self.roles.get(&task.spec.use_case).unwrap_or(&self.routing)
    }

    pub fn select(&self, task: &Task) -> Result<ModelDefinition, String> {
        self.route_task(task, None).map(|(model, _)| model)
    }

    /// Route a coder from the planner's ratings, raised (never lowered) by measured
    /// evidence, onto the policy's fast/main/strong tiers.
    pub fn route_task(
        &self,
        task: &Task,
        measured: Option<&ComplexityAssessment>,
    ) -> Result<(ModelDefinition, RoutingDecision), String> {
        self.registry.validate().map_err(|e| e.to_string())?;
        let (complexity, risk, score, reason) = match measured {
            Some(assessment) => {
                let raised =
                    raise_assessment(assessment.clone(), task.spec.complexity, task.spec.risk);
                (
                    raised.complexity,
                    raised.risk,
                    assessment.score,
                    format!(
                        "planner {:?}/{:?}, measured {:?}/{:?} ({})",
                        task.spec.complexity,
                        task.spec.risk,
                        assessment.complexity,
                        assessment.risk,
                        assessment.reason
                    ),
                )
            }
            None => (
                task.spec.complexity,
                task.spec.risk,
                0,
                format!("planner {:?}/{:?}", task.spec.complexity, task.spec.risk),
            ),
        };
        let tier = tier_for_role("coder", complexity, risk, 0);
        let model = self
            .registry
            .require(
                self.policy(task).model_for_tier(tier),
                Some("repo.patch"),
                true,
            )
            .map_err(|e| e.to_string())?;
        if (!matches!(model.provider.as_str(), "openai" | "anthropic")
            && !self.providers.contains_key(&model.provider))
            || model.context_window < 8192
            || self.run_cap_microdollars == 0
            || self.daily_cap_microdollars == 0
            || task.spec.limits.cost_cap_usd <= 0.0
        {
            return Err("invalid live model capabilities or zero budget".into());
        }
        let decision = RoutingDecision {
            role: "coder".into(),
            tier,
            model: model.id.clone(),
            reason: format!("{complexity:?}/{risk:?} -> {}: {reason}", tier.as_str()),
            score,
        };
        Ok((model.clone(), decision))
    }
}

/// Mid-conversation escalation state. Rust decides; the worker
/// only observes the model that answers.
struct Routing {
    policy: RoutingPolicy,
    registry: ModelRegistry,
    tier: ModelTier,
    signals: EscalationSignals,
    score: u32,
}

pub struct LiveBroker {
    pub model: ModelDefinition,
    task_cap: f64,
    authorized_cost: f64,
    remaining_output: u64,
    total_output_cap: u64,
    calls: u32,
    max_calls: u32,
    /// Output cap, input byte bound and the worst-case cost reserved for the call.
    grant: Option<(u32, usize, f64)>,
    python: PathBuf,
    api_key: String,
    profile: crate::provider_config::ProviderProfile,
    run: String,
    task: String,
    attempt: u32,
    /// Agent conversation owned by Rust (CC-02). Workers only append.
    transcript: Vec<AgentMessage>,
    system: Option<String>,
    tools: Option<Vec<ToolSpec>>,
    transcript_store: Option<harness_store::Store>,
    transcript_loaded: bool,
    /// The model named in the worker's assignment; escalation may answer with another.
    assigned: ModelDefinition,
    routing: Option<Routing>,
    route_events: Vec<RoutingDecision>,
    /// Subagent identity (CC-13): id suffix, type and parent agent id.
    identity: Option<(String, String, String)>,
    /// Conversation this agent continues from (CC-15b): the approved plan's transcript.
    seed: Option<Vec<AgentMessage>>,
    /// Receives reply text as it streams (interactive sessions only).
    delta_sink: Option<DeltaSink>,
}
impl LiveBroker {
    pub fn new(model: ModelDefinition, task: &Task, python: PathBuf, api_key: String) -> Self {
        harness_core::redaction::register_secret(&api_key);
        let (kind, base_url, variable) = if model.provider == "anthropic" {
            (
                crate::provider_config::ProviderKind::Anthropic,
                "https://api.anthropic.com/v1",
                "ANTHROPIC_API_KEY",
            )
        } else {
            (
                crate::provider_config::ProviderKind::Openai,
                "https://api.openai.com/v1",
                "OPENAI_API_KEY",
            )
        };
        Self {
            model: model.clone(),
            task_cap: task.spec.limits.cost_cap_usd,
            authorized_cost: 0.0,
            remaining_output: u64::from(task.spec.limits.max_output_tokens),
            total_output_cap: u64::from(task.spec.limits.max_output_tokens),
            // Up to three retried attempts per model turn; the supervisor bounds turns.
            max_calls: task.spec.limits.max_tool_calls.saturating_mul(3),
            calls: 0,
            grant: None,
            python,
            profile: crate::provider_config::ProviderProfile {
                id: model.provider.clone(),
                kind,
                base_url: base_url.into(),
                credential: crate::provider_config::CredentialRef::Environment {
                    variable: variable.into(),
                },
            },
            api_key,
            run: task.run_id.to_string(),
            task: task.id().to_string(),
            attempt: task.attempt,
            transcript: Vec::new(),
            system: None,
            tools: None,
            transcript_store: None,
            transcript_loaded: false,
            assigned: model,
            routing: None,
            route_events: Vec::new(),
            identity: None,
            seed: None,
            delta_sink: None,
        }
    }
    pub fn with_profile(mut self, profile: crate::provider_config::ProviderProfile) -> Self {
        self.profile = profile;
        self
    }
    /// Enable tier escalation for this agent, starting from the routed decision.
    pub fn with_routing(
        mut self,
        policy: RoutingPolicy,
        registry: ModelRegistry,
        decision: &RoutingDecision,
    ) -> Self {
        self.routing = Some(Routing {
            policy,
            registry,
            tier: decision.tier,
            signals: EscalationSignals::default(),
            score: decision.score,
        });
        self.route_events.push(decision.clone());
        self
    }

    /// Record a brokered tool outcome observed by the authority (never worker-reported).
    pub fn observe_tool(&mut self, failed: bool, acceptance_check: bool) {
        if let Some(routing) = &mut self.routing {
            routing.signals.observe_tool(failed, acceptance_check);
        }
    }

    /// Routing decisions made since the last call, for the `model.routed` audit.
    pub fn take_route_events(&mut self) -> Vec<RoutingDecision> {
        std::mem::take(&mut self.route_events)
    }

    /// Before a turn: if failure signals are pending, move to the next tier. The switch
    /// keeps the transcript and stays within the current provider's credentials. A
    /// stronger tier that the remaining task budget cannot afford stops the task.
    fn escalate_if_signalled(&mut self, input_bytes: usize, max_output: u32) -> Result<(), String> {
        let Some(routing) = &mut self.routing else {
            return Ok(());
        };
        let Some(reason) = routing.signals.reason() else {
            return Ok(());
        };
        routing.signals.applied();
        let Some(next) = routing.tier.next() else {
            return Ok(()); // Already at the strongest tier.
        };
        let candidate = routing
            .registry
            .require(
                routing.policy.model_for_tier(next),
                Some("repo.patch"),
                true,
            )
            .ok()
            .filter(|m| m.provider == self.model.provider && m.context_window >= 8192)
            .cloned();
        let Some(model) = candidate else {
            self.route_events.push(RoutingDecision {
                role: "coder".into(),
                tier: routing.tier,
                model: self.model.id.clone(),
                reason: format!(
                    "escalation_skipped: {reason}; {} tier has no usable model for provider {}",
                    next.as_str(),
                    self.model.provider
                ),
                score: routing.score,
            });
            return Ok(());
        };
        let output = max_output.min(model.max_output_tokens);
        let estimate = (input_bytes as f64 * model.input_reservation_price()
            + f64::from(output) * model.output_usd_per_million_tokens)
            / 1_000_000.0;
        if !estimate.is_finite() || self.authorized_cost + estimate > self.task_cap {
            return Err(format!(
                "escalation to the {} tier ({reason}) is unaffordable: next turn needs up to \
                 ${estimate:.4}, ${:.4} of the task cap remains",
                next.as_str(),
                (self.task_cap - self.authorized_cost).max(0.0)
            ));
        }
        routing.tier = next;
        self.route_events.push(RoutingDecision {
            role: "coder".into(),
            tier: next,
            model: model.id.clone(),
            reason: format!("escalated: {reason}"),
            score: routing.score,
        });
        self.model = model;
        Ok(())
    }

    /// Enable crash-safe transcript/prefix and conservative usage restoration for this
    /// attempt. Identity is derived by Rust, never supplied by the worker.
    pub fn with_transcript_store(mut self, store: harness_store::Store) -> Self {
        self.transcript_store = Some(store);
        self
    }

    /// Mark this broker as a subagent: `suffix` distinguishes its transcript from the
    /// parent's; `agent_type` and `parent` are recorded with the agent.
    pub fn with_identity(mut self, suffix: String, agent_type: String, parent: String) -> Self {
        self.identity = Some((suffix, agent_type, parent));
        self
    }

    /// Rust-derived agent id (task attempt, plus the subagent suffix for children).
    pub fn agent_id(&self) -> String {
        let base = format!(
            "{}:{}:{}:{}:{}",
            self.run.len(),
            self.run,
            self.task.len(),
            self.task,
            self.attempt
        );
        match &self.identity {
            Some((suffix, _, _)) => format!("{base}/{suffix}"),
            None => base,
        }
    }

    /// The tier currently answering this agent.
    pub fn tier(&self) -> ModelTier {
        self.routing.as_ref().map_or(ModelTier::Main, |r| r.tier)
    }

    /// The routing policy and registry, for routing children (CC-13).
    pub fn routing_policy(&self) -> Option<(&RoutingPolicy, &ModelRegistry)> {
        self.routing.as_ref().map(|r| (&r.policy, &r.registry))
    }

    /// Remaining spend and output allowance of this agent.
    pub fn remaining(&self) -> (f64, u64) {
        (
            (self.task_cap - self.authorized_cost).max(0.0),
            self.remaining_output,
        )
    }

    /// Measured spend and output used so far.
    pub fn spent(&self) -> (f64, u64) {
        (
            self.authorized_cost,
            self.total_output_cap.saturating_sub(self.remaining_output),
        )
    }

    /// Reserve spend and output for children before they run; never exceeds the cap.
    pub fn reserve_for_children(&mut self, usd: f64, output: u64) -> Result<(), String> {
        if !usd.is_finite() || usd < 0.0 || self.authorized_cost + usd > self.task_cap {
            return Err("task spend cap exhausted".into());
        }
        if output > self.remaining_output {
            return Err("output token budget exhausted".into());
        }
        self.authorized_cost += usd;
        self.remaining_output -= output;
        Ok(())
    }

    /// Settle a children reservation to what they actually used (capped by it).
    pub fn settle_children(&mut self, reserved: (f64, u64), used: (f64, u64)) {
        let usd = used.0.clamp(0.0, reserved.0);
        self.authorized_cost = (self.authorized_cost - reserved.0 + usd).max(0.0);
        self.remaining_output += reserved.1.saturating_sub(used.1.min(reserved.1));
    }

    async fn restore_transcript(&mut self) -> Result<(), harness_store::StoreError> {
        if self.transcript_loaded {
            return Ok(());
        }
        if let Some(store) = &self.transcript_store {
            let id = self.agent_id();
            store
                .ensure_agent(&harness_store::agents::AgentRecord {
                    id: &id,
                    run_id: &self.run,
                    task_id: Some(&self.task),
                    parent_id: self.identity.as_ref().map(|(_, _, p)| p.as_str()),
                    agent_type: self
                        .identity
                        .as_ref()
                        .map_or("coder", |(_, t, _)| t.as_str()),
                    // Children are fresh per spawn; the task agent keeps a stable record
                    // so a restored attempt matches even if re-measurement routes anew.
                    tier: match (&self.identity, &self.routing) {
                        (Some(_), Some(r)) => r.tier.as_str(),
                        _ => "main",
                    },
                    model: &self.model.model_id,
                })
                .await?;
            let snapshot = store.load_agent(&id).await?;
            self.transcript = snapshot.messages;
            if let Some(prefix) = snapshot.prefix {
                self.system = Some(prefix.system);
                self.tools = Some(prefix.tools);
            }
            self.calls = snapshot.calls;
            self.authorized_cost = snapshot.reserved_usd;
            self.remaining_output = self.total_output_cap.saturating_sub(snapshot.output_tokens);
            if self.transcript.is_empty()
                && let Some(seed) = &self.seed
            {
                store.append_blocks(&id, 0, seed).await?;
                self.transcript = seed.clone();
            }
        } else if self.transcript.is_empty()
            && let Some(seed) = &self.seed
        {
            self.transcript = seed.clone();
        }
        self.transcript_loaded = true;
        Ok(())
    }
    async fn release_failed_output(
        &mut self,
        reserved: f64,
        output_cap: u32,
    ) -> Result<(), harness_store::StoreError> {
        // A handled failure returned no assistant output to the worker. Preserve the
        // entire unknown dollar spend, but permit the bounded transient retry to use
        // its output allowance. A crash before this settlement stays conservative.
        if let Some(store) = &self.transcript_store {
            store
                .settle_agent_call(&self.agent_id(), reserved, None, output_cap, Some(0))
                .await?;
        }
        self.remaining_output = self.remaining_output.saturating_add(u64::from(output_cap));
        Ok(())
    }
    pub fn context_cap(&self) -> usize {
        (self
            .model
            .context_window
            .saturating_sub(self.model.max_output_tokens)
            .saturating_sub(4096) as usize)
            .clamp(1024, MAX_CONTEXT_BYTES)
    }
    pub fn runtime_context(&self) -> serde_json::Value {
        serde_json::json!({"transcript_seq": self.transcript.len().max(self.seed.as_ref().map_or(0, Vec::len)), "continued_from_plan": self.seed.is_some(), "max_output_tokens": self.model.max_output_tokens, "context_window": self.model.context_window, "context_byte_cap":self.context_cap(), "input_usd_per_million_tokens":self.model.input_usd_per_million_tokens, "cached_input_usd_per_million_tokens": self.model.cached_input_usd_per_million_tokens, "cache_write_usd_per_million_tokens": self.model.cache_write_usd_per_million_tokens, "output_usd_per_million_tokens":self.model.output_usd_per_million_tokens})
    }
    pub fn authorize(&mut self, request: &ToolRequest) -> ToolResponse {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            model_id: String,
            max_output_tokens: u32,
            input_byte_bound: usize,
            retry_attempt: u32,
        }
        let Ok(args) =
            serde_json::from_value::<Args>(serde_json::Value::Object(request.arguments.clone()))
        else {
            return denied("invalid model grant");
        };
        if self.grant.is_some()
            || self.calls >= self.max_calls
            || args.model_id != self.model.model_id
            || !(1..=3).contains(&args.retry_attempt)
            || args.max_output_tokens == 0
            || args.max_output_tokens > self.model.max_output_tokens
            || u64::from(args.max_output_tokens) > self.remaining_output
            || args.input_byte_bound > self.context_cap() + 4096
            || (args.input_byte_bound as u64 + u64::from(args.max_output_tokens))
                > u64::from(self.model.context_window)
        {
            return denied("model grant exceeds policy");
        }
        let cost = (args.input_byte_bound as f64 * self.model.input_reservation_price()
            + f64::from(args.max_output_tokens) * self.model.output_usd_per_million_tokens)
            / 1_000_000.0;
        if !cost.is_finite() || self.authorized_cost + cost > self.task_cap {
            return denied("task spend cap exhausted");
        }
        self.authorized_cost += cost;
        self.calls += 1;
        self.grant = Some((args.max_output_tokens, args.input_byte_bound, cost));
        ToolResponse {
            ok: true,
            result: Some(serde_json::json!({"authorized":true})),
            error: None,
        }
    }
    pub async fn complete(&mut self, request: &ToolRequest) -> (ToolResponse, Option<Usage>) {
        let Some((output_cap, input_bound, reserved)) = self.grant.take() else {
            return (denied("no authorized model grant"), None);
        };
        let args = &request.arguments;
        let input_size = serde_json::to_vec(&args.get("messages"))
            .map_or(usize::MAX, |v| v.len())
            .saturating_add(serde_json::to_vec(&args.get("schema")).map_or(usize::MAX, |v| v.len()))
            .saturating_add(256);
        if args.get("model_id").and_then(|v| v.as_str()) != Some(self.model.model_id.as_str())
            || args.get("max_output_tokens").and_then(|v| v.as_u64()) != Some(u64::from(output_cap))
            || input_size > input_bound
        {
            self.authorized_cost -= reserved;
            return (denied("model request differs from its grant"), None);
        }
        let timeout = args
            .get("timeout_seconds")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        if !timeout.is_finite() || timeout <= 0.0 || timeout > MODEL_CALL_TIMEOUT_SECONDS {
            self.authorized_cost -= reserved;
            return (denied("invalid provider timeout"), None);
        }
        // Only this adapter subprocess gets credentials; cwd is never a repository.
        let outcome = invoke(
            self.adapter_spec(),
            request,
            &self.run,
            &self.task,
            self.attempt,
            Duration::from_secs_f64(timeout + 5.0),
        )
        .await;
        let unknown = Usage {
            provider: self.model.provider.clone(),
            model_id: self.model.model_id.clone(),
            input_tokens: None,
            output_tokens: None,
            cached_input_tokens: None,
            cost_usd: None,
            price_source: PriceSource::Unknown,
        };
        let response = match outcome {
            Ok(v) => v,
            Err(reason) => {
                return (
                    ToolResponse {
                        ok: false,
                        result: None,
                        error: Some(format!("transient_provider: {reason}")),
                    },
                    Some(unknown),
                );
            }
        };
        // A truncated call still spent tokens: validate and charge its measurements like a
        // success, then forward the failure so the coder can retry with a smaller response.
        let truncated = !response.ok
            && response
                .error
                .as_deref()
                .is_some_and(|e| e.starts_with("truncated_provider:"));
        if !response.ok && !truncated {
            return (response, Some(unknown));
        }
        let Some(result) = response.result.as_ref() else {
            return (denied("missing provider result"), Some(unknown));
        };
        let input = result["usage"]["input_tokens"].as_u64();
        let output = result["usage"]["output_tokens"].as_u64();
        let cached = result["usage"]["cached_input_tokens"].as_u64();
        let created = result["usage"]["cache_creation_input_tokens"].as_u64();
        if result["provider"].as_str() != Some(self.model.provider.as_str())
            || result["model_id"].as_str() != Some(self.model.model_id.as_str())
            || input.is_some_and(|n| n > input_bound as u64)
            || output.is_some_and(|n| n > u64::from(output_cap))
            || [
                "input_tokens",
                "output_tokens",
                "cached_input_tokens",
                "cache_creation_input_tokens",
            ]
            .iter()
            .any(|field| {
                let value = &result["usage"][field];
                !value.is_null() && value.as_u64().is_none()
            })
            || cached
                .unwrap_or(0)
                .checked_add(created.unwrap_or(0))
                .is_none_or(|total| input.is_some_and(|input| total > input))
        {
            return (denied("invalid provider measurements"), Some(unknown));
        }
        self.remaining_output = output.map_or(0, |n| self.remaining_output.saturating_sub(n));
        let cost = input.zip(output).and_then(|(input, output)| {
            self.model
                .estimate_cost(input, output, cached.unwrap_or(0), created.unwrap_or(0))
        });
        // Settle the worst-case reservation to the measured cost so a few large grants do not
        // exhaust the task; unknown cost keeps the full reservation.
        if let Some(actual) = cost.filter(|c| c.is_finite() && *c >= 0.0) {
            self.authorized_cost = (self.authorized_cost - reserved + actual).max(0.0);
        }
        let response = if truncated {
            // Worker protocol: a failed response carries only its error.
            ToolResponse {
                result: None,
                ..response
            }
        } else {
            response
        };
        (
            response,
            Some(Usage {
                cost_usd: cost,
                input_tokens: input,
                output_tokens: output,
                cached_input_tokens: cached,
                price_source: if cost.is_some() {
                    PriceSource::RegistryEstimate
                } else {
                    PriceSource::Unknown
                },
                ..unknown
            }),
        )
    }

    fn adapter_spec(&self) -> WorkerSpec {
        let mut spec = WorkerSpec::python_worker(&self.python);
        spec.args = ["-I", "-m", "harness_ai", "provider"]
            .map(Into::into)
            .to_vec();
        spec.env = self.profile.adapter_env(&self.api_key);
        if self.profile.kind == crate::provider_config::ProviderKind::Anthropic
            && self.model.cached_input_usd_per_million_tokens.is_some()
            && self.model.cache_write_usd_per_million_tokens.is_some()
        {
            spec.env
                .push(("NOVA_PROVIDER_CACHE_ENABLED".into(), "1".into()));
        }
        if self.delta_sink.is_some() {
            spec.env.push(("NOVA_STREAM_DELTAS".into(), "1".into()));
        }
        spec
    }

    /// Stream reply text to `sink` during model turns (`None` turns it off).
    pub fn set_delta_sink(&mut self, sink: Option<DeltaSink>) {
        self.delta_sink = sink;
    }

    /// Continue an existing conversation (CC-15b). The seed must be a valid transcript
    /// ending with an assistant message; the worker starts at `seq = seed.len()`.
    pub fn with_seed(mut self, seed: Vec<AgentMessage>) -> Self {
        if !seed.is_empty()
            && seed.last().map(|m| m.role) == Some(Role::Assistant)
            && validate_transcript(&seed).is_ok()
        {
            self.seed = Some(seed);
        }
        self
    }

    /// After an interrupted turn (CC-16), close the transcript so the next user message
    /// keeps roles alternating: unanswered tool calls get "not run" results, and a short
    /// assistant note ends the turn.
    pub fn repair_interrupted(&mut self) {
        use harness_core::agent::ContentBlock;
        let Some(last) = self.transcript.last() else {
            return;
        };
        if last.role == Role::Assistant {
            let calls: Vec<String> = last
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .collect();
            if calls.is_empty() {
                return;
            }
            self.transcript.push(AgentMessage {
                role: Role::User,
                content: calls
                    .into_iter()
                    .map(|id| ContentBlock::ToolResult {
                        tool_use_id: id,
                        content: "[interrupted by the user: not run]".into(),
                        is_error: true,
                    })
                    .collect(),
            });
        }
        self.transcript.push(AgentMessage {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "[interrupted by the user]".into(),
            }],
        });
    }

    /// The offered tool list, once the first turn pinned it.
    pub fn tool_specs(&self) -> Option<Vec<ToolSpec>> {
        self.tools.clone()
    }

    /// The pinned system prompt, once the first turn set it.
    pub fn system_prompt(&self) -> Option<String> {
        self.system.clone()
    }

    /// The Rust-owned agent transcript (read-only view).
    pub fn transcript(&self) -> &[AgentMessage] {
        &self.transcript
    }

    fn unknown_usage(&self) -> Usage {
        Usage {
            provider: self.model.provider.clone(),
            model_id: self.model.model_id.clone(),
            input_tokens: None,
            output_tokens: None,
            cached_input_tokens: None,
            cost_usd: None,
            price_source: PriceSource::Unknown,
        }
    }

    /// One native tool-use turn (CC-02/CC-04). Appends the worker's user message to the
    /// Rust-owned transcript (idempotently, keyed by `expect_seq`), reserves worst-case
    /// spend, calls the adapter, validates the assistant turn, settles to measured cost
    /// and appends the assistant message.
    pub async fn turn(&mut self, request: &ToolRequest) -> (ToolResponse, Option<Usage>) {
        let Ok(req) = serde_json::from_value::<TurnRequest>(serde_json::Value::Object(
            request.arguments.clone(),
        )) else {
            return (denied("invalid model turn"), None);
        };
        if let Err(error) = self.restore_transcript().await {
            return (
                denied(&format!(
                    "could not restore agent transcript: {}",
                    harness_core::redaction::redact(&error.to_string())
                )),
                None,
            );
        }
        let req = match harness_store::agents::sanitize(&req) {
            Ok(request) => request,
            Err(_) => return (denied("invalid redacted turn"), None),
        };
        // The prefix is pinned on the first turn so it stays cacheable and cannot be
        // swapped mid-conversation (e.g. to offer tools that were not authorized).
        match (&self.system, &req.system) {
            (None, Some(system)) => {
                if let Err(e) = validate_system(system) {
                    return (denied(&e.to_string()), None);
                }
            }
            (None, None) => return (denied("first turn must include the system prompt"), None),
            (Some(current), Some(system)) if current != system => {
                return (denied("system prompt cannot change mid-conversation"), None);
            }
            _ => {}
        }
        match (&self.tools, &req.tools) {
            (None, Some(tools)) => {
                if let Err(e) = validate_tools(tools) {
                    return (denied(&e.to_string()), None);
                }
            }
            (None, None) => return (denied("first turn must include the tool list"), None),
            (Some(current), Some(tools)) if current != tools => {
                return (denied("tool list cannot change mid-conversation"), None);
            }
            _ => {}
        }
        let current = self.transcript.len();
        let expected = req.expect_seq as usize;
        let candidate: Vec<AgentMessage> = if current == expected {
            self.transcript.iter().chain(&req.append).cloned().collect()
        } else if current == expected + req.append.len()
            && self.transcript[expected..] == req.append[..]
        {
            // Retried request whose append was already recorded.
            self.transcript.clone()
        } else {
            return (denied("transcript out of sync"), None);
        };
        // A provider that paused its own turn (pause_turn after native web search) is
        // resumed with nothing appended; its next content joins the same assistant message.
        let continuation = req.append.is_empty()
            && candidate.last().is_some_and(|m| {
                m.role == Role::Assistant
                    && m.content
                        .iter()
                        .any(|b| matches!(b, harness_core::agent::ContentBlock::ServerTool { .. }))
            });
        if candidate.last().map(|m| m.role) != Some(Role::User) && !continuation {
            return (denied("a turn must end with a user message"), None);
        }
        if continuation && self.transcript_store.is_some() {
            return (
                denied("paused provider turns cannot continue in stored transcripts"),
                None,
            );
        }
        if let Err(e) = validate_transcript(&candidate) {
            return (denied(&format!("invalid transcript: {e}")), None);
        }
        let system = self
            .system
            .clone()
            .or(req.system.clone())
            .unwrap_or_default();
        let tools = self.tools.clone().or(req.tools.clone()).unwrap_or_default();
        // The worker always names its assigned model; Rust may answer with an escalated
        // one without the worker choosing or raising its tier.
        if req.model_id != self.assigned.model_id && req.model_id != self.model.model_id {
            return (denied("model grant exceeds policy"), None);
        }
        if req.max_output_tokens == 0 || req.max_output_tokens > self.assigned.max_output_tokens {
            return (denied("model grant exceeds policy"), None);
        }
        let estimate_bytes =
            serde_json::to_vec(&(&system, &tools, &candidate)).map_or(usize::MAX, |v| v.len());
        if let Err(reason) = self.escalate_if_signalled(estimate_bytes, req.max_output_tokens) {
            return (denied(&format!("blocked: {reason}")), None);
        }
        // Clamp to what remains: children (CC-13) and compaction spend output the worker
        // does not see, so its own estimate may be high.
        let max_output = req
            .max_output_tokens
            .min(self.model.max_output_tokens)
            .min(u32::try_from(self.remaining_output).unwrap_or(u32::MAX));
        if max_output == 0 {
            return (denied("output token budget exhausted"), None);
        }
        let provider_request = ProviderTurnRequest {
            model_id: self.model.model_id.clone(),
            system: system.clone(),
            tools: tools.clone(),
            messages: candidate.clone(),
            max_output_tokens: max_output,
            timeout_seconds: req.timeout_seconds,
        };
        let Ok(arguments) = serde_json::to_value(&provider_request) else {
            return (denied("invalid model turn"), None);
        };
        let input_bytes = serde_json::to_vec(&arguments).map_or(usize::MAX, |v| v.len());
        if input_bytes > MAX_TRANSCRIPT_BYTES {
            return (
                denied("transcript too large; compact the conversation"),
                None,
            );
        }
        if self.calls >= self.max_calls
            || !(1..=3).contains(&req.retry_attempt)
            || u64::from(max_output) > self.remaining_output
            || (input_bytes / BYTES_PER_TOKEN_ESTIMATE) as u64 + u64::from(max_output)
                > u64::from(self.model.context_window)
        {
            return (denied("model grant exceeds policy"), None);
        }
        if !req.timeout_seconds.is_finite()
            || req.timeout_seconds <= 0.0
            || req.timeout_seconds > MODEL_CALL_TIMEOUT_SECONDS
        {
            return (denied("invalid provider timeout"), None);
        }
        // Worst case: every byte is a token at the highest input rate, plus every
        // provider-run search the turn may make.
        let reserved = (input_bytes as f64 * self.model.input_reservation_price()
            + f64::from(max_output) * self.model.output_usd_per_million_tokens)
            / 1_000_000.0
            + if native_search_offered(&tools) {
                f64::from(NATIVE_SEARCH_MAX_USES) * NATIVE_SEARCH_USD
            } else {
                0.0
            };
        if !reserved.is_finite() || self.authorized_cost + reserved > self.task_cap {
            return (denied("task spend cap exhausted"), None);
        }
        if let Some(store) = &self.transcript_store {
            let id = self.agent_id();
            let prefix = harness_store::agents::AgentPrefix {
                system: system.clone(),
                tools: tools.clone(),
            };
            let delta = &candidate[self.transcript.len()..];
            if store.pin_agent_prefix(&id, &prefix).await.is_err()
                || store
                    .append_blocks(&id, self.transcript.len(), delta)
                    .await
                    .is_err()
                || store
                    .reserve_agent_call(&id, reserved, max_output)
                    .await
                    .is_err()
            {
                // A partial append is durable; reload before a retry rather than using a
                // stale cache. No provider dispatch occurred on this failure path.
                self.transcript_loaded = false;
                return (denied("could not persist agent turn"), None);
            }
        }
        self.transcript = candidate;
        if self.system.is_none() {
            self.system = Some(system);
            self.tools = Some(tools.clone());
        }
        self.authorized_cost += reserved;
        self.calls += 1;
        self.remaining_output = self.remaining_output.saturating_sub(u64::from(max_output));

        let call = ToolRequest {
            tool: "model.turn".into(),
            arguments: arguments.as_object().cloned().unwrap_or_default(),
        };
        let outcome = invoke_with_progress(
            self.adapter_spec(),
            &call,
            &self.run,
            &self.task,
            self.attempt,
            Duration::from_secs_f64(req.timeout_seconds + 5.0),
            self.delta_sink.as_ref(),
        )
        .await;
        let unknown = self.unknown_usage();
        let response = match outcome {
            Ok(v) => v,
            Err(reason) => {
                return (
                    ToolResponse {
                        ok: false,
                        result: None,
                        error: Some(format!("transient_provider: {reason}")),
                    },
                    Some(unknown),
                );
            }
        };
        if !response.ok {
            if self
                .release_failed_output(reserved, max_output)
                .await
                .is_err()
            {
                return (
                    denied("could not settle failed provider turn"),
                    Some(unknown),
                );
            }
            return (response, Some(unknown));
        }
        let Some(result) = response
            .result
            .and_then(|v| serde_json::from_value::<ProviderTurnResult>(v).ok())
        else {
            return (denied("invalid provider turn"), Some(unknown));
        };
        let result = match harness_store::agents::sanitize(&result) {
            Ok(result) => result,
            Err(_) => return (denied("invalid redacted provider turn"), Some(unknown)),
        };
        let usage = &result.usage;
        let (input, output) = (usage.input_tokens, usage.output_tokens);
        let (cached, created) = (usage.cached_input_tokens, usage.cache_creation_input_tokens);
        if result.provider != self.model.provider
            || result.model_id != self.model.model_id
            // Providers add a small tool-use preamble on top of our serialized bytes.
            || input.is_some_and(|n| n > input_bytes as u64 + 8192)
            || output.is_some_and(|n| n > u64::from(max_output))
            || cached
                .unwrap_or(0)
                .checked_add(created.unwrap_or(0))
                .is_none_or(|total| input.is_some_and(|input| total > input))
        {
            return (denied("invalid provider measurements"), Some(unknown));
        }
        if let Err(e) = validate_assistant_turn(&result.content, result.stop_reason, &tools) {
            return (
                denied(&format!("invalid provider turn: {e}")),
                Some(unknown),
            );
        }
        if continuation
            && self.transcript.last().map_or(0, |m| m.content.len()) + result.content.len()
                > harness_core::agent::MAX_BLOCKS_PER_MESSAGE
        {
            return (denied("paused provider turn grew too long"), Some(unknown));
        }
        if let Some(routing) = &mut self.routing {
            routing.signals.observe_truncation(
                result.stop_reason == harness_core::agent::StopReason::MaxTokens,
            );
        }
        if let Some(output) = output {
            self.remaining_output += u64::from(max_output).saturating_sub(output);
        }
        let searches = result.usage.server_tool_requests.unwrap_or(0);
        let cost = input.zip(output).and_then(|(input, output)| {
            self.model
                .estimate_cost(input, output, cached.unwrap_or(0), created.unwrap_or(0))
                .map(|c| c + searches as f64 * NATIVE_SEARCH_USD)
        });
        if let Some(store) = &self.transcript_store {
            let id = self.agent_id();
            let assistant = AgentMessage {
                role: Role::Assistant,
                content: result.content.clone(),
            };
            if store
                .append_blocks(&id, self.transcript.len(), &[assistant])
                .await
                .is_err()
                || store
                    .settle_agent_call(&id, reserved, cost, max_output, output)
                    .await
                    .is_err()
            {
                self.transcript_loaded = false;
                return (denied("could not persist provider turn"), Some(unknown));
            }
        }
        if let Some(actual) = cost.filter(|c| c.is_finite() && *c >= 0.0) {
            self.authorized_cost = (self.authorized_cost - reserved + actual).max(0.0);
        }
        match self.transcript.last_mut() {
            Some(last) if continuation => {
                last.content.extend(result.content.iter().cloned());
            }
            _ => self.transcript.push(AgentMessage {
                role: Role::Assistant,
                content: result.content.clone(),
            }),
        }
        let turn = TurnResult {
            content: result.content,
            stop_reason: result.stop_reason,
            usage: result.usage.clone(),
            seq: u32::try_from(self.transcript.len()).unwrap_or(u32::MAX),
        };
        (
            ToolResponse {
                ok: true,
                result: serde_json::to_value(turn).ok(),
                error: None,
            },
            Some(Usage {
                cost_usd: cost,
                input_tokens: input,
                output_tokens: output,
                cached_input_tokens: cached,
                price_source: if cost.is_some() {
                    PriceSource::RegistryEstimate
                } else {
                    PriceSource::Unknown
                },
                ..unknown
            }),
        )
    }

    /// Compact the Rust-owned transcript (CC-08): summarise everything before the last
    /// [`crate::compaction::KEEP_TURNS`] assistant turns with the fast tier (same
    /// provider), keep the task message verbatim, append deterministic facts, and
    /// persist the compaction. The summary call is budgeted like any model turn.
    pub async fn compact(&mut self, request: &ToolRequest) -> (ToolResponse, Option<Usage>) {
        use crate::compaction;
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            #[serde(default)]
            focus: Option<String>,
            #[serde(default)]
            timeout_seconds: Option<f64>,
        }
        let Ok(args) =
            serde_json::from_value::<Args>(serde_json::Value::Object(request.arguments.clone()))
        else {
            return (denied("invalid compaction request"), None);
        };
        if let Err(error) = self.restore_transcript().await {
            return (
                denied(&format!(
                    "could not restore agent transcript: {}",
                    harness_core::redaction::redact(&error.to_string())
                )),
                None,
            );
        }
        if self.transcript.last().map(|m| m.role) != Some(Role::Assistant) {
            return (denied("compaction runs only between turns"), None);
        }
        let Some(split) = compaction::split_point(&self.transcript) else {
            return (denied("nothing to compact yet"), None);
        };
        let history = &self.transcript[..split];
        let facts = compaction::facts(history);
        let mut prompt = format!(
            "Summarise this conversation history.\n\n<history>\n{}\n</history>",
            compaction::render_history(history)
        );
        if let Some(focus) = args.focus.as_deref().filter(|f| !f.trim().is_empty()) {
            prompt.push_str(&format!(
                "\n\nFocus the summary on: {}",
                focus.chars().take(1000).collect::<String>()
            ));
        }
        let model = self
            .routing
            .as_ref()
            .and_then(|r| {
                r.registry
                    .require(r.policy.model_for_tier(ModelTier::Fast), None, true)
                    .ok()
                    .filter(|m| m.provider == self.model.provider)
                    .cloned()
            })
            .unwrap_or_else(|| self.model.clone());
        let max_output = compaction::SUMMARY_OUTPUT_TOKENS.min(model.max_output_tokens);
        let timeout = args
            .timeout_seconds
            .unwrap_or(300.0)
            .min(MODEL_CALL_TIMEOUT_SECONDS);
        if !timeout.is_finite() || timeout <= 0.0 {
            return (denied("invalid provider timeout"), None);
        }
        let provider_request = ProviderTurnRequest {
            model_id: model.model_id.clone(),
            system: compaction::SYSTEM.into(),
            tools: Vec::new(),
            messages: vec![AgentMessage {
                role: Role::User,
                content: vec![harness_core::agent::ContentBlock::Text { text: prompt }],
            }],
            max_output_tokens: max_output,
            timeout_seconds: timeout,
        };
        let provider_request = match harness_store::agents::sanitize(&provider_request) {
            Ok(r) => r,
            Err(_) => return (denied("invalid redacted compaction"), None),
        };
        let Ok(arguments) = serde_json::to_value(&provider_request) else {
            return (denied("invalid compaction request"), None);
        };
        let input_bytes = serde_json::to_vec(&arguments).map_or(usize::MAX, |v| v.len());
        if self.calls >= self.max_calls
            || u64::from(max_output) > self.remaining_output
            || (input_bytes / BYTES_PER_TOKEN_ESTIMATE) as u64 + u64::from(max_output)
                > u64::from(model.context_window)
        {
            return (denied("model grant exceeds policy"), None);
        }
        let reserved = (input_bytes as f64 * model.input_reservation_price()
            + f64::from(max_output) * model.output_usd_per_million_tokens)
            / 1_000_000.0;
        if !reserved.is_finite() || self.authorized_cost + reserved > self.task_cap {
            return (denied("task spend cap exhausted"), None);
        }
        let id = self.agent_id();
        if let Some(store) = &self.transcript_store
            && store
                .reserve_agent_call(&id, reserved, max_output)
                .await
                .is_err()
        {
            return (denied("could not persist compaction call"), None);
        }
        self.authorized_cost += reserved;
        self.calls += 1;
        self.remaining_output = self.remaining_output.saturating_sub(u64::from(max_output));
        let unknown = Usage {
            provider: model.provider.clone(),
            model_id: model.model_id.clone(),
            input_tokens: None,
            output_tokens: None,
            cached_input_tokens: None,
            cost_usd: None,
            price_source: PriceSource::Unknown,
        };
        let call = ToolRequest {
            tool: "model.turn".into(),
            arguments: arguments.as_object().cloned().unwrap_or_default(),
        };
        let outcome = invoke(
            self.adapter_spec(),
            &call,
            &self.run,
            &self.task,
            self.attempt,
            Duration::from_secs_f64(timeout + 5.0),
        )
        .await;
        let response = match outcome {
            Ok(response) if response.ok => response,
            Ok(response) => {
                let _ = self.release_failed_output(reserved, max_output).await;
                return (response, Some(unknown));
            }
            Err(reason) => {
                let _ = self.release_failed_output(reserved, max_output).await;
                return (
                    ToolResponse {
                        ok: false,
                        result: None,
                        error: Some(format!("transient_provider: {reason}")),
                    },
                    Some(unknown),
                );
            }
        };
        let Some(result) = response
            .result
            .and_then(|v| serde_json::from_value::<ProviderTurnResult>(v).ok())
            .and_then(|r| harness_store::agents::sanitize(&r).ok())
        else {
            return (denied("invalid provider turn"), Some(unknown));
        };
        let usage = &result.usage;
        let (input, output) = (usage.input_tokens, usage.output_tokens);
        let (cached, created) = (usage.cached_input_tokens, usage.cache_creation_input_tokens);
        if result.provider != model.provider
            || result.model_id != model.model_id
            || input.is_some_and(|n| n > input_bytes as u64 + 8192)
            || output.is_some_and(|n| n > u64::from(max_output))
        {
            return (denied("invalid provider measurements"), Some(unknown));
        }
        if let Some(output) = output {
            self.remaining_output += u64::from(max_output).saturating_sub(output);
        }
        let cost = input.zip(output).and_then(|(input, output)| {
            model.estimate_cost(input, output, cached.unwrap_or(0), created.unwrap_or(0))
        });
        if let Some(store) = &self.transcript_store
            && store
                .settle_agent_call(&id, reserved, cost, max_output, output)
                .await
                .is_err()
        {
            return (denied("could not settle compaction call"), Some(unknown));
        }
        if let Some(actual) = cost.filter(|c| c.is_finite() && *c >= 0.0) {
            self.authorized_cost = (self.authorized_cost - reserved + actual).max(0.0);
        }
        let usage = Usage {
            cost_usd: cost,
            input_tokens: input,
            output_tokens: output,
            cached_input_tokens: cached,
            price_source: if cost.is_some() {
                PriceSource::RegistryEstimate
            } else {
                PriceSource::Unknown
            },
            ..unknown
        };
        let summary: String = result
            .content
            .iter()
            .filter_map(|b| match b {
                harness_core::agent::ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if summary.trim().is_empty() {
            return (denied("compaction produced an empty summary"), Some(usage));
        }
        let mut anchors = vec![&self.transcript[0]];
        // A conversation continued from a plan keeps the coder's task message too.
        if let Some(seed) = &self.seed
            && seed.len() < split
            && self.transcript.get(..seed.len()) == Some(seed.as_slice())
            && self.transcript[seed.len()].role == Role::User
        {
            anchors.push(&self.transcript[seed.len()]);
        }
        let replacement = compaction::summary_message(&anchors, &summary, &facts);
        let keep_last = self.transcript.len() - split;
        let mut compacted = vec![replacement.clone()];
        compacted.extend_from_slice(&self.transcript[split..]);
        if let Err(e) = validate_transcript(&compacted) {
            return (
                denied(&format!("invalid compacted transcript: {e}")),
                Some(usage),
            );
        }
        if let Some(store) = &self.transcript_store
            && store
                .compact_transcript(&id, keep_last, std::slice::from_ref(&replacement))
                .await
                .is_err()
        {
            self.transcript_loaded = false;
            return (denied("could not persist compaction"), Some(usage));
        }
        self.transcript = compacted;
        if let Some(routing) = &mut self.routing {
            routing.signals.observe_compaction();
        }
        (
            ToolResponse {
                ok: true,
                result: Some(serde_json::json!({
                    "seq": self.transcript.len(),
                    "compacted_messages": split,
                    "summary_model": model.id,
                    "summary_bytes": summary.len(),
                })),
                error: None,
            },
            Some(usage),
        )
    }
}
fn denied(message: &str) -> ToolResponse {
    ToolResponse {
        ok: false,
        result: None,
        error: Some(message.into()),
    }
}
pub(crate) async fn invoke(
    spec: WorkerSpec,
    request: &ToolRequest,
    run: &str,
    task: &str,
    attempt: u32,
    timeout: Duration,
) -> Result<ToolResponse, String> {
    invoke_with_progress(spec, request, run, task, attempt, timeout, None).await
}

/// Live reply text from a streaming adapter (CC-16), called once per delta.
pub type DeltaSink = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

/// [`invoke`] that relays the adapter's correlated `progress` frames (text deltas) to
/// `on_progress` until the response arrives. The timeout bounds the whole call.
pub(crate) async fn invoke_with_progress(
    spec: WorkerSpec,
    request: &ToolRequest,
    run: &str,
    task: &str,
    attempt: u32,
    timeout: Duration,
    on_progress: Option<&DeltaSink>,
) -> Result<ToolResponse, String> {
    let mut worker = Worker::spawn(&spec).map_err(|_| "provider spawn failed")?;
    let result = async {
        worker
            .handshake(Duration::from_secs(10))
            .await
            .map_err(|_| "provider handshake failed")?;
        let id = uuid::Uuid::new_v4();
        let envelope = Envelope {
            protocol_version: ProtocolVersion::V1_0,
            kind: MessageKind::ToolRequest,
            message_id: id,
            correlation_id: None,
            run_id: Some(run.into()),
            task_id: Some(task.into()),
            attempt: Some(attempt),
            timestamp: time::OffsetDateTime::now_utc()
                .format(&time::format_description::well_known::Rfc3339)
                .expect("timestamp"),
            payload: serde_json::to_value(request)
                .unwrap()
                .as_object()
                .unwrap()
                .clone(),
        };
        worker
            .send(&envelope)
            .await
            .map_err(|_| "provider send failed")?;
        let deadline = tokio::time::Instant::now() + timeout;
        let frame = loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let frame = worker
                .recv(left)
                .await
                .map_err(|_| "provider timeout")?
                .ok_or("provider closed")?;
            if frame.kind != MessageKind::Progress {
                break frame;
            }
            if frame.correlation_id != Some(id.to_string()) {
                return Err("provider response correlation mismatch");
            }
            if let (Some(sink), Some(delta)) = (
                on_progress,
                frame.payload.get("message").and_then(|m| m.as_str()),
            ) {
                sink(&harness_core::redaction::redact(delta));
            }
        };
        if frame.kind != MessageKind::ToolResponse
            || frame.correlation_id != Some(id.to_string())
            || frame.run_id != envelope.run_id
            || frame.task_id != envelope.task_id
            || frame.attempt != Some(attempt)
        {
            return Err("provider response correlation mismatch");
        }
        serde_json::from_value(frame.payload.into()).map_err(|_| "provider response invalid")
    }
    .await;
    worker.shutdown(Duration::from_millis(500)).await;
    result.map_err(str::to_owned)
}

#[cfg(test)]
mod streaming_tests {
    use super::*;

    /// A scripted adapter: handshake, two text deltas as progress frames, then the response.
    const ADAPTER: &str = "\
import sys
from harness_ai.framing import read_frame, write_frame
from harness_ai.handshake import build_ack
from harness_ai.assignment import ToolResponse, _envelope
i, o = sys.stdin.buffer, sys.stdout.buffer
write_frame(o, build_ack(read_frame(i)))
r = read_frame(i)
for d in ['Hel', 'lo sk-proj-abcdefghijklmnopqrstuvwx1234']:
    write_frame(o, _envelope(r, 'progress', {'message': d}, r.message_id))
write_frame(o, _envelope(r, 'tool_response', ToolResponse(ok=True, result={'done': True}).model_dump(), r.message_id))
";

    #[tokio::test(flavor = "multi_thread")]
    async fn progress_frames_stream_to_the_sink_before_the_response() {
        let python = std::path::absolute(crate::engine::default_python(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../intelligence/.venv"),
        ))
        .unwrap();
        let mut spec = WorkerSpec::python_worker(python);
        spec.args = vec!["-I".into(), "-c".into(), ADAPTER.into()];
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        let sink: DeltaSink =
            std::sync::Arc::new(move |d: &str| log.lock().unwrap().push(d.into()));
        let request = ToolRequest {
            tool: "model.turn".into(),
            arguments: serde_json::Map::new(),
        };
        let response = invoke_with_progress(
            spec,
            &request,
            "r",
            "t",
            1,
            Duration::from_secs(20),
            Some(&sink),
        )
        .await
        .unwrap();
        assert!(response.ok);
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0], "Hel");
        assert!(
            seen[1].starts_with("lo ") && !seen[1].contains("sk-proj-abc"),
            "deltas are redacted: {seen:?}"
        );
    }
}
