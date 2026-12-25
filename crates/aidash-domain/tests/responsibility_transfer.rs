//! Layer 2 cross-boundary Stateright models for PR 3 (ADR 0226 §4):
//! - `Run × Activation` (single active worker authority, no dropped wakes, lease recovery, supersession)
//! - `Run × Card Writer` (out-of-order / duplicate / delayed requests, Settle vs Intervention fairness, handback)
//! - `Run × Journal × Conductor` (ADR 0226 §4 Properties 1, 2, 3 under silent humans)

mod run_x_activation;
mod run_x_card_writer;
mod run_x_journal_conductor;
