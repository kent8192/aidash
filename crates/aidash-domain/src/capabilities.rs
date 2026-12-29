//! What an Agent may do with files, programs and Skills, and the rules of the tools that
//! do it.
use crate::registry::SkillFile;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub mod errors;
pub mod extraction;
/// Why a file or Execution Pod tool call did not succeed, as closed types (#2199).
pub mod faults;
pub mod files;
pub mod operations;
pub mod outbound;
pub mod patch;
pub mod python;
pub mod skills;

/// The groups of built-in tools an Agent definition turns on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CoreCapabilities {
	pub outbound: bool,
	pub files: bool,
	pub shell: bool,
	pub python: bool,
	pub patch: bool,
	pub skills: bool,
}

impl CoreCapabilities {
	pub fn enabled(&self) -> bool {
		self.files || self.shell || self.python || self.patch || self.skills || self.outbound
	}

	/// Whether the definition turned on the group the built-in tool `name` belongs to. A tool
	/// that belongs to none, or that does not exist, is not something a group permits.
	pub fn permits(&self, name: &str) -> bool {
		crate::tool::builtin_contract(name)
			.and_then(|contract| contract.core)
			.is_some_and(|permission| permission.permitted(self))
	}
}

/// A Skill package as one immutable value: its instructions, its files and their digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SkillAttachment {
	pub skill_id: Uuid,
	pub origin: String,
	pub digest: String,
	pub instructions: String,
	pub files: Vec<SkillFile>,
}

/// Canonical SHA-256 identity. Parsing rejects alternate encodings and paths.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Digest([u8; 32]);

impl Digest {
	pub fn from_bytes(bytes: [u8; 32]) -> Self {
		Self(bytes)
	}
	pub fn as_bytes(&self) -> &[u8; 32] {
		&self.0
	}
}

impl std::fmt::Display for Digest {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		for byte in self.0 {
			write!(f, "{byte:02x}")?;
		}
		Ok(())
	}
}

impl std::str::FromStr for Digest {
	type Err = &'static str;
	fn from_str(value: &str) -> Result<Self, Self::Err> {
		if value.len() != 64
			|| !value
				.bytes()
				.all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
		{
			return Err("invalid SHA-256 digest");
		}
		let mut bytes = [0; 32];
		for (i, byte) in bytes.iter_mut().enumerate() {
			*byte = u8::from_str_radix(&value[i * 2..i * 2 + 2], 16)
				.map_err(|_| "invalid SHA-256 digest")?;
		}
		Ok(Self(bytes))
	}
}

#[cfg(test)]
mod digest_tests {
	use super::Digest;

	#[test]
	fn digest_accepts_only_canonical_sha256_hex() {
		let value = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
		assert_eq!(value.parse::<Digest>().unwrap().to_string(), value);
		assert!("../etc/passwd".parse::<Digest>().is_err());
		assert!(value.to_uppercase().parse::<Digest>().is_err());
		assert!(value[..63].parse::<Digest>().is_err());
	}
}
