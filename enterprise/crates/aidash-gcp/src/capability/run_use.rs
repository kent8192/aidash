//! What a broker asks the server before each dispatch: whether the Run still holds its
//! lease and its Workspace may still use the credential, or whether the Tenant Configurator is
//! still at the answer that a call is for.
use aidash_capability::{RunSubject, TurnSubject};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Neither form has the fields of the other, so a reader knows them apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CredentialUse {
	Run(RunUse),
	Turn(TurnUse),
}

impl From<RunUse> for CredentialUse {
	fn from(asked: RunUse) -> Self {
		Self::Run(asked)
	}
}

impl From<TurnUse> for CredentialUse {
	fn from(asked: TurnUse) -> Self {
		Self::Turn(asked)
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunUse {
	pub run: RunSubject,
	pub credential: RunCredential,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnUse {
	pub turn: TurnSubject,
	/// The Tenant Connection whose provider key the answer spends.
	pub connection: Uuid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum RunCredential {
	/// A Tenant Connection, whose ID is also that of its provider key.
	Connection(Uuid),
	/// A Tenant secret, which a Run reaches only through a Connection.
	Secret(Uuid),
}
