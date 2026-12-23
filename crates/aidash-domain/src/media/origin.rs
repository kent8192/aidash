use super::*;

fn path<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
	let value = String::deserialize(d)?;
	normalize(&value).map_err(serde::de::Error::custom)
}
fn normalize(value: &str) -> Result<String, String> {
	let value = value.trim_matches('/');
	if value.trim() != value || crate::registry::rules::validate_path(value).is_err() {
		return Err("expected a non-empty relative media path".into());
	}
	Ok(value.into())
}
fn attachment_filename<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
	let value = String::deserialize(d)?;
	if value.trim().is_empty()
		|| value.contains('/')
		|| value.contains('\\')
		|| value.chars().any(char::is_control)
		|| matches!(value.trim(), "." | "..")
	{
		return Err(serde::de::Error::custom(
			"expected a non-empty attachment filename",
		));
	}
	Ok(value)
}
fn node<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
	let value = String::deserialize(d)?;
	crate::nodes::NodeName::parse(&value).map_err(serde::de::Error::custom)?;
	Ok(value)
}

#[derive(
	Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MediaSourceRef {
	Drive {
		#[serde(deserialize_with = "node")]
		node: String,
		#[serde(deserialize_with = "path")]
		path: String,
	},
	Reference {
		#[serde(deserialize_with = "path")]
		path: String,
	},
	ReferenceDocument {
		#[serde(deserialize_with = "path")]
		path: String,
	},
	ThreadAttachment {
		#[serde(deserialize_with = "attachment_filename")]
		filename: String,
	},
}
impl MediaSourceRef {
	pub fn legacy_drive(label: &str) -> Option<Self> {
		let (node, path) = label.strip_prefix("Drive ")?.split_once(':')?;
		Self::drive(node, path).ok()
	}
	pub fn drive(node: &str, path: &str) -> Result<Self, String> {
		crate::nodes::NodeName::parse(node).map_err(|e| e.to_string())?;
		Ok(Self::Drive {
			node: node.into(),
			path: normalize(path)?,
		})
	}
	pub fn location(&self) -> &str {
		match self {
			Self::Drive { path, .. }
			| Self::Reference { path }
			| Self::ReferenceDocument { path } => path,
			Self::ThreadAttachment { filename } => filename,
		}
	}
}
impl std::fmt::Display for MediaSourceRef {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		if let Self::Drive { node, path } = self {
			write!(f, "Drive {node}:{path}")
		} else {
			f.write_str(self.location())
		}
	}
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PageImageOrigin {
	Drive {
		#[serde(deserialize_with = "node")]
		node: String,
		#[serde(deserialize_with = "path")]
		path: String,
		entry_id: Uuid,
	},
	Reference {
		#[serde(deserialize_with = "path")]
		path: String,
	},
	ReferenceDocument {
		#[serde(deserialize_with = "path")]
		path: String,
		source: ReferenceDocumentSource,
	},
	ThreadAttachment {
		#[serde(deserialize_with = "attachment_filename")]
		filename: String,
		attachment: ThreadAttachmentSelection,
	},
}
impl PageImageOrigin {
	pub fn source_ref(&self) -> MediaSourceRef {
		match self.clone() {
			Self::Drive { node, path, .. } => MediaSourceRef::Drive { node, path },
			Self::Reference { path } => MediaSourceRef::Reference { path },
			Self::ReferenceDocument { path, .. } => MediaSourceRef::ReferenceDocument { path },
			Self::ThreadAttachment { filename, .. } => {
				MediaSourceRef::ThreadAttachment { filename }
			}
		}
	}
}
impl<'de> Deserialize<'de> for PageImageSelection {
	fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
		use serde::de::Error;
		#[derive(Deserialize)]
		#[serde(deny_unknown_fields)]
		struct Stored {
			origin: Option<PageImageOrigin>,
			source_path: Option<String>,
			drive_entry: Option<Uuid>,
			reference_document: Option<ReferenceDocumentSource>,
			thread_attachment: Option<ThreadAttachmentSelection>,
			page_image: String,
			page: u32,
			source_digest: String,
			visual: Option<crate::capabilities::extraction::VisualOptions>,
		}
		let s = Stored::deserialize(d)?;
		let origin = match (
			s.origin,
			s.source_path,
			s.drive_entry,
			s.reference_document,
			s.thread_attachment,
		) {
			(Some(o), None, None, None, None) => o,
			(None, Some(p), Some(entry_id), None, None) => {
				let Some(MediaSourceRef::Drive { node, path }) = MediaSourceRef::legacy_drive(&p)
				else {
					return Err(D::Error::custom("invalid legacy Drive location"));
				};
				PageImageOrigin::Drive {
					node,
					path,
					entry_id,
				}
			}
			(None, Some(p), None, Some(source), None) => PageImageOrigin::ReferenceDocument {
				path: normalize(&p).map_err(D::Error::custom)?,
				source,
			},
			(None, Some(p), None, None, Some(attachment)) => PageImageOrigin::ThreadAttachment {
				filename: normalize(&p).map_err(D::Error::custom)?,
				attachment,
			},
			(None, Some(p), None, None, None) => PageImageOrigin::Reference {
				path: normalize(&p).map_err(D::Error::custom)?,
			},
			_ => return Err(D::Error::custom("expected exactly one page image origin")),
		};
		Ok(Self {
			origin,
			page_image: s.page_image,
			page: s.page,
			source_digest: s.source_digest,
			visual: s.visual,
		})
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum IndependentReadingReceipt {
	MorePages,
	/// A zero-second peer wait cannot be written or read (ADR 0240 defect #8).
	WaitingForPeers {
		wait_seconds: crate::wait::BoundedWaitSeconds,
	},
	AllReleased,
}
