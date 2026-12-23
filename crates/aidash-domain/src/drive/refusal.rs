//! Why a Drive call, or a call on the versioned collections beside it, did not succeed
//! (#2199). A tool names one of these under its receipt's `refusal` key.
#![deny(clippy::wildcard_enum_match_arm)]

use crate::ForbiddenReason;
use crate::agent_result::{
	Explain, Explanation, PART_COMMITTED, PathDetail, Quote, QuoteAuthor, SameCall,
};
use crate::collections::refusal::CollectionRefusal;
use crate::tool::ReceiptRefusal;
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

/// A condition the Drive raises under fixed text. The site that raises it uses
/// [`reason`](Self::reason), so the HTTP API keeps its words and a tool reads the same site
/// back as this variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriveReason {
	Selector,
	PageWithoutImage,
	PageImageByteRange,
	ReadRange,
	NotUtf8,
	ModelInputImage,
	DigestChanged,
	FileSearchLimit,
	SemanticSearchLimit,
	GlobTooLong,
	FilePath,
	CursorInvalid,
	CursorStale,
	FileChanged,
	CopiedFileChanged,
	VersionPinned,
	EmbeddingChanged,
	ObjectIntegrity,
	PublicationUnconfirmed,
	UploadClaimed,
	FileSizeRange,
	CsvKeys,
	SelectorPaths,
	NoExecutionPod,
	NoTaskGeneration,
	RunNotActive,
	RuntimeUnavailable,
}

impl DriveReason {
	const ALL: [Self; 27] = [
		Self::Selector,
		Self::PageWithoutImage,
		Self::PageImageByteRange,
		Self::ReadRange,
		Self::NotUtf8,
		Self::ModelInputImage,
		Self::DigestChanged,
		Self::FileSearchLimit,
		Self::SemanticSearchLimit,
		Self::GlobTooLong,
		Self::FilePath,
		Self::CursorInvalid,
		Self::CursorStale,
		Self::FileChanged,
		Self::CopiedFileChanged,
		Self::VersionPinned,
		Self::EmbeddingChanged,
		Self::ObjectIntegrity,
		Self::PublicationUnconfirmed,
		Self::UploadClaimed,
		Self::FileSizeRange,
		Self::CsvKeys,
		Self::SelectorPaths,
		Self::NoExecutionPod,
		Self::NoTaskGeneration,
		Self::RunNotActive,
		Self::RuntimeUnavailable,
	];

	/// The text the raising site puts in its error.
	pub fn reason(self) -> &'static str {
		match self {
			Self::Selector => "provide only the Drive file selector",
			Self::PageWithoutImage => "page applies only to representation=page_image",
			Self::PageImageByteRange => "a page image has no byte range",
			Self::ReadRange => "invalid Drive read range",
			Self::NotUtf8 => "Drive file is not readable as UTF-8 at that offset",
			Self::ModelInputImage => "model_input requires an image and its exact digest",
			Self::DigestChanged => "Drive file digest changed",
			Self::FileSearchLimit => "invalid Drive file search limit or query",
			Self::SemanticSearchLimit => "invalid Drive search query or limit",
			Self::GlobTooLong => "Drive glob exceeds 1024 bytes",
			Self::FilePath => "invalid Drive file path",
			Self::CursorInvalid => "INVALID_CURSOR",
			Self::CursorStale => "STALE_CURSOR",
			Self::FileChanged => "FILE_CHANGED",
			Self::CopiedFileChanged => "FILE_CHANGED: the Drive file changed while it was copied",
			Self::VersionPinned => "Run already pinned a different Drive version",
			Self::EmbeddingChanged => "Drive embedding changed during the query",
			Self::ObjectIntegrity => "OBJECT_INTEGRITY",
			Self::PublicationUnconfirmed => "DRIVE_PUBLICATION_UNCONFIRMED",
			Self::UploadClaimed => "UPLOAD_CLAIMED",
			Self::FileSizeRange => "Drive file size is out of range",
			Self::CsvKeys => "csv_keys must name selected CSV files and nonempty columns",
			Self::SelectorPaths => "Drive selector must name one or more paths",
			Self::NoExecutionPod => "Drive publishing requires an Execution Pod",
			Self::NoTaskGeneration => "Drive source has no Task generation",
			Self::RunNotActive => "RUN_NOT_ACTIVE",
			Self::RuntimeUnavailable => "RUNTIME_UNAVAILABLE: no Execution Pod",
		}
	}

	/// The condition whose raising site used `reason`.
	pub fn read(reason: &str) -> Option<Self> {
		Self::ALL.into_iter().find(|known| known.reason() == reason)
	}
}

