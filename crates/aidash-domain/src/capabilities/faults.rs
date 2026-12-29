//! Why a file, Scratch Space, command, Python, process, browser or sandbox call was
//! refused, failed or has an unknown outcome (#2199, ADR 0258).
//!
//! A [`PodFault`] ran nothing, so it may be raised as an error. A [`PodEnd`] may have
//! changed something, so it exists only as a `failed` or `uncertain` receipt.
//!
//! [`Explain`] is what an Agent reads, and what HTTP answers for a raised fault. The
//! receipt's `error` keeps the sentence and code that people read before.
#![deny(clippy::wildcard_enum_match_arm)]

use crate::agent_result::{
	AgentCode, AgentResult, AgentStatus, Explain, Explanation, PART_COMMITTED, Quote, QuoteAuthor,
	Recorded, SameCall, Statement, ToolName,
};
use crate::capabilities::errors::{BACKGROUND_LIMIT_PREFIX, COMMAND_TIMED_OUT, CapabilityError};
use crate::capabilities::operations::withdrawal::AUTHORITY_WITHDRAWN;
use crate::tool::{BuiltinTool, ReceiptRefusal};
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fmt;

const VOLUME_CHANGED: AgentCode = agent_code!("scratch_volume_changed");

/// The kind of failure, as HTTP answers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultKind {
	Invalid,
	Conflict,
	NotFound,
	Forbidden,
}

impl FaultKind {
	pub const fn status(self) -> u16 {
		match self {
			Self::Invalid => 400,
			Self::Conflict => 409,
			Self::NotFound => 404,
			Self::Forbidden => 403,
		}
	}
}

/// What this Deployment or Run lacks to run a command or a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeGap {
	NoExecutionPods,
	NoIsolatedRunner,
	NoExecutionPod,
	NoRunnerImage,
	NoPodPolicy,
}

/// What moved while a call was away from its authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Moved {
	/// The connections, hosts or members the Workspace allows.
	WorkspaceAccess,
	ExecutionPod,
	PodSettings,
	PodCredential,
}

/// The stored files a search stopped answering on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchSource {
	ReferenceDocument,
	WorkspaceFile,
	Artifact,
}

/// The result that did not fit one search page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OversizedResult {
	ConfiguredMatch,
	Match,
	Path,
}

/// A Runner answer the Agent can act on. The Runner's wait class holds one of these,
/// so a new answer of that class does not compile until it has a statement here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerAnswer {
	InvalidPath,
	FileNotFound,
	InvalidRequest,
	ScratchDiskFull,
	CommandConflict,
	CommandNotFound,
	NotBackground,
	CommandRefused,
	PodProcessLimit,
	PythonUnavailable,
	BrowserNotStarted,
	PythonResultInvalid,
	FileHelperFailed,
	PatchReceiptUnavailable,
	PatchReceiptIncomplete,
}

impl RunnerAnswer {
	const ALL: [Self; 15] = [
		Self::InvalidPath,
		Self::FileNotFound,
		Self::InvalidRequest,
		Self::ScratchDiskFull,
		Self::CommandConflict,
		Self::CommandNotFound,
		Self::NotBackground,
		Self::CommandRefused,
		Self::PodProcessLimit,
		Self::PythonUnavailable,
		Self::BrowserNotStarted,
		Self::PythonResultInvalid,
		Self::FileHelperFailed,
		Self::PatchReceiptUnavailable,
		Self::PatchReceiptIncomplete,
	];

	/// The answer a stored operation error names, such as `PYTHON_UNAVAILABLE`.
	fn of_code(code: &str) -> Option<Self> {
		match code {
			"REQUEST_REJECTED" | "INVALID_FILE_REQUEST" | "REQUEST_TOO_LARGE" => {
				Some(Self::InvalidRequest)
			}
			code => Self::ALL
				.into_iter()
				.find(|answer| answer.code().as_str().eq_ignore_ascii_case(code)),
		}
	}

	pub fn code(self) -> AgentCode {
		match self {
			Self::InvalidPath => agent_code!("invalid_path"),
			Self::FileNotFound => agent_code!("file_not_found"),
			Self::InvalidRequest => agent_code!("invalid_request"),
			Self::ScratchDiskFull => agent_code!("scratch_disk_full"),
			Self::CommandConflict => agent_code!("command_conflict"),
			Self::CommandNotFound => agent_code!("command_not_found"),
			Self::NotBackground => agent_code!("not_background"),
			Self::CommandRefused => agent_code!("command_refused"),
			Self::PodProcessLimit => agent_code!("pod_process_limit"),
			Self::PythonUnavailable => agent_code!("python_unavailable"),
			Self::BrowserNotStarted => agent_code!("browser_not_started"),
			Self::PythonResultInvalid => agent_code!("python_result_invalid"),
			Self::FileHelperFailed => agent_code!("file_helper_failed"),
			Self::PatchReceiptUnavailable => agent_code!("patch_receipt_unavailable"),
			Self::PatchReceiptIncomplete => agent_code!("patch_receipt_incomplete"),
		}
	}

	pub fn statement(self) -> Statement {
		match self {
			Self::InvalidPath => statement!(
				"The path was not accepted. A Scratch Space path is relative and has no '..' part, such as notes/report.txt."
			),
			Self::FileNotFound => statement!("No file at that path is in this Scratch Space."),
			Self::InvalidRequest => statement!(
				"The request does not fit the fields and limits of the tool's schema. A file read from offset 0 with max_bytes 65536 fits them."
			),
			Self::ScratchDiskFull => statement!(
				"The Scratch Space has too little room left for this write. du -sh shows what uses the space."
			),
			Self::CommandConflict => statement!(
				"That operation ID already holds a command with other arguments. One ID names one command."
			),
			Self::CommandNotFound => statement!("No operation of this Run has that operation ID."),
			Self::NotBackground => statement!("That operation ID is not a Background process."),
			Self::CommandRefused => statement!(
				"The Runner did not accept the command. A command runs only while the Run is active."
			),
			Self::PodProcessLimit => statement!(
				"The Execution Pod is at its process limit. A command that starts fewer processes at once fits it."
			),
			Self::PythonUnavailable => {
				statement!("This Scratch Space has no interpreter for code_interpreter.")
			}
			Self::BrowserNotStarted => statement!(
				"The browser was not started. Browser calls are answered after it has started."
			),
			Self::PythonResultInvalid => statement!(
				"The cell's result did not fit the output budget, so it was not returned. A cell that prints less fits it."
			),
			Self::FileHelperFailed => statement!(
				"A write or patch may have taken effect. An apply_patch call with the same idempotency_key and patch applies it only if the volume holds no receipt of it."
			),
			Self::PatchReceiptUnavailable => {
				statement!("Whether the patch was applied is not known.")
			}
			Self::PatchReceiptIncomplete => {
				statement!("The files the patch names may be partly changed.")
			}
		}
	}

	fn kind(self) -> FaultKind {
		match self {
			Self::CommandNotFound | Self::FileNotFound | Self::NotBackground => FaultKind::NotFound,
			Self::FileHelperFailed => FaultKind::Conflict,
			Self::InvalidPath
			| Self::InvalidRequest
			| Self::ScratchDiskFull
			| Self::CommandConflict
			| Self::CommandRefused
			| Self::PodProcessLimit
			| Self::PythonUnavailable
			| Self::BrowserNotStarted
			| Self::PythonResultInvalid
			| Self::PatchReceiptUnavailable
			| Self::PatchReceiptIncomplete => FaultKind::Invalid,
		}
	}

