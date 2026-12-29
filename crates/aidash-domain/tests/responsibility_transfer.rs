//! Layer 2 cross-boundary Stateright models for PR 3 (ADR 0226 §4):
//! - `Run × Activation` (single active worker authority, no dropped wakes, lease recovery, supersession)
//! - `Run × Card Writer` (out-of-order / duplicate / delayed requests, Settle vs Intervention fairness, handback)
//! - `Run × Journal × Conductor` (ADR 0226 §4 Properties 1, 2, 3 under silent humans)

#[path = "responsibility_transfer/run_x_activation.rs"]
mod run_x_activation;
#[path = "responsibility_transfer/run_x_card_writer.rs"]
mod run_x_card_writer;
#[path = "responsibility_transfer/run_x_journal_conductor.rs"]
mod run_x_journal_conductor;
