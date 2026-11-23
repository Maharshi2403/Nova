//! CC-15b: the planning conversation becomes a clean continuation seed.
use harness_core::agent::{AgentMessage, ContentBlock, Role};
use harness_runtime::planner::continuation_seed;
use serde_json::json;

fn text(role: Role, text: &str) -> AgentMessage {
    AgentMessage {
        role,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

#[test]
fn continuation_seed_turns_exit_plan_mode_into_text() {
    let exit = AgentMessage {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Text {
                text: "Here is my plan.".into(),
            },
            ContentBlock::ToolUse {
                thought_signature: None,
                id: "x".into(),
                name: "ExitPlanMode".into(),
                input: json!({"plan":"## Plan\nDo it."})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
            ContentBlock::ToolUse {
                thought_signature: None,
                id: "y".into(),
                name: "Read".into(),
                input: json!({"file_path":"a"}).as_object().unwrap().clone(),
            },
        ],
    };
    let seed = continuation_seed(&[text(Role::User, "goal"), exit]).unwrap();
    assert_eq!(seed.len(), 2);
    let ContentBlock::Text { text: plan } = &seed[1].content[1] else {
        panic!()
    };
    assert!(plan.ends_with("## Plan\nDo it."));
    assert!(
        matches!(&seed[1].content[2], ContentBlock::Text { text } if text.contains("Read call not run"))
    );
    assert!(
        seed[1]
            .content
            .iter()
            .all(|b| !matches!(b, ContentBlock::ToolUse { .. }))
    );
    // A planning transcript that does not end with the assistant is not a seed.
    assert!(continuation_seed(&[text(Role::User, "goal")]).is_none());
    assert!(continuation_seed(&[]).is_none());
}