	/// Whether the Runner may have changed something before it answered this.
	pub fn left_effects(self) -> bool {
		match self {
			Self::FileHelperFailed
			| Self::PatchReceiptUnavailable
			| Self::PatchReceiptIncomplete
			| Self::ScratchDiskFull
			| Self::PythonResultInvalid => true,
			Self::InvalidPath
			| Self::FileNotFound
			| Self::InvalidRequest
			| Self::CommandConflict
			| Self::CommandNotFound
			| Self::NotBackground
			| Self::CommandRefused
			| Self::PodProcessLimit
			| Self::PythonUnavailable
			| Self::BrowserNotStarted => false,
		}
	}

	fn same_call(self) -> SameCall {
		match self {
			Self::InvalidPath
			| Self::FileNotFound
			| Self::InvalidRequest
			| Self::CommandConflict
			| Self::CommandNotFound
			| Self::NotBackground
			| Self::PythonUnavailable => SameCall::FailsAgain,
			Self::ScratchDiskFull
			| Self::CommandRefused
			| Self::PodProcessLimit
			| Self::BrowserNotStarted
			| Self::FileHelperFailed => SameCall::MaySucceed,
			Self::PythonResultInvalid
			| Self::PatchReceiptUnavailable
			| Self::PatchReceiptIncomplete => SameCall::Unknown,
		}
	}
}

/// What happened to a call of a file, Scratch Space, command, Python, process, browser
/// or sandbox tool. Run-time text is kept only to be quoted or to name what people read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PodFault {
	// Files and search.
	FileUnavailable,
	BindingChanged,
	RuntimeUnavailable {
		gap: RuntimeGap,
	},
	InputUnreadable {
		words: String,
	},
	IdempotencyKeyNotUuid,
	PatchNotText,
	/// The model of the Run takes no file of this type as input.
	FileNotModelInput {
		media_type: String,
	},
	ReferenceDocumentAsModelInput,
	SearchStalled {
		source: SearchSource,
		seconds: u64,
	},
	UnsupportedSearchScope,
	NoRunModel,
	PageImageWithByteRange,
	FileChanged,
	ModelInputNeedsDigest,
	PageImageOfOtherType,
	ScratchPageImage,
	InvalidReadRange,
	ReadTimeLimit,
	NotUtf8AtOffset,
	ReadBudget,
	InvalidSearchBudget,
	InvalidScratchSearchBudget,
	InvalidRegex,
	InvalidGlob,
	InvalidCursor,
	StaleCursor,
	SearchResultTooLarge {
		result: OversizedResult,
	},
	SearchedFileNotUtf8,
	SearchLineLimit,
	RunNotActive,
	ScratchContextChanged {
		moved: Moved,
		tool: String,
	},
	PlacementContextChanged {
		what: String,
	},
	SpaceChangedBeforePlacement,
	ScratchAccessDenied {
		check: String,
	},
	ScratchImageWithRange,
	UnsupportedScratchImage,
	ImportKeyNotUuid,
	ExpectedDigestInvalid,
	DigestMismatch {
		actual: String,
		expected: String,
	},
	// The Live preview.
	PreviewUnavailable,
	PreviewCommandEmpty,
	PreviewPortPrivileged,
	PreviewPortNotAllowed {
		port: u16,
	},
	// The Execution Pod and the Scratch Space volume.
	PodPlacementChanged,
	PodStopped,
	/// The file helper stopped during a call that only reads.
	FileReadFailed {
		words: String,
	},
	VolumeChangedBeforePatch,
	// Commands, Python and processes.
	Runner {
		answer: RunnerAnswer,
		code: String,
		words: String,
	},
	InvalidShellLimit {
		maximum_seconds: u64,
	},
	ShellCommandTooLong {
		maximum_bytes: u64,
	},
	InvalidBackgroundOptions,
	IdempotencyConflict,
	BackgroundTimeLimitRequired,
	BackgroundTimeLimitExceeded {
		maximum: u64,
	},
	CapabilitiesDisabled,
	ProcessUnavailable {
		id: String,
	},
	InvalidLogStream,
	InvalidLogLimit {
		maximum: u64,
	},
	PodCapacityExhausted,
	ScratchSpaceUnavailable,
	/// The Runner did not admit a Pod for the command.
	PodAdmissionFailed {
		words: String,
	},
	/// The Python session was replaced before the cell was sent to it.
	SessionReset {
		words: String,
	},
	// The patch grammar.
	PatchGrammar,
	DuplicatePatchPath {
		path: String,
	},
	PatchDeleteOnlyRequired {
		path: String,
	},
	// The Agent Browser.
	BrowserUnavailable,
	NotABrowserTool {
		name: String,
	},
	BrowserArgumentsNotObject,
	BrowserRequestInvalid {
		words: String,
	},
	// An answer built by a part of Aidash that does not name a fault of this family.
	// Its words are quoted.
	AccessRefused {
		words: String,
	},
	NotFoundElsewhere {
		words: String,
	},
	ConflictElsewhere {
		words: String,
	},
	InvalidElsewhere {
		words: String,
	},
	Unclassified {
		words: String,
	},
}

struct Row {
	kind: FaultKind,
	text: String,
	code: AgentCode,
	message: Statement,
	same_call: SameCall,
	quote: Option<Quote>,
}

impl Row {
	fn new(
		kind: FaultKind,
		text: impl Into<String>,
		code: AgentCode,
		message: Statement,
		same_call: SameCall,
	) -> Self {
		Self {
			kind,
			text: text.into(),
			code,
			message,
			same_call,
			quote: None,
		}
	}

	fn quoting(mut self, author: QuoteAuthor, words: &str) -> Self {
		self.quote = Some(Quote::new(author, words));
		self
	}
}

impl PodFault {
	/// Whether the Deployment did not serve the call, rather than the call being refused. The
	/// repeat guard does not count these against the Agent.
	fn outage(&self) -> bool {
		match self {
			Self::SearchStalled { .. }
			| Self::PodPlacementChanged
			| Self::PodStopped
			| Self::FileReadFailed { .. }
			| Self::CapabilitiesDisabled
			| Self::PodCapacityExhausted
			| Self::PodAdmissionFailed { .. } => true,
			Self::FileUnavailable
			| Self::BindingChanged
			| Self::RuntimeUnavailable { .. }
			| Self::InputUnreadable { .. }
			| Self::IdempotencyKeyNotUuid
			| Self::PatchNotText
			| Self::FileNotModelInput { .. }
			| Self::ReferenceDocumentAsModelInput
			| Self::UnsupportedSearchScope
			| Self::NoRunModel
			| Self::PageImageWithByteRange
			| Self::FileChanged
			| Self::ModelInputNeedsDigest
			| Self::PageImageOfOtherType
			| Self::ScratchPageImage
			| Self::InvalidReadRange
			| Self::ReadTimeLimit
			| Self::NotUtf8AtOffset
			| Self::ReadBudget
			| Self::InvalidSearchBudget
			| Self::InvalidScratchSearchBudget
			| Self::InvalidRegex
			| Self::InvalidGlob
			| Self::InvalidCursor
			| Self::StaleCursor
			| Self::SearchResultTooLarge { .. }
			| Self::SearchedFileNotUtf8
			| Self::SearchLineLimit
			| Self::RunNotActive
			| Self::ScratchContextChanged { .. }
			| Self::PlacementContextChanged { .. }
			| Self::SpaceChangedBeforePlacement
			| Self::ScratchAccessDenied { .. }
			| Self::ScratchImageWithRange
			| Self::UnsupportedScratchImage
			| Self::ImportKeyNotUuid
			| Self::ExpectedDigestInvalid
			| Self::DigestMismatch { .. }
			| Self::PreviewUnavailable
			| Self::PreviewCommandEmpty
			| Self::PreviewPortPrivileged
			| Self::PreviewPortNotAllowed { .. }
			| Self::VolumeChangedBeforePatch
			| Self::Runner { .. }
			| Self::InvalidShellLimit { .. }
			| Self::ShellCommandTooLong { .. }
			| Self::InvalidBackgroundOptions
			| Self::IdempotencyConflict
			| Self::BackgroundTimeLimitRequired
			| Self::BackgroundTimeLimitExceeded { .. }
			| Self::ProcessUnavailable { .. }
			| Self::InvalidLogStream
			| Self::InvalidLogLimit { .. }
			| Self::ScratchSpaceUnavailable
			| Self::SessionReset { .. }
			| Self::PatchGrammar
			| Self::DuplicatePatchPath { .. }
			| Self::PatchDeleteOnlyRequired { .. }
			| Self::BrowserUnavailable
			| Self::NotABrowserTool { .. }
			| Self::BrowserArgumentsNotObject
			| Self::BrowserRequestInvalid { .. }
			| Self::AccessRefused { .. }
			| Self::NotFoundElsewhere { .. }
			| Self::ConflictElsewhere { .. }
			| Self::InvalidElsewhere { .. }
			| Self::Unclassified { .. } => false,
		}
	}

