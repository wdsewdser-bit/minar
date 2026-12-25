//! The integration tests of this crate in one program: a program per file links the whole crate again each time.

use harness_runtime::{actor, StepDispatch, TurnInputControl};

// What `fake.rs` finds in its own crate as `crate::…` comes from the import above.
#[path = "../../src/fake.rs"]
mod fake;

mod actor_hot;
mod agy_capacity;
mod auto_tier;
mod behavior_gate;
mod cache_guard;
mod cache_keepalive;
mod cache_keepalive_model;
mod capability_downgrades;
mod consult;
mod early_stop;
mod fork_prompt;
mod handoff;
mod handoff_context_sample;
mod handoff_retention;
mod interrupted_turns;
mod manual_squash;
mod model_managed_window;
mod notes;
mod prefetch_agent_windows;
mod prefetch_contract;
mod prefetch_locate;
mod prefix_cache;
mod queue_and_steer;
mod rationale_wording;
mod replay;
mod request_bytes;
mod revert;
mod revert_recovery;
mod rewind_squash_cost;
mod safety;
mod slump_guard;
mod squash;
mod support;
mod tier_overrides;
mod tool_batches;
mod tool_images;
mod tool_loop;
mod turn_end;
mod turn_window;
mod window_size;
