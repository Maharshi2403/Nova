//! Bounded scheduling, supervised workers, tool permissions, verification and Git integration.

pub mod broker;
pub mod budget;
pub mod committer;
pub mod compaction;
pub mod context;
pub mod diff_gate;
pub mod engine;
pub mod feedback;
pub mod git;
pub mod hooks;
pub mod integration;
pub mod live;
pub mod locks;
pub mod orchestrator;
pub mod permissions;
pub mod planner;
pub mod pool;
pub mod priority;
pub mod project_memory;
pub mod provider_config;
pub mod readiness;
pub mod recovery;
pub mod review;
pub mod routing;
pub mod sandbox;
pub mod scheduler;
pub mod subagents;
pub mod supervisor;
pub mod todos;
pub mod vault;
pub mod verifier;
pub mod worker;
pub mod worktree;

pub mod catalog;
pub mod chat;
