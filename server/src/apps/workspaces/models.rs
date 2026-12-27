//! Persistent records owned by the collaboration app.
mod catalog;
pub(crate) mod child_flags;
mod inspection;
mod mutations;

pub(crate) mod channel_attachments;
pub use channel_attachments::ChannelAttachment;
mod channel_message_context;
pub use channel_message_context::ChannelMessageContext;
mod conversations;
pub use conversations::Conversation;
mod messages;
pub use messages::Message;
pub(crate) use messages::{MessageThread, NewMessage, Publisher};
mod message_file_versions;
pub use message_file_versions::MessageFileVersion;
mod lineage;
pub use lineage::DeliverableLineageEvent;
mod task_dependencies;
mod task_plan_revisions;
pub use task_dependencies::TaskDependency;
mod tasks;
pub use tasks::Task;
mod threads;
pub use threads::Thread;

pub mod states;

mod scratch_space_heartbeats;
pub use scratch_space_heartbeats::ScratchSpaceHeartbeat;
mod scratch_spaces;
pub use scratch_spaces::{ScratchSpace, ScratchSpaceMember, ScratchSpaceSettings};

mod duties;
pub(crate) mod duty_plan_waits;
pub(crate) mod duty_seats;
pub use duties::{
	DutyBookingRecord, DutyDelayedEventRecord, DutyEventRecord, DutyRecord, DutyScriptRunRecord,
	DutyScriptVersionRecord, DutyTickRecord, DutyTriggerRecord,
};