impl Explain for DriveReason {
	fn explain(&self) -> Explanation {
		use SameCall::{FailsAgain, MaySucceed, Unknown};
		let (code, message, same_call) = match self {
			Self::Selector => (
				agent_code!("drive_selector_invalid"),
				statement!("A Drive file is named by the drive selector alone."),
				FailsAgain,
			),
			Self::PageWithoutImage => (
				agent_code!("drive_page_without_image"),
				statement!("page and visual apply only to representation=page_image."),
				FailsAgain,
			),
			Self::PageImageByteRange => (
				agent_code!("drive_page_byte_range"),
				statement!("A page image has no byte range, so offset and max_bytes do not apply."),
				FailsAgain,
			),
			Self::ReadRange => (
				agent_code!("drive_read_range_invalid"),
				statement!(
					"The read range is outside the file, or max_bytes is not between 1 and 1048576."
				),
				FailsAgain,
			),
			Self::NotUtf8 => (
				agent_code!("representation_unavailable"),
				statement!("The Drive file is not readable as UTF-8 text at that offset."),
				FailsAgain,
			),
			Self::ModelInputImage => (
				agent_code!("drive_model_input_invalid"),
				statement!("model_input needs an image file and its exact digest."),
				FailsAgain,
			),
			Self::DigestChanged => (
				agent_code!("drive_digest_changed"),
				statement!("The Drive file does not have the expected digest."),
				FailsAgain,
			),
			Self::FileSearchLimit => (
				agent_code!("drive_search_limit"),
				statement!(
					"A Drive file search takes a query of at most 1024 bytes and a limit from 1 to 100."
				),
				FailsAgain,
			),
			Self::SemanticSearchLimit => (
				agent_code!("drive_search_limit"),
				statement!(
					"A Drive search takes a query that is not empty, of at most 4096 bytes, and a limit from 1 to 100."
				),
				FailsAgain,
			),
			Self::GlobTooLong => (
				agent_code!("drive_glob_too_long"),
				statement!("A Drive glob is at most 1024 bytes."),
				FailsAgain,
			),
			Self::FilePath => (
				agent_code!("drive_path_invalid"),
				statement!("The path is not a valid Drive file path."),
				FailsAgain,
			),
			Self::CursorInvalid => (
				agent_code!("invalid_cursor"),
				statement!("The cursor is not one a Drive search returned."),
				FailsAgain,
			),
			Self::CursorStale => (
				agent_code!("stale_cursor"),
				statement!(
					"The cursor belongs to a search with another query, mode, path or glob."
				),
				FailsAgain,
			),
			Self::FileChanged => (
				agent_code!("file_changed"),
				statement!("The Drive file changed while its page was drawn."),
				MaySucceed,
			),
			Self::CopiedFileChanged => (
				agent_code!("file_changed"),
				statement!("The Drive file changed while it was copied."),
				MaySucceed,
			),
			Self::VersionPinned => (
				agent_code!("drive_version_pinned"),
				statement!("This Run has pinned another version of this Drive."),
				FailsAgain,
			),
			Self::EmbeddingChanged => (
				agent_code!("drive_embedding_changed"),
				statement!("The Drive embedding settings changed during the query."),
				MaySucceed,
			),
			Self::ObjectIntegrity => (
				agent_code!("object_integrity"),
				statement!("The stored bytes of the Drive file failed an integrity check."),
				Unknown,
			),
			Self::PublicationUnconfirmed => (
				agent_code!("drive_publication_unconfirmed"),
				statement!("The publication of this Drive file is not confirmed yet."),
				MaySucceed,
			),
			Self::UploadClaimed => (
				agent_code!("upload_claimed"),
				statement!("Another operation holds the bytes of this Drive file."),
				MaySucceed,
			),
			Self::FileSizeRange => (
				agent_code!("drive_file_size"),
				statement!("A file is too large for a Drive."),
				FailsAgain,
			),
			Self::CsvKeys => (
				agent_code!("drive_csv_keys_invalid"),
				statement!("csv_keys names selected CSV files, each with a key column."),
				FailsAgain,
			),
			Self::SelectorPaths => (
				agent_code!("drive_sources_empty"),
				statement!("The file selector names no path."),
				FailsAgain,
			),
			Self::NoExecutionPod => (
				agent_code!("runtime_unavailable"),
				statement!("Publishing needs an Execution Pod, and this Run has none."),
				MaySucceed,
			),
			Self::NoTaskGeneration => (
				agent_code!("drive_source_unfenced"),
				statement!("The Scratch Space of this Task has no generation to publish from."),
				MaySucceed,
			),
			Self::RunNotActive => (
				agent_code!("run_not_active"),
				statement!("The Run is not active."),
				Unknown,
			),
			Self::RuntimeUnavailable => (
				agent_code!("runtime_unavailable"),
				statement!("This Run has no Execution Pod."),
				MaySucceed,
			),
		};
		Explanation::new(code, message, same_call)
	}
}

