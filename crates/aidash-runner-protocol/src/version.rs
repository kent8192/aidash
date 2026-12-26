//! URL routing, each peer protocol and durable formats evolve independently.
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UrlVersion {
	V1,
	V2,
	V3,
}

/// Released SemVer versions only. Pre-release peers cannot imply compatibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SemVer {
	pub major: u32,
	pub minor: u32,
	pub patch: u32,
}
impl TryFrom<String> for SemVer {
	type Error = &'static str;
	fn try_from(s: String) -> Result<Self, Self::Error> {
		let mut parts = s.split('.');
		let mut next = || {
			let part = parts.next().ok_or("missing version component")?;
			if part.len() > 1 && part.starts_with('0') || !part.bytes().all(|b| b.is_ascii_digit())
			{
				return Err("invalid version component");
			}
			part.parse().map_err(|_| "invalid version number")
		};
		let v = Self {
			major: next()?,
			minor: next()?,
			patch: next()?,
		};
		if parts.next().is_some() {
			return Err("extra version component");
		}
		Ok(v)
	}
}
impl From<SemVer> for String {
	fn from(v: SemVer) -> String {
		format!("{}.{}.{}", v.major, v.minor, v.patch)
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest<V> {
	pub protocol_version: V,
	pub capabilities: BTreeSet<String>,
}
macro_rules! version {
	($name:ident) => {
		#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
		#[serde(transparent)]
		pub struct $name(pub SemVer);
	};
}
version!(JournalFormatVersion);
version!(ReceiptFormatVersion);

macro_rules! peer {
	($version:ident,$manifest:ident) => {
		version!($version);
		pub type $manifest = Manifest<$version>;
		impl Manifest<$version> {
			/// Require the same major, and both local knowledge and peer evidence
			/// for every requirement.
			pub fn accepts(&self, peer: &Self, required: &[&str]) -> bool {
				self.protocol_version.0.major == peer.protocol_version.0.major
					&& required.iter().all(|&name| {
						self.capabilities.contains(name) && peer.capabilities.contains(name)
					})
			}
		}
	};
}
peer!(WireProtocolVersion, RunnerManifest);
peer!(HelperProtocolVersion, HelperManifest);
peer!(NodeGuardProtocolVersion, NodeGuardManifest);
peer!(SandboxProtocolVersion, SandboxManifest);
peer!(AcpProtocolVersion, AcpManifest);

impl HelperProtocolVersion {
	/// The only major whose operations and receipts this release understands.
	pub const MAJOR: u32 = 2;
	pub fn is_supported(self) -> bool {
		self.0.major == Self::MAJOR
	}
}

/// Every receipt names the protocol of the helper that wrote it.
#[derive(Serialize, Deserialize)]
pub struct HelperReceipt {
	pub protocol_version: HelperProtocolVersion,
	pub status: String,
	pub exit_code: Option<i32>,
}
