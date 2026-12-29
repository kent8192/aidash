//! The closed families of notices (#2199). A notice that must wait is stored as its family
//! value and rendered when it is delivered, so stored text never becomes a
//! [`Statement`](super::Statement) again.
// A new notice must be given its own text, never fall into another's.
#![deny(clippy::wildcard_enum_match_arm)]

mod capability;
mod completion;
mod conductor;
mod goal;
mod host;
mod pod;
mod queue;
mod team;

pub use capability::CapabilityNotice;
pub use completion::CompletionNotice;
pub use conductor::{ConductorNotice, ConductorReply, RequestAuthor};
pub use goal::GoalNotice;
pub use host::{
	DeferredExchange, HostNotice, NoticeText, Said, Writer, render_quoted, render_texts,
};
pub use pod::{PodNotice, RetryBase, SavedTree};
pub use queue::{
	BlockCause, BreakerResume, DeliveryUpdate, PilotCause, QueueNotice, ReconciledCall,
	UpdateStatus,
};
pub use team::{ExchangedFile, ReplyTool, TeamNotice};

#[cfg(test)]
mod tests;