	fn row(&self) -> Row {
		use FaultKind::{Conflict, Forbidden, Invalid, NotFound};
		use SameCall::{FailsAgain, MaySucceed, Unknown};
		match self {
			Self::FileUnavailable => Row::new(
				NotFound,
				"file unavailable",
				agent_code!("file_unavailable"),
				statement!("No file this call can read has that file_id."),
				FailsAgain,
			),
			Self::BindingChanged => Row::new(
				Conflict,
				"admitted Binding definition changed",
				agent_code!("binding_changed"),
				statement!("The definition of this tool changed after this Run admitted it."),
				FailsAgain,
			),
			Self::RuntimeUnavailable { gap } => {
				let text = match gap {
					RuntimeGap::NoExecutionPods => {
						"RUNTIME_UNAVAILABLE: this Deployment runs no Execution Pods"
					}
					RuntimeGap::NoIsolatedRunner => {
						"RUNTIME_UNAVAILABLE: no isolated runner configured"
					}
					RuntimeGap::NoExecutionPod => "RUNTIME_UNAVAILABLE: no Execution Pod",
					RuntimeGap::NoRunnerImage => "RUNTIME_UNAVAILABLE: no isolated runner",
					RuntimeGap::NoPodPolicy => {
						"RUNTIME_UNAVAILABLE: this process has no Scratch Space policy for Execution Pods"
					}
				};
				Row::new(
					Conflict,
					text,
					agent_code!("runtime_unavailable"),
					statement!("This Deployment runs no Execution Pod for this call."),
					FailsAgain,
				)
			}
			Self::InputUnreadable { words } => Row::new(
				Invalid,
				words.clone(),
				agent_code!("input_unreadable"),
				statement!(
					"The arguments did not read as this tool's input. The reader's words are quoted."
				),
				FailsAgain,
			)
			.quoting(QuoteAuthor::InputDecoder, words),
			Self::IdempotencyKeyNotUuid => Row::new(
				Invalid,
				"idempotency_key must be a UUID",
				agent_code!("invalid_idempotency_key"),
				statement!("idempotency_key is not a UUID."),
				FailsAgain,
			),
			Self::PatchNotText => Row::new(
				Invalid,
				"patch must be a string",
				agent_code!("invalid_patch"),
				statement!("patch is not a string."),
				FailsAgain,
			),
			Self::FileNotModelInput { media_type } => Row::new(
				Invalid,
				format!("this model cannot read {media_type} through any current route"),
				agent_code!("file_not_model_input"),
				statement!(
					"The model of this Run does not take a file of this type as input. The file's type is quoted."
				),
				FailsAgain,
			)
			.quoting(QuoteAuthor::Records, media_type),
			Self::ReferenceDocumentAsModelInput => Row::new(
				Invalid,
				"REPRESENTATION_UNAVAILABLE: a Reference Document is read as text, metadata or a page image",
				agent_code!("representation_unavailable"),
				statement!(
					"A Reference Document is read as text, metadata or a page image, not as model input."
				),
				FailsAgain,
			),
			Self::SearchStalled { source, seconds } => {
				let text = match source {
					SearchSource::ReferenceDocument => format!(
						"SEARCH_STALLED: a Reference Document did not answer within {seconds} s; retry"
					),
					SearchSource::WorkspaceFile => format!(
						"SEARCH_STALLED: a Workspace file did not answer within {seconds} s; retry"
					),
					SearchSource::Artifact => format!(
						"SEARCH_STALLED: an Artifact did not answer within {seconds} s; retry"
					),
				};
				Row::new(
					Invalid,
					text,
					agent_code!("search_stalled"),
					statement!(
						"A stored file did not answer within {seconds} s, so no results were returned.",
						seconds = *seconds
					),
					MaySucceed,
				)
			}
			Self::UnsupportedSearchScope => Row::new(
				Invalid,
				"Unsupported search scope. Use scratch, reference_documents, workspace_files or artifacts. For example, {\"scope\":\"scratch\",\"mode\":\"path\",\"query\":\"\"}.",
				agent_code!("unsupported_search_scope"),
				statement!(
					"file_search takes the scopes scratch, reference_documents, workspace_files and artifacts."
				),
				FailsAgain,
			),
			Self::NoRunModel => Row::new(
				NotFound,
				"the Run has no model",
				agent_code!("no_run_model"),
				statement!("This Run has no model recorded."),
				FailsAgain,
			),
			Self::PageImageWithByteRange => Row::new(
				Invalid,
				"a page image has no byte range",
				agent_code!("page_image_byte_range"),
				statement!("A page image takes no offset or max_bytes."),
				FailsAgain,
			),
			Self::FileChanged => Row::new(
				Conflict,
				"FILE_CHANGED",
				agent_code!("file_changed"),
				statement!("The file's content is not the content this call named or started on."),
				MaySucceed,
			),
			Self::ModelInputNeedsDigest => Row::new(
				Invalid,
				"model input requires an exact digest and no read range",
				agent_code!("model_input_needs_digest"),
				statement!(
					"model_input takes expected_digest equal to the file's digest, and no offset or max_bytes."
				),
				FailsAgain,
			),
			Self::PageImageOfOtherType => Row::new(
				Invalid,
				"PAGE_IMAGE_UNSUPPORTED: page images are drawn from PDF, DOCX, PPTX and XLSX files",
				agent_code!("page_image_unsupported"),
				statement!(
					"No page image is drawn from this file. PDF, DOCX, PPTX and XLSX files have them."
				),
				FailsAgain,
			),
			Self::ScratchPageImage => Row::new(
				Invalid,
				"PAGE_IMAGE_UNSUPPORTED: page images are drawn from Reference Documents, Workspace files and Artifacts",
				agent_code!("page_image_unsupported"),
				statement!(
					"A Scratch Space file has no page images. Reference Documents, Workspace files and Artifacts have them."
				),
				FailsAgain,
			),
			Self::InvalidReadRange => Row::new(
				Invalid,
				"INVALID_READ_RANGE",
				agent_code!("invalid_read_range"),
				statement!(
					"The read range is empty or outside the file. offset runs from 0 to the end, and max_bytes is above 0."
				),
				FailsAgain,
			),
			Self::ReadTimeLimit => Row::new(
				Invalid,
				"READ_TIME_LIMIT",
				agent_code!("read_time_limit"),
				statement!(
					"The file did not open within the read time limit. A smaller range takes less time."
				),
				MaySucceed,
			),
			Self::NotUtf8AtOffset => Row::new(
				Invalid,
				"REPRESENTATION_UNAVAILABLE_OR_INVALID_UTF8_OFFSET",
				agent_code!("not_utf8"),
				statement!("The bytes at that offset are not UTF-8 text."),
				FailsAgain,
			),
			Self::ReadBudget => Row::new(
				Invalid,
				"READ_BUDGET: max_bytes cannot contain the next UTF-8 character",
				agent_code!("read_budget"),
				statement!(
					"max_bytes is too small for the next UTF-8 character, which takes up to 4 bytes."
				),
				FailsAgain,
			),
			Self::InvalidSearchBudget => Row::new(
				Invalid,
				"INVALID_SEARCH_BUDGET",
				agent_code!("invalid_search_budget"),
				statement!(
					"limit is above 0 and query is at most 1024 bytes. Only path mode takes an empty query."
				),
				FailsAgain,
			),
			Self::InvalidScratchSearchBudget => Row::new(
				Invalid,
				"INVALID_SEARCH_BUDGET: limit must be positive and query at most 1024 bytes. Use mode path for an empty query, for example {\"mode\":\"path\",\"query\":\"\",\"limit\":20}.",
				agent_code!("invalid_search_budget"),
				statement!(
					"limit is above 0 and query is at most 1024 bytes. Only path mode takes an empty query."
				),
				FailsAgain,
			),
			Self::InvalidRegex => Row::new(
				Invalid,
				"INVALID_REGEX",
				agent_code!("invalid_regex"),
				statement!("query is not a regular expression this search accepts."),
				FailsAgain,
			),
			Self::InvalidGlob => Row::new(
				Invalid,
				"INVALID_GLOB",
				agent_code!("invalid_glob"),
				statement!("glob is not a pattern this search accepts."),
				FailsAgain,
			),
			Self::InvalidCursor => Row::new(
				Invalid,
				"INVALID_CURSOR",
				agent_code!("invalid_cursor"),
				statement!("cursor is not one that a search returned."),
				FailsAgain,
			),
			Self::StaleCursor => Row::new(
				Conflict,
				"STALE_CURSOR",
				agent_code!("stale_cursor"),
				statement!(
					"cursor belongs to another query, or the files changed after it was issued. A search without cursor starts from the first result."
				),
				FailsAgain,
			),
			Self::SearchResultTooLarge { result } => {
				let text = match result {
					OversizedResult::ConfiguredMatch => {
						"SEARCH_RESULT_LIMIT: one match exceeds the configured page budget"
					}
					OversizedResult::Match => {
						"SEARCH_RESULT_LIMIT: one match exceeds the page budget"
					}
					OversizedResult::Path => {
						"SEARCH_RESULT_LIMIT: one path exceeds the page budget"
					}
				};
				Row::new(
					Invalid,
					text,
					agent_code!("search_result_limit"),
					statement!("One result is larger than a search page holds."),
					FailsAgain,
				)
			}
			Self::SearchedFileNotUtf8 => Row::new(
				Invalid,
				"REPRESENTATION_UNAVAILABLE: invalid UTF-8",
				agent_code!("representation_unavailable"),
				statement!("The selected file is not UTF-8 text."),
				FailsAgain,
			),
			Self::SearchLineLimit => Row::new(
				Invalid,
				"SEARCH_LINE_LIMIT: select a smaller text representation",
				agent_code!("search_line_limit"),
				statement!(
					"A line of the selected file is longer than 65536 bytes, which search does not read."
				),
				FailsAgain,
			),
			Self::RunNotActive => Row::new(
				Conflict,
				"RUN_NOT_ACTIVE",
				agent_code!("run_not_active"),
				statement!("The Run is not active."),
				FailsAgain,
			),
			Self::ScratchContextChanged { moved, tool } => {
				let subject = match moved {
					Moved::WorkspaceAccess => "what the Workspace allows",
					Moved::ExecutionPod => "the Run's Execution Pod",
					Moved::PodSettings => "the Execution Pod settings",
					Moved::PodCredential => "the Execution Pod credential",
				};
				let advice = match tool.as_str() {
					"apply_patch" => {
						"The patch may already have been applied. Check the affected files before retrying."
					}
					"file_search" => "No results were returned. Submit the search again.",
					_ => "No content was returned. Submit the read again.",
				};
				let message = match moved {
					Moved::WorkspaceAccess => statement!(
						"What the Workspace allows changed while the call ran, so its result was withheld."
					),
					Moved::ExecutionPod => statement!(
						"The Run's Execution Pod changed while the call ran, so its result was withheld."
					),
					Moved::PodSettings => statement!(
						"The Execution Pod settings changed while the call ran, so its result was withheld."
					),
					Moved::PodCredential => statement!(
						"The Execution Pod credential changed while the call ran, so its result was withheld."
					),
				};
				Row::new(
					Conflict,
					format!(
						"SCRATCH_CONTEXT_CHANGED: {subject} changed while {tool} ran. {advice}"
					),
					agent_code!("scratch_context_changed"),
					message,
					MaySucceed,
				)
			}
			Self::PlacementContextChanged { what } => Row::new(
				Conflict,
				format!(
					"SCRATCH_CONTEXT_CHANGED: {what} changed while the Execution Pod was placed. Call the tool again."
				),
				agent_code!("scratch_context_changed"),
				statement!("The Run's placement changed while the Execution Pod was placed."),
				MaySucceed,
			),
			Self::SpaceChangedBeforePlacement => Row::new(
				Conflict,
				"SCRATCH_CONTEXT_CHANGED: the Run's Scratch Space was replaced before the Execution Pod was placed. Call the tool again.",
				agent_code!("scratch_context_changed"),
				statement!(
					"The Run's Scratch Space was replaced before the Execution Pod was placed."
				),
				MaySucceed,
			),
			Self::ScratchAccessDenied { check } => Row::new(
				Forbidden,
				format!("SCRATCH_ACCESS_DENIED: {check}"),
				agent_code!("scratch_access_denied"),
				statement!("The Run has no access to its Scratch Space for this call."),
				FailsAgain,
			)
			.quoting(QuoteAuthor::Records, check),
			Self::ScratchImageWithRange => Row::new(
				Invalid,
				"Scratch Space image reads do not accept text ranges",
				agent_code!("image_read_range"),
				statement!("model_input takes no offset or max_bytes."),
				FailsAgain,
			),
			Self::UnsupportedScratchImage => Row::new(
				Invalid,
				"Scratch Space file must be a supported image",
				agent_code!("unsupported_image"),
				statement!("The file is not a supported image."),
				FailsAgain,
			),
			Self::ImportKeyNotUuid => Row::new(
				Invalid,
				"Invalid idempotency_key: use a UUID and keep it for retries of this copy. Example format: 2f402ea2-6d6f-487b-a135-6b1fec5398b0.",
				agent_code!("invalid_idempotency_key"),
				statement!(
					"idempotency_key is not a UUID. A UUID looks like 2f402ea2-6d6f-487b-a135-6b1fec5398b0, and one key identifies one copy across its retries."
				),
				FailsAgain,
			),
			Self::ExpectedDigestInvalid => Row::new(
				Invalid,
				"expected_sha256 must be a SHA-256 digest in hexadecimal",
				agent_code!("invalid_expected_digest"),
				statement!("expected_sha256 is not a SHA-256 digest in hexadecimal."),
				FailsAgain,
			),
			Self::DigestMismatch { actual, expected } => {
				let words =
					format!("DIGEST_MISMATCH: the file is {actual}, not {expected}");
				Row::new(
					Invalid,
					words.clone(),
					agent_code!("digest_mismatch"),
					statement!(
						"The file's SHA-256 digest differs from expected_sha256, so it was not copied."
					),
					FailsAgain,
				)
				.quoting(QuoteAuthor::Records, &words)
			}
			Self::PreviewUnavailable => Row::new(
				Conflict,
				"PREVIEW_UNAVAILABLE",
				agent_code!("preview_unavailable"),
				statement!("This Deployment serves no Live previews."),
				FailsAgain,
			),
			Self::PreviewCommandEmpty => Row::new(
				Invalid,
				"live preview command is empty",
				agent_code!("preview_command_empty"),
				statement!("command is empty."),
				FailsAgain,
			),
			Self::PreviewPortPrivileged => Row::new(
				Invalid,
				"a Live preview must declare a non-privileged port",
				agent_code!("preview_port_privileged"),
				statement!("port is a privileged port, which a Live preview cannot declare."),
				FailsAgain,
			),
			Self::PreviewPortNotAllowed { port } => Row::new(
				Conflict,
				format!(
					"PREVIEW_PORT_NOT_ALLOWED: this Deployment admits Live previews on port {port}"
				),
				agent_code!("preview_port_not_allowed"),
				statement!(
					"This Deployment admits Live previews on one port only, which is quoted."
				),
				FailsAgain,
			)
			.quoting(QuoteAuthor::Records, &port.to_string()),
			Self::PodPlacementChanged => Row::new(
				Invalid,
				"POD_PLACEMENT_CHANGED: the Execution Pod was replaced while this call was sent, and the call did not run. Send the same call again.",
				agent_code!("pod_placement_changed"),
				statement!(
					"The Execution Pod was replaced while this call was sent, and the call did not run."
				),
				MaySucceed,
			),
			Self::PodStopped => Row::new(
				Invalid,
				"POD_UNAVAILABLE: the Execution Pod stopped before the read. Send a new read to use its current placement.",
				agent_code!("pod_stopped"),
				statement!("The Execution Pod stopped before the read, so nothing was read."),
				MaySucceed,
			),
			Self::FileReadFailed { words } => Row::new(
				Conflict,
				format!("FILE_HELPER_FAILED: {words}. The call only read, so nothing was changed."),
				agent_code!("file_helper_failed"),
				statement!("The file helper stopped while reading. A read changes nothing."),
				MaySucceed,
			)
			.quoting(QuoteAuthor::Service, words),
			Self::VolumeChangedBeforePatch => Row::new(
				Conflict,
				"SCRATCH_VOLUME_CHANGED: The Scratch Space volume changed before the patch reached it, and the patch was not applied. The current file content is what the volume holds now.",
				VOLUME_CHANGED,
				statement!(
					"The Scratch Space volume changed before the patch reached it, and the patch was not applied. The current file content is what the volume holds now."
				),
				FailsAgain,
			),
			Self::Runner {
				answer,
				code,
				words,
			} => Row::new(
				answer.kind(),
				format!("{code}: {words}. {}", answer.statement()),
				answer.code(),
				answer.statement(),
				answer.same_call(),
			)
			.quoting(QuoteAuthor::Service, words),
			Self::InvalidShellLimit { maximum_seconds } => Row::new(
				Invalid,
				"INVALID_SHELL_LIMIT",
				agent_code!("invalid_shell_limit"),
				statement!(
					"command is not empty, and timeout_seconds is between 1 and {maximum}.",
					maximum = *maximum_seconds
				),
				FailsAgain,
			),
			Self::ShellCommandTooLong { maximum_bytes } => Row::new(
				Invalid,
				format!(
					"INVALID_SHELL_LIMIT: command exceeds {maximum_bytes} bytes (Linux MAX_ARG_STRLEN is 128 KiB)"
				),
				agent_code!("invalid_shell_limit"),
				statement!(
					"command is longer than {maximum} bytes. A script file in the Scratch Space holds a longer program.",
					maximum = *maximum_bytes
				),
				FailsAgain,
			),
			Self::InvalidBackgroundOptions => Row::new(
				Invalid,
				"INVALID_BACKGROUND_OPTIONS",
				agent_code!("invalid_background_options"),
				statement!("background is for shell only, and notify_on_exit needs background."),
				FailsAgain,
			),
			Self::IdempotencyConflict => Row::new(
				Conflict,
				"IDEMPOTENCY_CONFLICT",
				agent_code!("idempotency_conflict"),
				statement!("This idempotency_key already names a different command."),
				FailsAgain,
			),
			Self::BackgroundTimeLimitRequired => Row::new(
				Invalid,
				"BACKGROUND_TIME_LIMIT_REQUIRED: provide timeout_seconds",
				agent_code!("background_time_limit_required"),
				statement!("A Background process takes timeout_seconds."),
				FailsAgain,
			),
			Self::BackgroundTimeLimitExceeded { maximum } => Row::new(
				Invalid,
				format!("{BACKGROUND_LIMIT_PREFIX}{maximum}"),
				agent_code!("background_time_limit_exceeded"),
				statement!(
					"timeout_seconds is above the Background time limit ceiling of {maximum} s.",
					maximum = *maximum
				),
				FailsAgain,
			),
			Self::CapabilitiesDisabled => Row::new(
				Conflict,
				"CAPABILITIES_DISABLED",
				agent_code!("capabilities_disabled"),
				statement!("Capability admission is turned off, so the command did not run."),
				MaySucceed,
			),
			Self::ProcessUnavailable { id } => Row::new(
				NotFound,
				format!("Background process unavailable: {id}"),
				agent_code!("process_unavailable"),
				statement!("No Background process of this Run has that ID."),
				FailsAgain,
			),
			Self::InvalidLogStream => Row::new(
				Invalid,
				"stream must be stdout or stderr",
				agent_code!("invalid_log_stream"),
				statement!("stream is stdout or stderr."),
				FailsAgain,
			),
			Self::InvalidLogLimit { maximum } => Row::new(
				Invalid,
				format!("limit must be between 1 and {maximum}"),
				agent_code!("invalid_log_limit"),
				statement!("limit is between 1 and {maximum}.", maximum = *maximum),
				FailsAgain,
			),
			Self::PodCapacityExhausted => Row::new(
				Conflict,
				"POD_CAPACITY_EXHAUSTED",
				agent_code!("pod_capacity_exhausted"),
				statement!(
					"No room for this Run's Execution Pod became free within the Deployment's limit, so the command did not run."
				),
				MaySucceed,
			),
			Self::ScratchSpaceUnavailable => Row::new(
				Conflict,
				"SCRATCH_SPACE_UNAVAILABLE",
				agent_code!("scratch_space_unavailable"),
				statement!(
					"The Run's Scratch Space cannot run commands now, or the Run's authority was revoked. The command did not run."
				),
				Unknown,
			),
			Self::PodAdmissionFailed { words } => Row::new(
				Conflict,
				format!("ADMISSION_FAILED: {words}"),
				agent_code!("admission_failed"),
				statement!(
					"No Pod was admitted for this command, so it did not run. The Runner's words are quoted."
				),
				Unknown,
			)
			.quoting(QuoteAuthor::Service, words),
			Self::SessionReset { words } => Row::new(
				Conflict,
				format!("SESSION_RESET: {words}"),
				agent_code!("session_reset"),
				statement!(
					"The Python session was reset before the cell was sent to it, so the cell did not run and the variables of earlier cells are gone."
				),
				MaySucceed,
			)
			.quoting(QuoteAuthor::Service, words),
			Self::PatchGrammar => Row::new(
				Invalid,
				"INVALID_PATCH_GRAMMAR",
				agent_code!("invalid_patch_grammar"),
				statement!("The patch is not in the patch grammar, so nothing was applied."),
				FailsAgain,
			),
			Self::DuplicatePatchPath { path } => Row::new(
				Invalid,
				"DUPLICATE_PATCH_PATH",
				agent_code!("duplicate_patch_path"),
				statement!(
					"The patch names one path more than once, so nothing was applied. The path is quoted."
				),
				FailsAgain,
			)
			.quoting(QuoteAuthor::Records, path),
			Self::PatchDeleteOnlyRequired { path } => Row::new(
				Invalid,
				format!(
					"PATCH_DELETE_ONLY_REQUIRED: {path} cannot add or modify files during a storage write hold"
				),
				agent_code!("patch_delete_only_required"),
				statement!(
					"Storage writes are held, so only a patch that deletes files can be applied. The path it would write is quoted."
				),
				MaySucceed,
			)
			.quoting(QuoteAuthor::Records, path),
			Self::BrowserUnavailable => Row::new(
				Conflict,
				"BROWSER_UNAVAILABLE: this Deployment gives Runs no browser credential",
				agent_code!("browser_unavailable"),
				statement!(
					"This Deployment gives Runs no browser credential, so the browser did not start."
				),
				FailsAgain,
			),
			Self::NotABrowserTool { name } => Row::new(
				Invalid,
				format!("{name} is not a browser tool"),
				agent_code!("not_a_browser_tool"),
				statement!("That name is not a browser tool."),
				FailsAgain,
			),
			Self::BrowserArgumentsNotObject => Row::new(
				Invalid,
				"tool arguments must be an object",
				agent_code!("invalid_arguments"),
				statement!("The arguments are not a JSON object."),
				FailsAgain,
			),
			Self::BrowserRequestInvalid { words } => Row::new(
				Invalid,
				format!("BROWSER_REQUEST_INVALID: {words}"),
				agent_code!("browser_request_invalid"),
				statement!(
					"The browser did not accept the request, so the call did not run. Its words are quoted."
				),
				FailsAgain,
			)
			.quoting(QuoteAuthor::Service, words),
			Self::AccessRefused { words } => Row::new(
				Forbidden,
				words.clone(),
				agent_code!("access_refused"),
				statement!("The Run does not have the authority this call needs."),
				FailsAgain,
			)
			.quoting(QuoteAuthor::Records, words),
			Self::NotFoundElsewhere { words } => Row::new(
				NotFound,
				words.clone(),
				agent_code!("not_found"),
				statement!(
					"Something this call named does not exist, or is not visible to this Run."
				),
				FailsAgain,
			)
			.quoting(QuoteAuthor::Records, words),
			Self::ConflictElsewhere { words } => Row::new(
				Conflict,
				words.clone(),
				agent_code!("conflict"),
				statement!("The call did not fit the current state. The reason is quoted."),
				Unknown,
			)
			.quoting(QuoteAuthor::Records, words),
			Self::InvalidElsewhere { words } => Row::new(
				Invalid,
				words.clone(),
				agent_code!("invalid_input"),
				statement!("The arguments were not accepted. The reason is quoted."),
				FailsAgain,
			)
			.quoting(QuoteAuthor::Records, words),
			Self::Unclassified { words } => Row::new(
				Conflict,
				words.clone(),
				agent_code!("pod_reported_error"),
				statement!("The call did not succeed. The reason given is quoted."),
				Unknown,
			)
			.quoting(QuoteAuthor::Records, words),
		}
	}

