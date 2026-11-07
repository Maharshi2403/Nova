//! Tier mapping and measured complexity floors; no model or provider I/O.
use crate::{
    domain::{Complexity, Risk},
    routing::RoutingPolicy,
};
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ModelTier {
    Fast,
    Main,
    Strong,
    Plan,
}
impl ModelTier {
    pub fn next(self) -> Option<Self> {
        match self {
            Self::Fast => Some(Self::Main),
            Self::Main | Self::Plan => Some(Self::Strong),
            Self::Strong => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Main => "main",
            Self::Strong => "strong",
            Self::Plan => "plan",
        }
    }
}
impl RoutingPolicy {
    pub fn model_for_tier(&self, tier: ModelTier) -> &str {
        match tier {
            ModelTier::Fast => &self.low_model,
            ModelTier::Main | ModelTier::Plan => &self.medium_model,
            ModelTier::Strong => &self.high_model,
        }
    }
}
#[derive(Debug, Clone, Copy)]
pub struct ComplexityEvidence<'a> {
    pub goal: &'a str,
    pub candidate_files: usize,
    pub total_lines: usize,
    pub directory_spread: usize,
    pub tests_present: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ComplexityAssessment {
    pub score: u32,
    pub complexity: Complexity,
    pub risk: Risk,
    pub ambiguous: bool,
    pub reason: String,
}
/// Deterministic measured lower bound. A classifier can only raise this assessment.
pub fn assess_complexity(evidence: ComplexityEvidence<'_>) -> ComplexityAssessment {
    let goal = evidence.goal.to_ascii_lowercase();
    let mut score = 0u32;
    score += match goal.len() {
        0..=240 => 0,
        241..=1000 => 1,
        _ => 2,
    };
    score += match evidence.candidate_files {
        0..=1 => 0,
        2..=4 => 1,
        5..=12 => 2,
        _ => 3,
    };
    score += match evidence.total_lines {
        0..=400 => 0,
        401..=2000 => 1,
        2001..=10000 => 2,
        _ => 3,
    };
    score += match evidence.directory_spread {
        0..=1 => 0,
        2..=3 => 1,
        _ => 2,
    };
    let keywords = ["migration", "concurrency", "security", "refactor"]
        .iter()
        .filter(|word| goal.contains(**word))
        .count() as u32;
    score += keywords.min(3);
    if evidence.candidate_files > 0 && !evidence.tests_present {
        score += 1;
    }
    let complexity = if score <= 1 {
        Complexity::Low
    } else if score >= 6 {
        Complexity::High
    } else {
        Complexity::Medium
    };
    let risk = if goal.contains("security")
        || goal.contains("credential")
        || goal.contains("permission")
        || goal.contains("migration")
    {
        Risk::High
    } else if evidence.candidate_files > 4 || goal.contains("concurrency") {
        Risk::Medium
    } else {
        Risk::Low
    };
    ComplexityAssessment {
        score,
        complexity,
        risk,
        ambiguous: (2..=5).contains(&score),
        reason: format!(
            "heuristic score {score}: {} files, {} lines, {} directories, {} complexity keywords",
            evidence.candidate_files, evidence.total_lines, evidence.directory_spread, keywords
        ),
    }
}
fn complexity_rank(value: Complexity) -> u8 {
    match value {
        Complexity::Low => 0,
        Complexity::Medium => 1,
        Complexity::High => 2,
    }
}
fn risk_rank(value: Risk) -> u8 {
    match value {
        Risk::Low => 0,
        Risk::Medium => 1,
        Risk::High => 2,
    }
}
pub fn raise_assessment(
    mut assessment: ComplexityAssessment,
    complexity: Complexity,
    risk: Risk,
) -> ComplexityAssessment {
    if complexity_rank(complexity) > complexity_rank(assessment.complexity) {
        assessment.complexity = complexity;
    }
    if risk_rank(risk) > risk_rank(assessment.risk) {
        assessment.risk = risk;
    }
    assessment
}
/// Role defaults from HANDOVER_V3 §4. Coder/main routing matches [`crate::routing::route`]
/// exactly, so measured evidence changes a model only by raising complexity or risk.
pub fn tier_for_role(role: &str, complexity: Complexity, risk: Risk, fix_rounds: u32) -> ModelTier {
    if matches!(role, "explore" | "compaction" | "classifier" | "title") {
        return ModelTier::Fast;
    }
    if role == "debugger" && fix_rounds >= 2 {
        return ModelTier::Strong;
    }
    match (complexity, risk) {
        (_, Risk::High) | (Complexity::High, _) => ModelTier::Strong,
        (Complexity::Low, Risk::Low) => ModelTier::Fast,
        _ => ModelTier::Main,
    }
}

