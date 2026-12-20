//! Native collaboration adapters on caller-owned authorization transactions.
pub(crate) mod attachment_backfill;
pub(crate) mod conversations;

pub(crate) mod channels;
pub(crate) mod citations;
pub(crate) mod corrections;

pub mod mutations;

pub(crate) mod media;

pub(crate) mod conducted;
pub(crate) mod duties;
pub(crate) mod duty_events;
pub(crate) mod duty_scripts;
pub(crate) mod goals;
pub(crate) mod kanban;
pub(crate) mod lineage;
pub(crate) mod queue_limits;
pub(crate) mod reports;
pub(crate) mod scratch;
pub(crate) mod team_search;
pub(crate) mod topology;
pub(crate) mod topology_history;
pub(crate) mod topology_requests;