	pub fn kind(&self) -> FaultKind {
		self.row().kind
	}

	/// The refusal a receipt or an error names.
	pub fn refusal(self) -> ReceiptRefusal {
		ReceiptRefusal::Pod(PodCause::Refused(self))
	}
}

/// How a call ended after it may have changed something. No error carries one: a tool
/// returns [`PodEnd::receipt`], which says `failed` or `uncertain`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PodEnd {
	VolumeChangedAfterPatch,
	PatchClaimChanged,
	PatchPartlyApplied,
	PatchReceiptMissing,
	CommandTimedOut {
		limit_seconds: u64,
	},
	ExecutionUnverified,
	PythonRaised,
	PythonSessionEnded,
	PodInterrupted,
	CommandCancelled,
	AuthorityWithdrawn,
	BrowserError {
		code: String,
		words: String,
	},
	BrowserReportedError,
	/// The file helper stopped during a patch.
	PatchHelperFailed {
		words: String,
	},
	/// The Scratch Space filled during a patch.
	PatchDiskFull {
		words: String,
	},
	/// The file helper stopped during a chunked file write. The file takes its name with
	/// the last chunk only, so whether it did is not known.
	WriteHelperFailed {
		words: String,
	},
	/// The Scratch Space filled during a chunked file write.
	WriteDiskFull {
		words: String,
	},
	/// A Live preview start whose preview is not serving: the Web server never accepted
	/// connections, or the preview was stopped while it started.
	PreviewNotServing {
		stop_reason: String,
		startup_log: String,
	},
	/// The call ran, and then its result could not be recorded or disclosed.
	ResultWithheld {
		words: String,
	},
	/// The Python session answered a cell with an error of its own, not the cell's.
	PythonSessionError {
		words: String,
	},
}

