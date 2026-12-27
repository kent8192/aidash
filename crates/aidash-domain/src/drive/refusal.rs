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

/// A condition only a Drive tool call meets. The site that finds it raises the variant, so no
/// code is ever read back from the words of an error. Sites the HTTP API shares stay plain
/// errors and reach a tool as a quote.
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
	CursorInvalid,
	CursorStale,
	FileChanged,
	CopiedFileChanged,
	VersionPinned,
	EmbeddingChanged,
	ObjectIntegrity,
	FileSizeRange,
	CsvKeys,
	SelectorPaths,
	NoExecutionPod,
	NoTaskGeneration,
	RunNotActive,
	RuntimeUnavailable,
	DuplicateBasePath,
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
			Self::DuplicateBasePath => (
				agent_code!("drive_base_path_duplicate"),
				statement!("base_version names the same Drive path more than once."),
				FailsAgain,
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
	/// No Drive Read Grant of this Agent covers what the call names.
	Access,
	/// This Node's authority refused the call on a resource the Agent can see, for a reason
	/// other than a missing Drive Read Grant. Built by [`DriveRefusal::authority`].
	Forbidden {
		reason: ForbiddenReason,
	},
	/// What the call names is missing or hidden.
	NotFound,
	/// The Scratch Space the call reads or writes refused it.
	ScratchAccess,
	/// A regular expression or glob that does not compile.
	PatternInvalid {
		detail: String,
	},
	/// A Task may not complete without a file it declared.
	ByproductMissing {
		detail: String,
	},
	/// Historical refusal from Roots that waited for an exchange copy. Kept
	/// so recorded results remain readable after the ADR 0191 change.
	ExchangeNotArchived {
		job: Uuid,
		detail: String,
	},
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
	/// A copy is recorded under this call's key, and the call may not read its Drive file, so
	/// the recorded result is withheld.
	CopyWithheld,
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

impl DriveRefusal {
	/// Whether `code` is that of a refusal about a publication whose job exists, so the job
	/// records how it ended and the Run's history does not. A stored result holds no more of
	/// the refusal than its code.
	pub fn is_publication_job_code(code: &str) -> bool {
		matches!(
			code,
			"drive_publication_unread"
				| "drive_publication_forbidden"
				| "drive_publication_conflict"
				| "drive_publication_not_found"
				| "drive_publication_invalid"
				| "drive_publication_failed"
		)
	}

	/// The refusal of an authority check that answered `reason`. What is hidden from the
	/// Agent reads as what is not there, and only a missing Drive Read Grant is
	/// [`Self::Access`].
	pub fn authority(reason: ForbiddenReason) -> Self {
		if reason == ForbiddenReason::DriveAccessDenied {
			Self::Access
		} else if reason.explain() == crate::forbidden::not_found() {
			Self::NotFound
		} else {
			Self::Forbidden { reason }
		}
	}
}

impl Explain for DriveRefusal {
	fn explain(&self) -> Explanation {
		use SameCall::{FailsAgain, Unknown};
		let quoting = |explanation: Explanation, words: &str| {
			explanation.quoting(Quote::new(QuoteAuthor::Node, words))
		};
		match self {
			Self::Access => ForbiddenReason::DriveAccessDenied.explain(),
			Self::Forbidden { reason } => reason.explain(),
			Self::NotFound => crate::forbidden::not_found(),
			Self::ScratchAccess => Explanation::new(
				agent_code!("scratch_access_denied"),
				statement!("Access to the Scratch Space this call uses was refused."),
				FailsAgain,
			),
			Self::Reason(reason) => reason.explain(),
			Self::PatternInvalid { detail } => quoting(
				Explanation::new(
					agent_code!("drive_pattern_invalid"),
					statement!("The search pattern does not compile; the reason is quoted here."),
					FailsAgain,
				),
				detail,
			),
			Self::ByproductMissing { detail } => quoting(
				Explanation::new(
					agent_code!("drive_byproduct_missing"),
					statement!(
						"A required file in the Root Task's byproducts folder is missing or was not published by a Participant of the Task that requires it."
					),
					SameCall::MaySucceed,
				),
				detail,
			),
			Self::ExchangeNotArchived { job, detail } => quoting(
				Explanation::new(
					agent_code!("drive_exchange_not_archived"),
					statement!(
						"The file exchange Drive archive {job} has no retained copy of an exchanged file.",
						job = *job
					),
					SameCall::MaySucceed,
				),
				detail,
			),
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
			Self::CopyWithheld => Explanation::new(
				agent_code!("drive_copy_result_withheld"),
				statement!(
					"A result is recorded under this key for an earlier copy of a Drive file into the Scratch Space. This call cannot read that file, so the recorded result is not given."
				),
				Unknown,
			),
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

impl From<DriveRefusal> for Box<ReceiptRefusal> {
	fn from(refusal: DriveRefusal) -> Self {
		Self::new(ReceiptRefusal::Data(DataRefusal::Drive(refusal)))
	}
}

impl DataRefusal {
	/// The receipt status that says what is known about the call's effect.
	fn status(&self) -> &'static str {
		match self {
			Self::Drive(refusal) => match refusal {
				DriveRefusal::PublicationUnread { .. } | DriveRefusal::CopyWithheld => "uncertain",
				DriveRefusal::PublicationFailed { .. } => "failed",
				DriveRefusal::PublicationConflict { .. } => "conflict",
				DriveRefusal::Access
				| DriveRefusal::Forbidden { .. }
				| DriveRefusal::NotFound
				| DriveRefusal::ScratchAccess
				| DriveRefusal::PatternInvalid { .. }
				| DriveRefusal::ByproductMissing { .. }
				| DriveRefusal::ExchangeNotArchived { .. }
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
