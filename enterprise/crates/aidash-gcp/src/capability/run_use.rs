//! What a broker asks the server before each dispatch: whether the Run still holds its
//! lease, and whether its Workspace may still use the credential.
use aidash_capability::RunSubject;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunUse {
	pub run: RunSubject,
	pub credential: RunCredential,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum RunCredential {
	/// A Tenant Connection, whose ID is also that of its provider key.
	Connection(Uuid),
	/// A Tenant secret, which a Run reaches only through a Connection.
	Secret(Uuid),
}