/// What became of a call that may have changed something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndStatus {
	Failed,
	Uncertain,
}

impl PodEnd {
	fn row(&self) -> Row {
		use FaultKind::{Conflict, Forbidden, Invalid};
		use SameCall::{FailsAgain, MaySucceed, Unknown};
		match self {
			Self::VolumeChangedAfterPatch => Row::new(
				Conflict,
				"SCRATCH_VOLUME_CHANGED: The Scratch Space volume changed after the patch was sent. The current file content is what the volume holds now.",
				VOLUME_CHANGED,
				statement!(
					"The Scratch Space volume changed after the patch was sent. The current file content is what the volume holds now."
				),
				Unknown,
			),
			Self::PatchClaimChanged => Row::new(
				Conflict,
				"PATCH_CLAIM_CHANGED",
				agent_code!("patch_claim_changed"),
				statement!(
					"The pending claim of this idempotency_key changed while the patch ran, so its result was not recorded."
				),
				Unknown,
			),
			Self::PatchPartlyApplied => Row::new(
				Conflict,
				"PATCH_OUTCOME_UNCERTAIN: The helper stopped while applying this patch. The files it names may be partly changed.",
				agent_code!("patch_outcome_uncertain"),
				statement!(
					"The helper stopped while applying this patch. The files it names may be partly changed."
				),
				FailsAgain,
			),
			Self::PatchReceiptMissing => Row::new(
				Conflict,
				"PATCH_OUTCOME_UNCERTAIN: The volume holds no receipt of this patch. Whether it was applied is not known.",
				agent_code!("patch_outcome_uncertain"),
				statement!(
					"The volume holds no receipt of this patch. Whether it was applied is not known."
				),
				FailsAgain,
			),
			Self::CommandTimedOut { limit_seconds } => Row::new(
				Invalid,
				COMMAND_TIMED_OUT,
				agent_code!("command_timed_out"),
				statement!(
					"The command was stopped at its {seconds} s time limit. What it wrote to the Scratch Space is kept.",
					seconds = *limit_seconds
				),
				FailsAgain,
			),
			Self::ExecutionUnverified => Row::new(
				Conflict,
				"EXECUTION_UNVERIFIED",
				agent_code!("execution_unverified"),
				statement!(
					"The command's result was not saved, so its effects are unknown. The Scratch Space shows what it changed there."
				),
				Unknown,
			),
			Self::PythonRaised => Row::new(
				Invalid,
				"PYTHON_ERROR",
				agent_code!("python_error"),
				statement!("The cell raised an exception. The traceback is in the quoted output."),
				Unknown,
			),
			Self::PythonSessionEnded => Row::new(
				Conflict,
				"PYTHON_SESSION_ENDED",
				agent_code!("python_session_ended"),
				statement!(
					"The Python interpreter ended before the cell finished, and its variables are gone."
				),
				Unknown,
			),
			Self::PodInterrupted => Row::new(
				Conflict,
				"POD_INTERRUPTED",
				agent_code!("pod_interrupted"),
				statement!(
					"The Execution Pod was replaced while the command was in flight, so its effects are unknown."
				),
				Unknown,
			),
			Self::CommandCancelled => Row::new(
				Conflict,
				"CANCELLED",
				agent_code!("command_cancelled"),
				statement!("The command was cancelled."),
				MaySucceed,
			),
			Self::AuthorityWithdrawn => Row::new(
				Forbidden,
				AUTHORITY_WITHDRAWN,
				agent_code!("authority_withdrawn"),
				statement!("The Run's authority for this command was withdrawn."),
				FailsAgain,
			),
			Self::BrowserError { code, words } => Row::new(
				Invalid,
				format!("BROWSER_ERROR: {code}: {words}"),
				agent_code!("browser_error"),
				statement!("The browser call did not succeed. The Runner's words are quoted."),
				Unknown,
			)
			.quoting(QuoteAuthor::Service, words),
			Self::BrowserReportedError => Row::new(
				Invalid,
				"browser_tool_error",
				agent_code!("browser_tool_error"),
				statement!("The browser reported an error, which is quoted with the page's text."),
				Unknown,
			),
			Self::PatchHelperFailed { words } => Row::new(
				Conflict,
				format!("FILE_HELPER_FAILED: {words}"),
				agent_code!("patch_helper_failed"),
				statement!(
					"The file helper stopped while applying this patch. The files it names may be partly changed."
				),
				MaySucceed,
			)
			.quoting(QuoteAuthor::Service, words),
			Self::PatchDiskFull { words } => Row::new(
				Invalid,
				format!("SCRATCH_DISK_FULL: {words}"),
				agent_code!("scratch_disk_full"),
				statement!(
					"The Scratch Space is full, so the patch did not finish. The files it names may be partly changed."
				),
				MaySucceed,
			)
			.quoting(QuoteAuthor::Service, words),
			Self::WriteHelperFailed { words } => Row::new(
				Conflict,
				format!("FILE_HELPER_FAILED: {words}"),
				agent_code!("write_helper_failed"),
				statement!(
					"The file helper stopped while writing this file. The path may or may not hold the new content."
				),
				MaySucceed,
			)
			.quoting(QuoteAuthor::Service, words),
			Self::WriteDiskFull { words } => Row::new(
				Invalid,
				format!("SCRATCH_DISK_FULL: {words}"),
				agent_code!("scratch_disk_full"),
				statement!("The Scratch Space is full, so the file write did not finish."),
				MaySucceed,
			)
			.quoting(QuoteAuthor::Service, words),
			Self::PreviewNotServing {
				stop_reason,
				startup_log,
			} => Row::new(
				Conflict,
				format!("PREVIEW_NOT_SERVING: {stop_reason}"),
				agent_code!("preview_not_serving"),
				statement!(
					"The Live preview is not serving. Its command may have run. The stop reason and the end of its startup log are quoted."
				),
				MaySucceed,
			)
			.quoting(
				QuoteAuthor::Service,
				&format!("stop_reason: {stop_reason}\n{startup_log}"),
			),
			Self::ResultWithheld { words } => Row::new(
				Conflict,
				words.clone(),
				agent_code!("result_withheld"),
				statement!(
					"The call ran, but its result could not be recorded or shown. The reason is quoted."
				),
				Unknown,
			)
			.quoting(QuoteAuthor::Records, words),
			Self::PythonSessionError { words } => Row::new(
				Invalid,
				words.clone(),
				agent_code!("python_session_error"),
				statement!("The Python session did not complete the cell. Its words are quoted."),
				Unknown,
			)
			.quoting(QuoteAuthor::Service, words),
		}
	}

