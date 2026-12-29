//! The closed families of notices (#2199). A notice that must wait is stored as its family
//! value and rendered when it is delivered, so stored text never becomes a
//! [`Statement`](super::Statement) again.
// A new notice must be given its own text, never fall into another's.
#![deny(clippy::wildcard_enum_match_arm)]

mod host;
mod pod;
mod turn;

pub use host::{HostNotice, NoticeText, Said, Writer, render_quoted, render_texts};
pub use pod::PodNotice;

#[cfg(test)]
mod tests;