/// Why a publication job ended without a Drive version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicationFailure {
	Forbidden,
	Conflict,
	NotFound,
	Invalid,
	Other,
}

impl PublicationFailure {
	/// The `error_code` a finished job stores.
	pub fn read(code: &str) -> Self {
		match code {
			"forbidden" => Self::Forbidden,
			"conflict" => Self::Conflict,
			"not_found" => Self::NotFound,
			"invalid" => Self::Invalid,
			_ => Self::Other,
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriveRefusal {
	/// This Node's authority refused the call.
	Access,
	/// What the call names is missing or hidden.
	NotFound,
	/// The Scratch Space the call reads or writes refused it.
	ScratchAccess,
	Reason(DriveReason),
	/// An argument refused for a reason that has no fixed text.
	Invalid {
		detail: String,
	},
	/// A state that does not allow the call, for a reason that has no fixed text.
	Conflict {
		detail: String,
	},
	/// Someone who can read the Scratch Space could not read the Drive file.
	CopyWouldDisclose,
	/// A copy stopped after bytes may have reached its destination.
	CopyUndone {
		path: String,
		emptied: bool,
		cause: Box<DriveRefusal>,
	},
	/// A publication job exists, and this call could not read how it stands.
	PublicationUnread {
		job: Uuid,
		detail: String,
	},
	PublicationFailed {
		job: Uuid,
		failure: PublicationFailure,
		detail: String,
	},
	/// The job ran and published nothing; `detail` lists the paths.
	PublicationConflict {
		detail: String,
	},
}

impl Explain for DriveRefusal {
	fn explain(&self) -> Explanation {
		use SameCall::{FailsAgain, Unknown};
		let quoting = |explanation: Explanation, words: &str| {
			explanation.quoting(Quote::new(QuoteAuthor::Node, words))
		};
		match self {
			Self::Access => ForbiddenReason::DriveAccessDenied.explain(),
			Self::NotFound => crate::forbidden::not_found(),
			Self::ScratchAccess => Explanation::new(
				agent_code!("scratch_access_denied"),
				statement!("Access to the Scratch Space this call uses was refused."),
				FailsAgain,
			),
			Self::Reason(reason) => reason.explain(),
			Self::Invalid { detail } => quoting(
				Explanation::new(
					agent_code!("drive_invalid_input"),
					statement!("The Drive call was not accepted; the reason is quoted here."),
					FailsAgain,
				),
				detail,
			),
			Self::Conflict { detail } => quoting(
				Explanation::new(
					agent_code!("drive_conflict"),
					statement!(
						"The Drive call does not fit the current state; the reason is quoted here."
					),
					Unknown,
				),
				detail,
			),
			Self::CopyWouldDisclose => Explanation::new(
				agent_code!("copy_would_disclose"),
				statement!(
					"Someone who can read the Scratch Space could not read this Drive file, so it was not copied. Reading the file in place makes no copy, and a named Scratch Space whose members can all read the file can receive one."
				),
				FailsAgain,
			),
			Self::CopyUndone {
				path,
				emptied,
				cause,
			} => {
				let message = match (PathDetail::parse(path), emptied) {
					(Some(path), true) => statement!(
						"The copy stopped after bytes had reached {path}. The file there was then emptied.",
						path = path
					),
					(Some(path), false) => statement!(
						"The copy stopped after bytes had reached {path}. Emptying the file there failed, so it may hold them.",
						path = path
					),
					(None, true) => statement!(
						"The copy stopped after bytes had reached its destination. The file there was then emptied."
					),
					(None, false) => statement!(
						"The copy stopped after bytes had reached its destination. Emptying the file there failed, so it may hold them."
					),
				};
				let cause = cause.explain();
				let explanation = Explanation::new(cause.code(), message, cause.same_call());
				cause
					.quotes()
					.iter()
					.cloned()
					.fold(explanation, Explanation::quoting)
			}
			Self::PublicationUnread { job, detail } => quoting(
				Explanation::new(
					agent_code!("drive_publication_unread"),
					statement!(
						"The publication job {job} exists, and this call could not read how it stands.",
						job = *job
					),
					Unknown,
				),
				detail,
			),
			Self::PublicationFailed {
				job,
				failure,
				detail,
			} => {
				let code = match failure {
					PublicationFailure::Forbidden => agent_code!("drive_publication_forbidden"),
					PublicationFailure::Conflict => agent_code!("drive_publication_conflict"),
					PublicationFailure::NotFound => agent_code!("drive_publication_not_found"),
					PublicationFailure::Invalid => agent_code!("drive_publication_invalid"),
					PublicationFailure::Other => agent_code!("drive_publication_failed"),
				};
				quoting(
					Explanation::new(
						code,
						statement!(
							"The publication job {job} failed and published no Drive version. The reason is quoted here.",
							job = *job
						),
						Unknown,
					),
					detail,
				)
			}
			Self::PublicationConflict { detail } => quoting(
				Explanation::new(
					agent_code!("drive_publication_conflict"),
					statement!(
						"Nothing was published: some paths changed in the Drive, or what this Run read has changed. The quoted record lists them."
					),
					FailsAgain,
				),
				detail,
			),
		}
	}
}

/// A file a Drive search could not read, named beside the matches of a search that succeeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveItemError {
	NoText,
	LineTooLong,
}

impl Explain for DriveItemError {
	fn explain(&self) -> Explanation {
		let (code, message) = match self {
			Self::NoText => (
				agent_code!("representation_unavailable"),
				statement!("This file has no UTF-8 text to search."),
			),
			Self::LineTooLong => (
				agent_code!("search_line_limit"),
				statement!(
					"A line of this file is longer than 65536 bytes, so the rest of the file was not searched."
				),
			),
		};
		Explanation::new(code, message, SameCall::FailsAgain)
	}
}

/// A refusal of the Drive and collection tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataRefusal {
	Drive(DriveRefusal),
	Collections(CollectionRefusal),
}

impl Explain for DataRefusal {
	fn explain(&self) -> Explanation {
		match self {
			Self::Drive(refusal) => refusal.explain(),
			Self::Collections(refusal) => refusal.explain(),
		}
	}
}

impl DataRefusal {
	/// The receipt status that says what is known about the call's effect.
	fn status(&self) -> &'static str {
		match self {
			Self::Drive(refusal) => match refusal {
				DriveRefusal::PublicationUnread { .. } => "uncertain",
				DriveRefusal::PublicationFailed { .. } => "failed",
				DriveRefusal::PublicationConflict { .. } => "conflict",
				DriveRefusal::Access
				| DriveRefusal::NotFound
				| DriveRefusal::ScratchAccess
				| DriveRefusal::Reason(_)
				| DriveRefusal::Invalid { .. }
				| DriveRefusal::Conflict { .. }
				| DriveRefusal::CopyWouldDisclose
				| DriveRefusal::CopyUndone { .. } => "refused",
			},
			Self::Collections(_) => "refused",
		}
	}

	/// The receipt a tool returns for this refusal.
	pub fn receipt(self) -> Value {
		let explanation = self.explain();
		let status = self.status();
		let part_committed = matches!(self, Self::Drive(DriveRefusal::CopyUndone { .. }));
		let mut receipt = json!({
			"status": status,
			"error": {"code": explanation.code(), "message": explanation.message()},
			"refusal": ReceiptRefusal::Data(self),
		});
		if part_committed {
			receipt[PART_COMMITTED] = Value::Bool(true);
		}
		receipt
	}
}

#[cfg(test)]
mod tests;