	pub fn status(&self) -> EndStatus {
		match self {
			Self::CommandTimedOut { .. }
			| Self::PythonRaised
			| Self::PythonSessionEnded
			| Self::PythonSessionError { .. }
			| Self::CommandCancelled
			| Self::BrowserError { .. }
			| Self::BrowserReportedError
			| Self::PatchDiskFull { .. }
			| Self::WriteDiskFull { .. }
			| Self::PreviewNotServing { .. } => EndStatus::Failed,
			Self::VolumeChangedAfterPatch
			| Self::PatchClaimChanged
			| Self::PatchPartlyApplied
			| Self::PatchReceiptMissing
			| Self::ExecutionUnverified
			| Self::PodInterrupted
			| Self::AuthorityWithdrawn
			| Self::PatchHelperFailed { .. }
			| Self::WriteHelperFailed { .. }
			| Self::ResultWithheld { .. } => EndStatus::Uncertain,
		}
	}

	/// The kind of the receipt's `error`, as HTTP answers it.
	pub fn kind(&self) -> FaultKind {
		self.row().kind
	}

	/// The sentence of the receipt's `error`.
	pub fn sentence(&self) -> String {
		self.row().text
	}

	/// The receipt a tool call that ended this way returns. Its `error` is what people and
	/// the HTTP API read.
	pub fn receipt(&self, operation_id: &str) -> Value {
		let status = match self.status() {
			EndStatus::Failed => "failed",
			EndStatus::Uncertain => "uncertain",
		};
		let row = self.row();
		json!({
			"operation_id": operation_id,
			"status": status,
			"error": CapabilityError::message(row.kind.status(), &row.text),
			"refusal": ReceiptRefusal::Pod(PodCause::Ended(self.clone())),
		})
	}
}

