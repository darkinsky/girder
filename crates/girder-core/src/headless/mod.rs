//! One-shot headless profile: command line, NDJSON projection, and the run loop.
//!
//! Upstream `packages/bundle/headless`. The module does not embed Cordis. Startup flags, the
//! `--json` projection, and the adoption rules are ordinary Rust, and the profile patch that mounts
//! them lives in [`crate::boot::bundle`].

pub mod json_stream;
pub mod runner;
pub mod startup;

pub use json_stream::{
    AssistantBlock, AttemptChunk, JsonProjection, MAX_EVENT_BYTES, MAX_STRING_BYTES, ProjectEvent,
    StepUsage, TurnReason, bound_json_line, error_event_line, project_json_run,
};
pub use runner::{
    AdoptionEvent, AdoptionHeader, AdoptionIssue, AdoptionLog, HeadlessServices, LiveClaim,
    LiveTable, ReasoningFrame, RunEffect, RunReport, ScriptedTurn, SettleLook, assert_adoptable,
    current_preset, gate_headless, load_adoption_log, looks_until_settled, observation_settled,
    render_reasoning, run_headless,
};
pub use startup::{
    APPROVAL_POLICIES, HeadlessParse, HeadlessStartup, headless_help, json_requested,
    parse_headless,
};