/// Explainable record of one model choice, emitted as a `model.routed` event.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RoutingDecision {
    pub role: String,
    pub tier: ModelTier,
    pub model: String,
    pub reason: String,
    pub score: u32,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
enum EscalationReason {
    FailedChecks,
    ToolErrors,
    Truncation,
    Compaction,
}
impl EscalationReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::FailedChecks => "two_failed_fix_rounds",
            Self::ToolErrors => "repeated_tool_errors",
            Self::Truncation => "truncation_loop",
            Self::Compaction => "context_compaction",
        }
    }
}
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct EscalationSignals {
    tool_errors: u32,
    failed_checks: u32,
    truncated_turns: u32,
    pending: Option<EscalationReason>,
}
impl EscalationSignals {
    pub fn observe_tool(&mut self, failed: bool, acceptance_check: bool) {
        if failed {
            self.tool_errors = self.tool_errors.saturating_add(1);
        } else {
            self.tool_errors = 0;
        }
        if acceptance_check {
            if failed {
                self.failed_checks = self.failed_checks.saturating_add(1);
            } else {
                self.failed_checks = 0;
            }
        }
        if self.failed_checks >= 2 {
            self.pending = Some(EscalationReason::FailedChecks);
        } else if self.tool_errors >= 3 {
            self.pending = Some(EscalationReason::ToolErrors);
        }
    }
    pub fn observe_truncation(&mut self, truncated: bool) {
        if truncated {
            self.truncated_turns = self.truncated_turns.saturating_add(1);
        } else {
            self.truncated_turns = 0;
        }
        if self.truncated_turns >= 2 {
            self.pending = Some(EscalationReason::Truncation);
        }
    }
    pub fn observe_compaction(&mut self) {
        self.pending = Some(EscalationReason::Compaction);
    }
    pub fn reason(&self) -> Option<&'static str> {
        self.pending.map(EscalationReason::as_str)
    }
    pub fn applied(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn policy() -> RoutingPolicy {
        RoutingPolicy {
            low_model: "cheap".into(),
            medium_model: "main".into(),
            high_model: "strong".into(),
        }
    }
    #[test]
    fn legacy_low_medium_high_maps_to_tiers() {
        let p = policy();
        assert_eq!(p.model_for_tier(ModelTier::Fast), "cheap");
        assert_eq!(p.model_for_tier(ModelTier::Main), "main");
        assert_eq!(p.model_for_tier(ModelTier::Strong), "strong");
        let p: RoutingPolicy = serde_json::from_value(
            serde_json::json!({"fast":"cheap", "main":"main", "strong":"strong"}),
        )
        .unwrap();
        assert_eq!(p.model_for_tier(ModelTier::Fast), "cheap");
        assert_eq!(serde_json::to_value(p).unwrap()["low_model"], "cheap");
    }
    #[test]
    fn heuristic_scores_large_crosscutting_goal_high() {
        let a = assess_complexity(ComplexityEvidence {
            goal: "Refactor security and concurrency with a migration",
            candidate_files: 20,
            total_lines: 12000,
            directory_spread: 5,
            tests_present: true,
        });
        assert_eq!(a.complexity, Complexity::High);
        assert_eq!(a.risk, Risk::High);
        assert!(!a.ambiguous);
    }
    #[test]
    fn classifier_called_only_when_ambiguous() {
        let evidence = |files| ComplexityEvidence {
            goal: "Update helpers",
            candidate_files: files,
            total_lines: 700,
            directory_spread: 2,
            tests_present: true,
        };
        assert!(assess_complexity(evidence(3)).ambiguous);
        assert!(
            !assess_complexity(ComplexityEvidence {
                goal: "Rename a label",
                candidate_files: 1,
                total_lines: 20,
                directory_spread: 1,
                tests_present: true
            })
            .ambiguous
        );
    }
    #[test]
    fn plan_cannot_lower_complexity() {
        let a = assess_complexity(ComplexityEvidence {
            goal: "Security migration across modules",
            candidate_files: 20,
            total_lines: 12000,
            directory_spread: 5,
            tests_present: true,
        });
        let a = raise_assessment(a, Complexity::Low, Risk::Low);
        assert_eq!(a.complexity, Complexity::High);
        assert_eq!(a.risk, Risk::High);
    }
    #[test]
    fn explore_subagent_uses_fast_tier() {
        assert_eq!(
            tier_for_role("explore", Complexity::High, Risk::High, 0),
            ModelTier::Fast
        );
        assert_eq!(
            tier_for_role("reviewer", Complexity::Low, Risk::High, 0),
            ModelTier::Strong
        );
        assert_eq!(
            tier_for_role("debugger", Complexity::Low, Risk::Low, 2),
            ModelTier::Strong
        );
    }

    #[test]
    fn coder_tiers_match_legacy_route() {
        use crate::registry::ModelRegistry;
        let registry: ModelRegistry = serde_json::from_value(serde_json::json!({"models":[
            {"id":"cheap","provider":"mock","model_id":"cheap","context_window":100000,"max_output_tokens":8192,"structured_output":true,"supported_tools":["repo.patch"],"input_usd_per_million_tokens":0.0,"output_usd_per_million_tokens":0.0,"available":true,"privacy":"private"},
            {"id":"main","provider":"mock","model_id":"main","context_window":100000,"max_output_tokens":8192,"structured_output":true,"supported_tools":["repo.patch"],"input_usd_per_million_tokens":0.0,"output_usd_per_million_tokens":0.0,"available":true,"privacy":"private"},
            {"id":"strong","provider":"mock","model_id":"strong","context_window":100000,"max_output_tokens":8192,"structured_output":true,"supported_tools":["repo.patch"],"input_usd_per_million_tokens":0.0,"output_usd_per_million_tokens":0.0,"available":true,"privacy":"private"}
        ]})).unwrap();
        let p = policy();
        for complexity in [Complexity::Low, Complexity::Medium, Complexity::High] {
            for risk in [Risk::Low, Risk::Medium, Risk::High] {
                let legacy = crate::routing::route(&registry, &p, complexity, risk).unwrap();
                let tier = tier_for_role("coder", complexity, risk, 0);
                assert_eq!(
                    p.model_for_tier(tier),
                    legacy.model_id,
                    "{complexity:?}/{risk:?}"
                );
            }
        }
    }
    #[test]
    fn escalates_after_two_failed_fix_rounds() {
        let mut state = EscalationSignals::default();
        state.observe_tool(true, true);
        assert_eq!(state.reason(), None);
        state.observe_tool(false, false); // An intervening edit doesn't erase failed checks.
        state.observe_tool(true, true);
        assert_eq!(state.reason(), Some("two_failed_fix_rounds"));
        state.applied();
        assert_eq!(state.reason(), None);
        assert_eq!(ModelTier::Strong.next(), None);
    }

    #[test]
    fn escalation_signals_survive_serialization() {
        let mut state = EscalationSignals::default();
        for _ in 0..3 {
            state.observe_tool(true, false);
        }
        let mut restored: EscalationSignals =
            serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
        assert_eq!(restored.reason(), Some("repeated_tool_errors"));
        restored.applied();
        restored.observe_truncation(true);
        restored.observe_truncation(true);
        assert_eq!(restored.reason(), Some("truncation_loop"));
        restored.applied();
        restored.observe_compaction();
        assert_eq!(restored.reason(), Some("context_compaction"));
    }
}