/// Why a call of this family did not succeed, as a receipt names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PodCause {
	/// Nothing ran.
	Refused(PodFault),
	/// The call may have changed something.
	Ended(PodEnd),
}

impl PodCause {
	/// The cause of an error code that a stored operation or a blocked receipt carries.
	/// `words` is the message beside the code.
	fn of_code(code: &str, words: &str, details: Option<&Value>) -> Self {
		let words = words.to_owned();
		if let Some(answer) = RunnerAnswer::of_code(code) {
			return Self::Refused(PodFault::Runner {
				answer,
				code: code.to_owned(),
				words,
			});
		}
		let ended = match code {
			COMMAND_TIMED_OUT => PodEnd::CommandTimedOut {
				limit_seconds: details
					.and_then(|details| details["limit_seconds"].as_u64())
					.unwrap_or_default(),
			},
			"EXECUTION_UNVERIFIED" => PodEnd::ExecutionUnverified,
			"PYTHON_ERROR" => PodEnd::PythonRaised,
			"PYTHON_SESSION_ENDED" => PodEnd::PythonSessionEnded,
			"POD_INTERRUPTED" => PodEnd::PodInterrupted,
			"CANCELLED" => PodEnd::CommandCancelled,
			AUTHORITY_WITHDRAWN => PodEnd::AuthorityWithdrawn,
			"PYTHON_SESSION_ERROR" => PodEnd::PythonSessionError { words },
			other => {
				return Self::Refused(match other {
					"RUN_NOT_ACTIVE" => PodFault::RunNotActive,
					"CAPABILITIES_DISABLED" => PodFault::CapabilitiesDisabled,
					"POD_CAPACITY_EXHAUSTED" => PodFault::PodCapacityExhausted,
					"SCRATCH_SPACE_UNAVAILABLE" => PodFault::ScratchSpaceUnavailable,
					"ADMISSION_FAILED" => PodFault::PodAdmissionFailed { words },
					"SESSION_RESET" => PodFault::SessionReset { words },
					"POD_PLACEMENT_CHANGED" => PodFault::PodPlacementChanged,
					"SCRATCH_ACCESS_DENIED" => PodFault::ScratchAccessDenied { check: words },
					"FORBIDDEN" => PodFault::AccessRefused { words },
					"NOT_FOUND" => PodFault::NotFoundElsewhere { words },
					"CONFLICT" => PodFault::ConflictElsewhere { words },
					"INVALID_INPUT" => PodFault::InvalidElsewhere { words },
					_ => PodFault::Unclassified { words },
				});
			}
		};
		Self::Ended(ended)
	}

