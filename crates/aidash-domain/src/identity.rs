//! Who makes a request, as a trusted authentication adapter established it.
use crate::ids::IdentityId;
use crate::task::RunAuthority;

pub mod authority;
pub mod dashboard;
pub mod desktop;
pub mod mcp_clients;
pub mod time_zones;

/// This type has no deserializer: request bodies cannot establish authority.
///
/// It says who asks, never what they may do. A person's rights in a Workspace are read from their
/// current membership ([`Access`](crate::workspace::Access)) on every request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Principal {
	Person(IdentityId),
	/// A Run, at the execution generation its worker holds.
	Run(RunAuthority),
}
