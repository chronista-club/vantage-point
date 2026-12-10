//! Native GPUI Agent Chat subsystem (Wave 2-A):
//! - [`model`]: pure Rust conversation state machine folding `ConversationEvent`s,
//!   interactive requests, subagent/plan/activity projections, image base64 encoding,
//!   and `+` pane choice resolution.
//! - [`markdown`]: pure Rust GFM Markdown block parser + GPUI renderer backed by
//!   `Entity<CreoSelectableText>` and one-click code block copy.
//! - [`view`]: full GPUI Agent Chat UI (engine bar, plan widget, timeline, interactive cards,
//!   subagent dock, Codex queue, multi-line `CreoTextarea` composer, image attachment, voice).

pub mod markdown;
pub mod model;
pub mod view;
