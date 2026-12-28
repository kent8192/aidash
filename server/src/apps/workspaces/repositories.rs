//! Native collaboration adapters on caller-owned authorization transactions.
pub(crate) mod attachment_backfill;
pub(crate) mod attachment_bytes;
pub(crate) mod conversations;

pub(crate) mod card_work;
pub(crate) mod channels;
pub(crate) mod citations;
pub mod corrections;

pub mod mutations;

pub(crate) mod media;

pub(crate) mod conducted;
pub(crate) mod duties;
pub(crate) mod duty_events;
pub(crate) mod duty_scripts;
pub(crate) mod duty_seats;
pub(crate) mod fold_policy;
pub(crate) mod goals;
pub(crate) mod kanban;
pub mod lineage;
pub(crate) mod outcome;
pub(crate) mod queue_limits;
pub(crate) mod reports;
pub(crate) mod scratch;
pub(crate) mod team_search;
pub(crate) mod topology;
pub(crate) mod topology_history;
pub(crate) mod topology_requests;