	fn row(&self) -> Row {
		match self {
			Self::Refused(fault) => fault.row(),
			Self::Ended(end) => end.row(),
		}
	}
}

fn explanation(row: Row) -> Explanation {
	let explanation = Explanation::new(row.code, row.message, row.same_call);
	match row.quote {
		Some(quote) => explanation.quoting(quote),
		None => explanation,
	}
}

impl fmt::Display for PodFault {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.row().text)
	}
}

impl Explain for PodFault {
	fn explain(&self) -> Explanation {
		explanation(self.row())
	}
}

impl PodCause {
	/// Whether the Deployment did not serve a call that ran nothing.
	pub(crate) fn outage(&self) -> bool {
		match self {
			Self::Refused(fault) => fault.outage(),
			Self::Ended(_) => false,
		}
	}
}

impl ReceiptRefusal {
	/// The typed fault a refusal of this family carries.
	pub fn pod_fault(&self) -> Option<&PodFault> {
		match self {
			Self::Pod(PodCause::Refused(fault)) => Some(fault),
			Self::Pod(PodCause::Ended(_))
			| Self::Work(_)
			| Self::Collections(_)
			| Self::Knowledge(_)
			| Self::Outside(_)
			| Self::Admission(_)
			| Self::Arguments(_) => None,
		}
	}
}

impl fmt::Display for PodEnd {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.row().text)
	}
}

impl Explain for PodEnd {
	fn explain(&self) -> Explanation {
		explanation(self.row())
	}
}

impl Explain for PodCause {
	fn explain(&self) -> Explanation {
		explanation(self.row())
	}
}

/// Nothing ran, so the harness answers the call as `rejected`.
impl From<PodFault> for crate::Error {
	fn from(fault: PodFault) -> Self {
		Self::ToolRefused(Box::new(fault.refusal()))
	}
}

/// Whether a stored `apply_patch` result says the files may differ from what was read before
/// it (#2188): the patch did not succeed after it was sent, its outcome is unknown, or the
/// volume that held the files was replaced.
pub fn files_may_differ(result: &Value) -> bool {
	let Some(recorded) = Recorded::read(result) else {
		return false;
	};
	if recorded.code() == Some(VOLUME_CHANGED.as_str()) {
		return true;
	}
	match recorded.status() {
		AgentStatus::Failed | AgentStatus::Uncertain => true,
		AgentStatus::Done | AgentStatus::Waiting | AgentStatus::Rejected => false,
	}
}

/// Whether [`result_of`] reads the receipts of `tool`.
pub const fn covers(tool: BuiltinTool) -> bool {
	matches!(
		tool,
		BuiltinTool::Shell
			| BuiltinTool::ShellPoll
			| BuiltinTool::ShellCancel
			| BuiltinTool::CodeInterpreter
			| BuiltinTool::PythonPoll
			| BuiltinTool::PythonCancel
			| BuiltinTool::ProcessList
			| BuiltinTool::ProcessLog
			| BuiltinTool::ProcessStop
			| BuiltinTool::FileRead
			| BuiltinTool::FileSearch
			| BuiltinTool::FileImport
			| BuiltinTool::ApplyPatch
			| BuiltinTool::LivePreviewStart
			| BuiltinTool::LivePreviewStop
			| BuiltinTool::BrowserNavigate
			| BuiltinTool::BrowserNavigateBack
			| BuiltinTool::BrowserSnapshot
			| BuiltinTool::BrowserClick
			| BuiltinTool::BrowserType
			| BuiltinTool::BrowserFillForm
			| BuiltinTool::BrowserPressKey
			| BuiltinTool::BrowserSelectOption
			| BuiltinTool::BrowserHover
			| BuiltinTool::BrowserDrag
			| BuiltinTool::BrowserFileUpload
			| BuiltinTool::BrowserHandleDialog
			| BuiltinTool::BrowserWaitFor
			| BuiltinTool::BrowserTabs
			| BuiltinTool::BrowserTakeScreenshot
			| BuiltinTool::BrowserClose
	)
}

/// The built-in tools that are a way forward from `code`. A Run is told only of those it has.
pub fn ways(code: AgentCode) -> &'static [BuiltinTool] {
	match code.as_str() {
		"command_not_found" | "not_background" | "process_unavailable" => {
			&[BuiltinTool::ProcessList]
		}
		"command_conflict" => &[BuiltinTool::ShellPoll],
		"scratch_disk_full" | "python_unavailable" => &[BuiltinTool::Shell],
		"file_not_model_input" => &[BuiltinTool::FileImport],
		_ => &[],
	}
}

/// Whether a stored operation or a blocked receipt says that something ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ran {
	No,
	Yes,
	Unknown,
}

/// The result an Agent reads for a receipt of `tool`.
///
/// An operation's stored error names a closed code, which gives its cause. The rest of
/// the receipt, such as a command's output, is quoted so that it is not lost.
pub fn result_of(tool: BuiltinTool, receipt: Value, replay_safe: bool) -> AgentResult {
	if let Some(result) = ReceiptRefusal::result(&receipt) {
		return result;
	}
	let status = receipt.get("status").and_then(Value::as_str);
	let browser_error = ["is_error", "isError"]
		.iter()
		.any(|key| receipt.get(key) == Some(&Value::Bool(true)));
	let error = receipt.get("error").filter(|error| !error.is_null());
	if !browser_error
		&& error.is_none()
		&& !matches!(status, Some("blocked" | "refused" | "uncertain"))
	{
		return AgentResult::Done { data: receipt };
	}
	let cause = if browser_error {
		PodCause::Ended(PodEnd::BrowserReportedError)
	} else {
		match error {
			Some(Value::String(words)) => PodCause::Refused(PodFault::Unclassified {
				words: words.clone(),
			}),
			Some(error) => PodCause::of_code(
				error["code"].as_str().unwrap_or_default(),
				error["message"].as_str().unwrap_or_default(),
				error.get("details"),
			),
			None if status == Some("uncertain") => PodCause::Ended(PodEnd::ExecutionUnverified),
			None => PodCause::Refused(PodFault::Unclassified {
				words: receipt["reason"].as_str().unwrap_or_default().to_owned(),
			}),
		}
	};
	// A receipt that does not say whether anything ran leaves a call that is not
	// replay-safe unknown.
	let unsaid = if replay_safe { Ran::Yes } else { Ran::Unknown };
	let ran = match status {
		Some("uncertain") => Ran::Unknown,
		Some("refused") if receipt.get(PART_COMMITTED) == Some(&Value::Bool(true)) => Ran::Yes,
		Some("refused") => Ran::No,
		Some("blocked") => unsaid,
		_ => match receipt
			.get("effects_may_have_occurred")
			.and_then(Value::as_bool)
		{
			Some(false) => Ran::No,
			Some(true) => Ran::Yes,
			None => unsaid,
		},
	};
	let mut data = receipt;
	if let Some(fields) = data.as_object_mut() {
		fields.remove("error");
	}
	let author = ToolName::parse(tool.name())
		.map_or(QuoteAuthor::Records, |name| QuoteAuthor::Tool { name });
	let explanation = cause
		.explain()
		.quoting(Quote::new(author, data.to_string()));
	match ran {
		Ran::No => AgentResult::rejected(&explanation),
		Ran::Yes => AgentResult::failed(&explanation, true),
		Ran::Unknown => AgentResult::uncertain(&explanation),
	}
}

#[cfg(test)]
mod tests;
