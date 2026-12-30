//! The code and words of every fault of this family are pinned here (#2199). A change to one
//! is a change to what an Agent, the repeat guard or a person reads.

use super::*;
use rstest::rstest;

const FAILS: SameCall = SameCall::FailsAgain;
const MAY: SameCall = SameCall::MaySucceed;
const UNKNOWN: SameCall = SameCall::Unknown;

fn quoted(explanation: &Explanation) -> Vec<(QuoteAuthor, &str)> {
	explanation
		.quotes()
		.iter()
		.map(|quote| (quote.author().clone(), quote.text()))
		.collect()
}

fn words() -> String {
	"words".into()
}

#[rstest]
#[case(
	PodFault::NoTaskLayer { task: Uuid::nil() },
	FaultKind::NotFound, "no_task_layer",
	"Task 00000000-0000-0000-0000-000000000000 has no Task Layer in this Scratch Space; it has written nothing here.",
	"Task 00000000-0000-0000-0000-000000000000 has no Task Layer in this Scratch Space. It has written nothing here so far.",
	MAY
)]
#[case(
	PodFault::NoSavedTree { task: Uuid::nil(), reason: "The volume is missing.".into() },
	FaultKind::NotFound, "no_saved_tree",
	"The volume is missing. No saved tree is readable for Task 00000000-0000-0000-0000-000000000000.",
	"No saved tree of Task 00000000-0000-0000-0000-000000000000 is readable. What happened to its volume is quoted.",
	FAILS
)]
#[case(
	PodFault::ReferenceUnavailable { path: "a.md".into() },
	FaultKind::NotFound, "reference_unavailable", "reference unavailable: a.md",
	"The Reference record behind this file can no longer be used.", FAILS
)]
#[case(
	PodFault::FileUnavailable,
	FaultKind::NotFound,
	"file_unavailable",
	"file unavailable",
	"No file this call can read has that file_id.",
	FAILS
)]
#[case(
	PodFault::RetiredFileTool { name: "file_write".into() },
	FaultKind::NotFound, "retired_tool", "retired file tool: file_write",
	"This file tool is retired.", FAILS
)]
#[case(
	PodFault::BindingChanged,
	FaultKind::Conflict,
	"binding_changed",
	"admitted Binding definition changed",
	"The definition of this tool changed after this Run admitted it.",
	FAILS
)]
#[case(
	PodFault::RuntimeUnavailable { gap: RuntimeGap::NoExecutionPods },
	FaultKind::Conflict, "runtime_unavailable",
	"RUNTIME_UNAVAILABLE: this Deployment runs no Execution Pods",
	"This Deployment runs no Execution Pod for this call.", FAILS
)]
#[case(
	PodFault::RuntimeUnavailable { gap: RuntimeGap::NoIsolatedRunner },
	FaultKind::Conflict, "runtime_unavailable",
	"RUNTIME_UNAVAILABLE: no isolated runner configured",
	"This Deployment runs no Execution Pod for this call.", FAILS
)]
#[case(
	PodFault::RuntimeUnavailable { gap: RuntimeGap::NoExecutionPod },
	FaultKind::Conflict, "runtime_unavailable", "RUNTIME_UNAVAILABLE: no Execution Pod",
	"This Deployment runs no Execution Pod for this call.", FAILS
)]
#[case(
	PodFault::RuntimeUnavailable { gap: RuntimeGap::NoRunnerImage },
	FaultKind::Conflict, "runtime_unavailable", "RUNTIME_UNAVAILABLE: no isolated runner",
	"This Deployment runs no Execution Pod for this call.", FAILS
)]
#[case(
	PodFault::RuntimeUnavailable { gap: RuntimeGap::NoPodPolicy },
	FaultKind::Conflict, "runtime_unavailable",
	"RUNTIME_UNAVAILABLE: this process has no Scratch Space policy for Execution Pods",
	"This Deployment runs no Execution Pod for this call.", FAILS
)]
#[case(
	PodFault::InputUnreadable { words: words() }, FaultKind::Invalid, "input_unreadable",
	"words", "The arguments did not read as this tool's input. The reader's words are quoted.",
	FAILS
)]
#[case(
	PodFault::IdempotencyKeyNotUuid,
	FaultKind::Invalid,
	"invalid_idempotency_key",
	"idempotency_key must be a UUID",
	"idempotency_key is not a UUID.",
	FAILS
)]
#[case(
	PodFault::PatchNotText,
	FaultKind::Invalid,
	"invalid_patch",
	"patch must be a string",
	"patch is not a string.",
	FAILS
)]
#[case(
	PodFault::NoScratchTree { name: "file_read".into() },
	FaultKind::Invalid, "no_scratch_tree", "file_read reads no Scratch Space tree",
	"This tool reads no Scratch Space tree.", FAILS
)]
#[case(
	PodFault::AttachmentSelectorNotAlone,
	FaultKind::Invalid,
	"attachment_selector_not_alone",
	"provide only the attachment_id selector",
	"A call with attachment_id takes no file_id, scope, path or drive.",
	FAILS
)]
#[case(
	PodFault::AttachmentNeedsPageImage,
	FaultKind::Invalid,
	"attachment_needs_page_image",
	"use page_image to open an attachment by location",
	"A file named by attachment_id opens only with representation page_image.",
	FAILS
)]
#[case(
	PodFault::AttachmentNotModelInput { media_type: "application/json".into() },
	FaultKind::Invalid,
	"attachment_not_model_input",
	"this model cannot read application/json through any current route",
	"The model of this Run does not take a file of this type as input. The file's type is quoted.",
	FAILS
)]
#[case(
	PodFault::ReferenceDocumentAsModelInput,
	FaultKind::Invalid,
	"representation_unavailable",
	"REPRESENTATION_UNAVAILABLE: a Reference Document is read as text, metadata or a page image",
	"A Reference Document is read as text, metadata or a page image, not as model input.",
	FAILS
)]
#[case(
	PodFault::SearchStalled { source: SearchSource::ReferenceDocument, seconds: 30 },
	FaultKind::Invalid, "search_stalled",
	"SEARCH_STALLED: a Reference Document did not answer within 30 s; retry",
	"A stored file did not answer within 30 s, so no results were returned.", MAY
)]
#[case(
	PodFault::SearchStalled { source: SearchSource::ReferenceFile, seconds: 30 },
	FaultKind::Invalid, "search_stalled",
	"SEARCH_STALLED: a Reference file did not answer within 30 s; retry",
	"A stored file did not answer within 30 s, so no results were returned.", MAY
)]
#[case(
	PodFault::UnsupportedSearchScope,
	FaultKind::Invalid,
	"unsupported_search_scope",
	"Unsupported search scope. Use scratch, references or reference_documents. For example, {\"scope\":\"scratch\",\"mode\":\"path\",\"query\":\"\"}.",
	"file_search takes the scopes scratch, references, reference_documents and drive.",
	FAILS
)]
#[case(
	PodFault::NoRunModel,
	FaultKind::NotFound,
	"no_run_model",
	"the Run has no model",
	"This Run has no model recorded.",
	FAILS
)]
#[case(
	PodFault::PageImageWithByteRange,
	FaultKind::Invalid,
	"page_image_byte_range",
	"a page image has no byte range",
	"A page image takes no offset or max_bytes.",
	FAILS
)]
#[case(
	PodFault::FileChanged,
	FaultKind::Conflict,
	"file_changed",
	"FILE_CHANGED",
	"The file's content is not the content this call named or started on.",
	MAY
)]
#[case(
	PodFault::ModelInputNeedsDigest,
	FaultKind::Invalid,
	"model_input_needs_digest",
	"model input requires an exact digest and no read range",
	"model_input takes expected_digest equal to the file's digest, and no offset or max_bytes.",
	FAILS
)]
#[case(
	PodFault::PageImageFromOtherSource,
	FaultKind::Invalid,
	"page_image_unsupported",
	"PAGE_IMAGE_UNSUPPORTED: page images are drawn from Reference files",
	"No page image is drawn from this file. PDF, DOCX, PPTX and XLSX Reference files have them.",
	FAILS
)]
#[case(
	PodFault::ScratchPageImage,
	FaultKind::Invalid,
	"page_image_unsupported",
	"PAGE_IMAGE_UNSUPPORTED: page images are drawn from Thread Attachments, Drive Files, Reference files and Reference Documents",
	"A Scratch Space file has no page images. Thread Attachments, Drive Files, Reference files and Reference Documents have them.",
	FAILS
)]
#[case(
	PodFault::InvalidReadRange,
	FaultKind::Invalid,
	"invalid_read_range",
	"INVALID_READ_RANGE",
	"The read range is empty or outside the file. offset runs from 0 to the end, and max_bytes is above 0.",
	FAILS
)]
#[case(
	PodFault::ReadTimeLimit,
	FaultKind::Invalid,
	"read_time_limit",
	"READ_TIME_LIMIT",
	"The file did not open within the read time limit. A smaller range takes less time.",
	MAY
)]
#[case(
	PodFault::NotUtf8AtOffset,
	FaultKind::Invalid,
	"not_utf8",
	"REPRESENTATION_UNAVAILABLE_OR_INVALID_UTF8_OFFSET",
	"The bytes at that offset are not UTF-8 text.",
	FAILS
)]
#[case(
	PodFault::ReadBudget,
	FaultKind::Invalid,
	"read_budget",
	"READ_BUDGET: max_bytes cannot contain the next UTF-8 character",
	"max_bytes is too small for the next UTF-8 character, which takes up to 4 bytes.",
	FAILS
)]
#[case(
	PodFault::InvalidSearchBudget,
	FaultKind::Invalid,
	"invalid_search_budget",
	"INVALID_SEARCH_BUDGET",
	"limit is above 0 and query is at most 1024 bytes. Only path mode takes an empty query.",
	FAILS
)]
#[case(
	PodFault::InvalidScratchSearchBudget,
	FaultKind::Invalid,
	"invalid_search_budget",
	"INVALID_SEARCH_BUDGET: limit must be positive and query at most 1024 bytes. Use mode path for an empty query, for example {\"mode\":\"path\",\"query\":\"\",\"limit\":20}.",
	"limit is above 0 and query is at most 1024 bytes. Only path mode takes an empty query.",
	FAILS
)]
#[case(
	PodFault::InvalidRegex,
	FaultKind::Invalid,
	"invalid_regex",
	"INVALID_REGEX",
	"query is not a regular expression this search accepts.",
	FAILS
)]
#[case(
	PodFault::InvalidGlob,
	FaultKind::Invalid,
	"invalid_glob",
	"INVALID_GLOB",
	"glob is not a pattern this search accepts.",
	FAILS
)]
#[case(
	PodFault::InvalidCursor,
	FaultKind::Invalid,
	"invalid_cursor",
	"INVALID_CURSOR",
	"cursor is not one that a search returned.",
	FAILS
)]
#[case(
	PodFault::StaleCursor,
	FaultKind::Conflict,
	"stale_cursor",
	"STALE_CURSOR",
	"cursor belongs to another query, or the files changed after it was issued. A search without cursor starts from the first result.",
	FAILS
)]
#[case(
	PodFault::SearchResultTooLarge { result: OversizedResult::ConfiguredMatch },
	FaultKind::Invalid, "search_result_limit",
	"SEARCH_RESULT_LIMIT: one match exceeds the configured page budget",
	"One result is larger than a search page holds.", FAILS
)]
#[case(
	PodFault::SearchResultTooLarge { result: OversizedResult::Match },
	FaultKind::Invalid, "search_result_limit",
	"SEARCH_RESULT_LIMIT: one match exceeds the page budget",
	"One result is larger than a search page holds.", FAILS
)]
#[case(
	PodFault::SearchResultTooLarge { result: OversizedResult::Path },
	FaultKind::Invalid, "search_result_limit",
	"SEARCH_RESULT_LIMIT: one path exceeds the page budget",
	"One result is larger than a search page holds.", FAILS
)]
#[case(
	PodFault::SearchedFileNotUtf8,
	FaultKind::Invalid,
	"representation_unavailable",
	"REPRESENTATION_UNAVAILABLE: invalid UTF-8",
	"The selected file is not UTF-8 text.",
	FAILS
)]
#[case(
	PodFault::SearchLineLimit,
	FaultKind::Invalid,
	"search_line_limit",
	"SEARCH_LINE_LIMIT: select a smaller text representation",
	"A line of the selected file is longer than 65536 bytes, which search does not read.",
	FAILS
)]
#[case(
	PodFault::MessageFileIndex,
	FaultKind::Invalid,
	"message_file_index",
	"message file index out of range",
	"The message names no attached file at that position.",
	FAILS
)]
#[case(
	PodFault::RunNotActive,
	FaultKind::Conflict,
	"run_not_active",
	"RUN_NOT_ACTIVE",
	"The Run is not active.",
	FAILS
)]
#[case(
	PodFault::PlacementContextChanged { what: "the wipe generation".into() },
	FaultKind::Conflict, "scratch_context_changed",
	"SCRATCH_CONTEXT_CHANGED: the wipe generation changed while the Task Pod was placed. Call the tool again.",
	"The Run's placement changed while the Task Pod was placed.", MAY
)]
#[case(
	PodFault::SpaceChangedBeforePlacement,
	FaultKind::Conflict,
	"scratch_context_changed",
	"SCRATCH_CONTEXT_CHANGED: the Run's Scratch Space or its wipe generation changed before the Task Pod was placed. Call the tool again.",
	"The Run's Scratch Space or its wipe generation changed before the Task Pod was placed.",
	MAY
)]
#[case(
	PodFault::ScratchAccessDenied { check: words() }, FaultKind::Forbidden,
	"scratch_access_denied", "SCRATCH_ACCESS_DENIED: words",
	"The Run has no access to its Scratch Space for this call.", FAILS
)]
#[case(
	PodFault::ScratchImageWithRange,
	FaultKind::Invalid,
	"image_read_range",
	"Scratch Space image reads do not accept text ranges",
	"model_input takes no offset or max_bytes.",
	FAILS
)]
#[case(
	PodFault::UnsupportedScratchImage,
	FaultKind::Invalid,
	"unsupported_image",
	"Scratch Space file must be a supported image",
	"The file is not a supported image.",
	FAILS
)]
#[case(
	PodFault::CopyWouldDisclose,
	FaultKind::Conflict,
	"copy_would_disclose",
	"copy_would_disclose",
	"The attachment was not copied because some Scratch Space readers may lack access to it. In a Thread read, kind=attachment and representation=metadata select only the metadata for the given id.",
	FAILS
)]
#[case(
	PodFault::AttachmentIdInvalid,
	FaultKind::Invalid,
	"invalid_attachment_id",
	"invalid attachment id",
	"id is not an attachment UUID.",
	FAILS
)]
#[case(
	PodFault::AttachmentCopyKeyNotUuid,
	FaultKind::Invalid,
	"invalid_idempotency_key",
	"Invalid idempotency_key: use a UUID and keep it for retries of this copy. Example format: 2f402ea2-6d6f-487b-a135-6b1fec5398b0.",
	"idempotency_key is not a UUID. A UUID looks like 2f402ea2-6d6f-487b-a135-6b1fec5398b0, and one key identifies one copy across its retries.",
	FAILS
)]
#[case(
	PodFault::AttachmentFilenameMissing,
	FaultKind::Invalid,
	"attachment_filename_missing",
	"attachment filename is required",
	"The attachment has no filename, and the call gives no path.",
	FAILS
)]
#[case(
	PodFault::CopyOutsideTaskLayer { directory: "threads/t/".into() },
	FaultKind::Invalid,
	"copy_outside_task_layer",
	"Import team files below the receiving Task Layer's Thread directory.",
	"A team file is copied only below the receiving Task Layer's Thread directory, which is quoted. path is outside it.",
	FAILS
)]
#[case(
	PodFault::ExpectedDigestInvalid,
	FaultKind::Invalid,
	"invalid_expected_digest",
	"expected_sha256 must be a SHA-256 digest in hexadecimal",
	"expected_sha256 is not a SHA-256 digest in hexadecimal.",
	FAILS
)]
#[case(
	PodFault::AttachmentDigestMismatch { actual: "a".into(), expected: "b".into() },
	FaultKind::Invalid,
	"attachment_digest_mismatch",
	"ATTACHMENT_DIGEST_MISMATCH: the attachment is a, not b",
	"The attachment's SHA-256 digest differs from expected_sha256, so it was not copied.",
	FAILS
)]
#[case(
	PodFault::PreviewUnavailable,
	FaultKind::Conflict,
	"preview_unavailable",
	"PREVIEW_UNAVAILABLE",
	"This Deployment serves no Live previews.",
	FAILS
)]
#[case(
	PodFault::PreviewCommandEmpty,
	FaultKind::Invalid,
	"preview_command_empty",
	"live preview command is empty",
	"command is empty.",
	FAILS
)]
#[case(
	PodFault::PreviewPortPrivileged,
	FaultKind::Invalid,
	"preview_port_privileged",
	"a Live preview must declare a non-privileged port",
	"port is a privileged port, which a Live preview cannot declare.",
	FAILS
)]
#[case(
	PodFault::PreviewPortNotAllowed { port: 3000 },
	FaultKind::Conflict,
	"preview_port_not_allowed",
	"PREVIEW_PORT_NOT_ALLOWED: this Deployment admits Live previews on port 3000",
	"This Deployment admits Live previews on one port only, which is quoted.",
	FAILS
)]
#[case(
	PodFault::TaskPodPlacementChanged,
	FaultKind::Invalid,
	"task_pod_placement_changed",
	"TASK_POD_PLACEMENT_CHANGED: the Task Pod was replaced while this call was sent, and the call did not run. Send the same call again.",
	"The Task Pod was replaced while this call was sent, and the call did not run.",
	MAY
)]
#[case(
	PodFault::TaskPodStopped,
	FaultKind::Invalid,
	"task_pod_stopped",
	"TASK_POD_UNAVAILABLE: the Task Pod stopped before the read. Send a new read to use its current placement.",
	"The Task Pod stopped before the read, so nothing was read.",
	MAY
)]
#[case(
	PodFault::FileReadFailed { words: "exec dropped".into() },
	FaultKind::Conflict,
	"file_helper_failed",
	"FILE_HELPER_FAILED: exec dropped. The call only read, so nothing was changed.",
	"The file helper stopped while reading. A read changes nothing.",
	MAY
)]
#[case(
	PodFault::VolumeChangedBeforePatch,
	FaultKind::Conflict,
	"scratch_volume_changed",
	"SCRATCH_VOLUME_CHANGED: The Scratch Space volume changed before the patch reached it, and the patch was not applied. The current file content is what the volume holds now.",
	"The Scratch Space volume changed before the patch reached it, and the patch was not applied. The current file content is what the volume holds now.",
	FAILS
)]
#[case(
	PodFault::InvalidShellLimit { maximum_seconds: 600 },
	FaultKind::Invalid, "invalid_shell_limit", "INVALID_SHELL_LIMIT",
	"command is not empty, and timeout_seconds is between 1 and 600.", FAILS
)]
#[case(
	PodFault::ShellCommandTooLong { maximum_bytes: 131_071 },
	FaultKind::Invalid, "invalid_shell_limit",
	"INVALID_SHELL_LIMIT: command exceeds 131071 bytes (Linux MAX_ARG_STRLEN is 128 KiB)",
	"command is longer than 131071 bytes. A script file in the Scratch Space holds a longer program.",
	FAILS
)]
#[case(
	PodFault::InvalidBackgroundOptions,
	FaultKind::Invalid,
	"invalid_background_options",
	"INVALID_BACKGROUND_OPTIONS",
	"background is for shell only, and notify_on_exit needs background.",
	FAILS
)]
#[case(
	PodFault::IdempotencyConflict,
	FaultKind::Conflict,
	"idempotency_conflict",
	"IDEMPOTENCY_CONFLICT",
	"This idempotency_key already names a different command.",
	FAILS
)]
#[case(
	PodFault::BackgroundTimeLimitRequired,
	FaultKind::Invalid,
	"background_time_limit_required",
	"BACKGROUND_TIME_LIMIT_REQUIRED: provide timeout_seconds",
	"A Background process takes timeout_seconds.",
	FAILS
)]
#[case(
	PodFault::BackgroundTimeLimitExceeded { maximum: 3600 },
	FaultKind::Invalid, "background_time_limit_exceeded",
	"BACKGROUND_TIME_LIMIT_EXCEEDED: the Background time limit ceiling is 3600",
	"timeout_seconds is above the Background time limit ceiling of 3600 s.", FAILS
)]
#[case(
	PodFault::CapabilitiesDisabled,
	FaultKind::Conflict,
	"capabilities_disabled",
	"CAPABILITIES_DISABLED",
	"Capability admission is turned off, so the command did not run.",
	MAY
)]
#[case(
	PodFault::ProcessUnavailable { id: "p1".into() },
	FaultKind::NotFound, "process_unavailable", "Background process unavailable: p1",
	"No Background process of this Run has that ID.", FAILS
)]
#[case(
	PodFault::InvalidLogStream,
	FaultKind::Invalid,
	"invalid_log_stream",
	"stream must be stdout or stderr",
	"stream is stdout or stderr.",
	FAILS
)]
#[case(
	PodFault::InvalidLogLimit { maximum: 100 },
	FaultKind::Invalid, "invalid_log_limit", "limit must be between 1 and 100",
	"limit is between 1 and 100.", FAILS
)]
#[case(
	PodFault::TaskCapacityExhausted,
	FaultKind::Conflict,
	"task_capacity_exhausted",
	"TASK_CAPACITY_EXHAUSTED",
	"No room for this Task's Pod became free within the Deployment's limit, so the command did not run.",
	MAY
)]
#[case(
	PodFault::ScratchSpaceUnavailable,
	FaultKind::Conflict,
	"scratch_space_unavailable",
	"SCRATCH_SPACE_UNAVAILABLE",
	"The Run's Scratch Space cannot run commands now, or the Run's authority was revoked. The command did not run.",
	UNKNOWN
)]
#[case(
	PodFault::SpaceBaseStagingStalled,
	FaultKind::Conflict,
	"space_base_staging_stalled",
	"SPACE_BASE_STAGING_STALLED",
	"The Space Base did not reach the Runner, so the command did not run.",
	MAY
)]
#[case(
	PodFault::ExecutionPathRemoved,
	FaultKind::Conflict,
	"execution_path_removed",
	"EXECUTION_PATH_REMOVED",
	"The way this command was run no longer exists in this Deployment.",
	FAILS
)]
#[case(
	PodFault::PodAdmissionFailed { words: words() }, FaultKind::Conflict, "admission_failed",
	"ADMISSION_FAILED: words",
	"No Pod was admitted for this command, so it did not run. The Runner's words are quoted.",
	UNKNOWN
)]
#[case(
	PodFault::SessionReset { words: words() }, FaultKind::Conflict, "session_reset",
	"SESSION_RESET: words",
	"The Python session was reset before the cell was sent to it, so the cell did not run and the variables of earlier cells are gone.",
	MAY
)]
#[case(
	PodFault::PatchGrammar,
	FaultKind::Invalid,
	"invalid_patch_grammar",
	"INVALID_PATCH_GRAMMAR",
	"The patch is not in the patch grammar, so nothing was applied.",
	FAILS
)]
#[case(
	PodFault::DuplicatePatchPath { path: "a.md".into() },
	FaultKind::Invalid, "duplicate_patch_path", "DUPLICATE_PATCH_PATH",
	"The patch names one path more than once, so nothing was applied. The path is quoted.", FAILS
)]
#[case(
	PodFault::PatchDeleteOnlyRequired { path: "a.md".into() },
	FaultKind::Invalid, "patch_delete_only_required",
	"PATCH_DELETE_ONLY_REQUIRED: a.md cannot add or modify files during a storage write hold",
	"Storage writes are held, so only a patch that deletes files can be applied. The path it would write is quoted.",
	MAY
)]
#[case(
	PodFault::BrowserUnavailable,
	FaultKind::Conflict,
	"browser_unavailable",
	"BROWSER_UNAVAILABLE: this Deployment gives Runs no browser credential",
	"This Deployment gives Runs no browser credential, so the browser did not start.",
	FAILS
)]
#[case(
	PodFault::NotABrowserTool { name: "browser_x".into() },
	FaultKind::Invalid, "not_a_browser_tool", "browser_x is not a browser tool",
	"That name is not a browser tool.", FAILS
)]
#[case(
	PodFault::BrowserArgumentsNotObject,
	FaultKind::Invalid,
	"invalid_arguments",
	"tool arguments must be an object",
	"The arguments are not a JSON object.",
	FAILS
)]
#[case(
	PodFault::BrowserRequestInvalid { words: words() },
	FaultKind::Invalid, "browser_request_invalid", "BROWSER_REQUEST_INVALID: words",
	"The browser did not accept the request, so the call did not run. Its words are quoted.",
	FAILS
)]
#[case(
	PodFault::CapabilityLoadedThisResponse { alias: "shell".into() },
	FaultKind::Invalid, "capability_not_loaded_yet",
	"capability shell was loaded in this response; call it after the next model request",
	"The capability shell was loaded in this response; it can be called after the next model request.",
	MAY
)]
#[case(
	PodFault::CapabilityLoadedThisResponse { alias: "not a name".into() },
	FaultKind::Invalid, "capability_not_loaded_yet",
	"capability not a name was loaded in this response; call it after the next model request",
	"The capability was loaded in this response; it can be called after the next model request.",
	MAY
)]
#[case(
	PodFault::CapabilityNotLoaded { alias: "shell".into() },
	FaultKind::Invalid, "capability_not_loaded",
	"capability shell is not loaded; use capability_load",
	"The capability shell is not loaded.", MAY
)]
#[case(
	PodFault::CapabilityNotLoaded { alias: "not a name".into() },
	FaultKind::Invalid, "capability_not_loaded",
	"capability not a name is not loaded; use capability_load",
	"The capability is not loaded.", MAY
)]
#[case(
	PodFault::CapabilityRequestRefused { words: words() },
	FaultKind::Invalid, "capability_request_refused", "words",
	"The capability request was not accepted. The reason is quoted.", FAILS
)]
#[case(
	PodFault::AccessRefused { words: words() }, FaultKind::Forbidden, "access_refused", "words",
	"The Run does not have the authority this call needs.", FAILS
)]
#[case(
	PodFault::NotFoundElsewhere { words: words() }, FaultKind::NotFound, "not_found", "words",
	"Something this call named does not exist, or is not visible to this Run.", FAILS
)]
#[case(
	PodFault::ConflictElsewhere { words: words() }, FaultKind::Conflict, "conflict", "words",
	"The call did not fit the current state. The reason is quoted.", UNKNOWN
)]
#[case(
	PodFault::InvalidElsewhere { words: words() }, FaultKind::Invalid, "invalid_input", "words",
	"The arguments were not accepted. The reason is quoted.", FAILS
)]
#[case(
	PodFault::Unclassified { words: words() }, FaultKind::Conflict, "pod_reported_error",
	"words", "The call did not succeed. The reason given is quoted.", UNKNOWN
)]
fn a_fault_keeps_its_code_and_words(
	#[case] fault: PodFault,
	#[case] kind: FaultKind,
	#[case] code: &str,
	#[case] text: &str,
	#[case] statement: &str,
	#[case] same_call: SameCall,
) {
	// Act
	let explanation = fault.explain();

	// Assert
	assert_eq!(fault.kind(), kind);
	assert_eq!(fault.to_string(), text);
	assert_eq!(explanation.code().as_str(), code);
	assert_eq!(explanation.message().as_str(), statement);
	assert_eq!(explanation.same_call(), same_call);
	assert!(explanation.available().is_empty());
}

#[rstest]
#[case(Moved::TenantPolicy, "the Tenant policy", "The Tenant policy")]
#[case(
	Moved::ExecutionPod,
	"the Run's Execution Pod",
	"The Run's Execution Pod"
)]
#[case(
	Moved::PodSettings,
	"the Execution Pod settings",
	"The Execution Pod settings"
)]
#[case(
	Moved::PodCredential,
	"the Execution Pod credential",
	"The Execution Pod credential"
)]
#[case(Moved::WorkingArea, "the Working Area", "The Working Area")]
fn a_moved_context_names_what_moved(
	#[case] moved: Moved,
	#[case] subject: &str,
	#[case] opening: &str,
) {
	// Arrange
	let fault = PodFault::ScratchContextChanged {
		moved,
		tool: "file_search".into(),
	};

	// Act
	let explanation = fault.explain();

	// Assert
	assert_eq!(fault.kind(), FaultKind::Conflict);
	assert_eq!(
		fault.to_string(),
		format!(
			"SCRATCH_CONTEXT_CHANGED: {subject} changed while file_search ran. No results were returned. Submit the search again."
		)
	);
	assert_eq!(explanation.code().as_str(), "scratch_context_changed");
	assert_eq!(
		explanation.message().as_str(),
		format!("{opening} changed while the call ran, so its result was withheld.")
	);
	assert_eq!(explanation.same_call(), MAY);
}

#[rstest]
#[case(
	"apply_patch",
	"The patch may already have been applied. Check the affected files before retrying."
)]
#[case("file_read", "No content was returned. Submit the read again.")]
fn a_moved_context_keeps_the_advice_people_read(#[case] tool: &str, #[case] advice: &str) {
	let fault = PodFault::ScratchContextChanged {
		moved: Moved::WorkingArea,
		tool: tool.into(),
	};
	assert_eq!(
		fault.to_string(),
		format!("SCRATCH_CONTEXT_CHANGED: the Working Area changed while {tool} ran. {advice}")
	);
}

#[rstest]
#[case(PodFault::InputUnreadable { words: words() }, QuoteAuthor::InputDecoder, "words")]
#[case(PodFault::AttachmentNotModelInput { media_type: words() }, QuoteAuthor::Node, "words")]
#[case(PodFault::PodAdmissionFailed { words: words() }, QuoteAuthor::Service, "words")]
#[case(PodFault::SessionReset { words: words() }, QuoteAuthor::Service, "words")]
#[case(PodFault::ScratchAccessDenied { check: words() }, QuoteAuthor::Node, "words")]
#[case(PodFault::DuplicatePatchPath { path: "a.md".into() }, QuoteAuthor::Node, "a.md")]
#[case(PodFault::PatchDeleteOnlyRequired { path: "a.md".into() }, QuoteAuthor::Node, "a.md")]
#[case(PodFault::BrowserRequestInvalid { words: words() }, QuoteAuthor::Service, "words")]
#[case(PodFault::CapabilityRequestRefused { words: words() }, QuoteAuthor::Node, "words")]
#[case(PodFault::AccessRefused { words: words() }, QuoteAuthor::Node, "words")]
#[case(PodFault::NotFoundElsewhere { words: words() }, QuoteAuthor::Node, "words")]
#[case(PodFault::NoSavedTree { task: Uuid::nil(), reason: words() }, QuoteAuthor::Node, "words")]
#[case(
	PodFault::TaskLayerDiscarded { task: Uuid::nil(), by: "bob".into(), at: DateTime::UNIX_EPOCH },
	QuoteAuthor::Node,
	r#"{"discarded_at":"1970-01-01T00:00:00Z","discarded_by":"bob"}"#
)]
#[case(PodFault::ConflictElsewhere { words: words() }, QuoteAuthor::Node, "words")]
#[case(PodFault::InvalidElsewhere { words: words() }, QuoteAuthor::Node, "words")]
#[case(PodFault::Unclassified { words: words() }, QuoteAuthor::Node, "words")]
fn run_time_words_of_a_fault_are_quoted(
	#[case] fault: PodFault,
	#[case] author: QuoteAuthor,
	#[case] text: &str,
) {
	assert_eq!(quoted(&fault.explain()), [(author, text)]);
}

#[rstest]
#[case(
	RunnerAnswer::InvalidPath,
	"invalid_path",
	FaultKind::Invalid,
	FAILS,
	false,
	"The path was not accepted. A Scratch Space path is relative and has no '..' part, such as notes/report.txt."
)]
#[case(
	RunnerAnswer::FileNotFound,
	"file_not_found",
	FaultKind::NotFound,
	FAILS,
	false,
	"No file at that path is in this Scratch Space."
)]
#[case(
	RunnerAnswer::InvalidRequest,
	"invalid_request",
	FaultKind::Invalid,
	FAILS,
	false,
	"The request does not fit the fields and limits of the tool's schema. A file read from offset 0 with max_bytes 65536 fits them."
)]
#[case(
	RunnerAnswer::ScratchDiskFull,
	"scratch_disk_full",
	FaultKind::Invalid,
	MAY,
	true,
	"The Scratch Space has too little room left for this write. du -sh shows what uses the space."
)]
#[case(
	RunnerAnswer::CommandConflict,
	"command_conflict",
	FaultKind::Invalid,
	FAILS,
	false,
	"That operation ID already holds a command with other arguments. One ID names one command."
)]
#[case(
	RunnerAnswer::CommandNotFound,
	"command_not_found",
	FaultKind::NotFound,
	FAILS,
	false,
	"No operation of this Run has that operation ID."
)]
#[case(
	RunnerAnswer::NotBackground,
	"not_background",
	FaultKind::NotFound,
	FAILS,
	false,
	"That operation ID is not a Background process."
)]
#[case(
	RunnerAnswer::CommandRefused,
	"command_refused",
	FaultKind::Invalid,
	MAY,
	false,
	"The Runner did not accept the command. A command runs only while the Run is active."
)]
#[case(
	RunnerAnswer::PodProcessLimit,
	"pod_process_limit",
	FaultKind::Invalid,
	MAY,
	false,
	"The Task Pod is at its process limit. A command that starts fewer processes at once fits it."
)]
#[case(
	RunnerAnswer::PythonUnavailable,
	"python_unavailable",
	FaultKind::Invalid,
	FAILS,
	false,
	"This Scratch Space has no interpreter for code_interpreter."
)]
#[case(
	RunnerAnswer::BrowserNotStarted,
	"browser_not_started",
	FaultKind::Invalid,
	MAY,
	false,
	"The browser was not started. Browser calls are answered after it has started."
)]
#[case(
	RunnerAnswer::PythonResultInvalid,
	"python_result_invalid",
	FaultKind::Invalid,
	UNKNOWN,
	true,
	"The cell's result did not fit the output budget, so it was not returned. A cell that prints less fits it."
)]
#[case(
	RunnerAnswer::FileHelperFailed,
	"file_helper_failed",
	FaultKind::Conflict,
	MAY,
	true,
	"A write or patch may have taken effect. An apply_patch call with the same idempotency_key and patch applies it only if the volume holds no receipt of it."
)]
#[case(
	RunnerAnswer::PatchReceiptUnavailable,
	"patch_receipt_unavailable",
	FaultKind::Invalid,
	UNKNOWN,
	true,
	"Whether the patch was applied is not known."
)]
#[case(
	RunnerAnswer::PatchReceiptIncomplete,
	"patch_receipt_incomplete",
	FaultKind::Invalid,
	UNKNOWN,
	true,
	"The files the patch names may be partly changed."
)]
fn a_runner_answer_keeps_its_code_and_words(
	#[case] answer: RunnerAnswer,
	#[case] code: &str,
	#[case] kind: FaultKind,
	#[case] same_call: SameCall,
	#[case] left_effects: bool,
	#[case] statement: &str,
) {
	// Arrange
	let remote = code.to_ascii_uppercase();
	let fault = PodFault::Runner {
		answer,
		code: remote.clone(),
		words: words(),
	};

	// Act
	let explanation = fault.explain();

	// Assert
	assert_eq!(answer.code().as_str(), code);
	assert_eq!(answer.statement().as_str(), statement);
	assert_eq!(answer.left_effects(), left_effects);
	assert_eq!(RunnerAnswer::of_code(&remote), Some(answer));
	assert_eq!(fault.kind(), kind);
	assert_eq!(fault.to_string(), format!("{remote}: words. {statement}"));
	assert_eq!(explanation.code().as_str(), code);
	assert_eq!(explanation.message().as_str(), statement);
	assert_eq!(explanation.same_call(), same_call);
	assert_eq!(quoted(&explanation), [(QuoteAuthor::Service, "words")]);
}

#[test]
fn every_runner_answer_is_found_by_its_own_code() {
	for answer in RunnerAnswer::ALL {
		assert_eq!(
			RunnerAnswer::of_code(answer.code().as_str()),
			Some(answer),
			"{answer:?}"
		);
	}
	for alias in [
		"REQUEST_REJECTED",
		"INVALID_FILE_REQUEST",
		"REQUEST_TOO_LARGE",
	] {
		assert_eq!(
			RunnerAnswer::of_code(alias),
			Some(RunnerAnswer::InvalidRequest)
		);
	}
}

#[rstest]
#[case(
	PodEnd::VolumeChangedAfterPatch,
	FaultKind::Conflict,
	"scratch_volume_changed",
	EndStatus::Uncertain,
	UNKNOWN,
	"SCRATCH_VOLUME_CHANGED: The Scratch Space volume changed after the patch was sent. The current file content is what the volume holds now.",
	"The Scratch Space volume changed after the patch was sent. The current file content is what the volume holds now."
)]
#[case(
	PodEnd::PatchClaimChanged,
	FaultKind::Conflict,
	"patch_claim_changed",
	EndStatus::Uncertain,
	UNKNOWN,
	"PATCH_CLAIM_CHANGED",
	"The pending claim of this idempotency_key changed while the patch ran, so its result was not recorded."
)]
#[case(
	PodEnd::PatchPartlyApplied,
	FaultKind::Conflict,
	"patch_outcome_uncertain",
	EndStatus::Uncertain,
	FAILS,
	"PATCH_OUTCOME_UNCERTAIN: The helper stopped while applying this patch. The files it names may be partly changed.",
	"The helper stopped while applying this patch. The files it names may be partly changed."
)]
#[case(
	PodEnd::PatchReceiptMissing,
	FaultKind::Conflict,
	"patch_outcome_uncertain",
	EndStatus::Uncertain,
	FAILS,
	"PATCH_OUTCOME_UNCERTAIN: The volume holds no receipt of this patch. Whether it was applied is not known.",
	"The volume holds no receipt of this patch. Whether it was applied is not known."
)]
#[case(
	PodEnd::CommandTimedOut { limit_seconds: 120 },
	FaultKind::Invalid, "command_timed_out", EndStatus::Failed, FAILS, "COMMAND_TIMED_OUT",
	"The command was stopped at its 120 s time limit. What it wrote to the Scratch Space is kept."
)]
#[case(
	PodEnd::ExecutionUnverified,
	FaultKind::Conflict,
	"execution_unverified",
	EndStatus::Uncertain,
	UNKNOWN,
	"EXECUTION_UNVERIFIED",
	"The command's result was not saved, so its effects are unknown. The Scratch Space shows what it changed there."
)]
#[case(
	PodEnd::PythonRaised,
	FaultKind::Invalid,
	"python_error",
	EndStatus::Failed,
	UNKNOWN,
	"PYTHON_ERROR",
	"The cell raised an exception. The traceback is in the quoted output."
)]
#[case(
	PodEnd::PythonSessionEnded,
	FaultKind::Conflict,
	"python_session_ended",
	EndStatus::Failed,
	UNKNOWN,
	"PYTHON_SESSION_ENDED",
	"The Python interpreter ended before the cell finished, and its variables are gone."
)]
#[case(
	PodEnd::PodInterrupted,
	FaultKind::Conflict,
	"pod_interrupted",
	EndStatus::Uncertain,
	UNKNOWN,
	"POD_INTERRUPTED",
	"The Task Pod was replaced while the command was in flight, so its effects are unknown."
)]
#[case(
	PodEnd::CommandCancelled,
	FaultKind::Conflict,
	"command_cancelled",
	EndStatus::Failed,
	MAY,
	"CANCELLED",
	"The command was cancelled."
)]
#[case(
	PodEnd::AuthorityWithdrawn,
	FaultKind::Forbidden,
	"authority_withdrawn",
	EndStatus::Uncertain,
	FAILS,
	"AUTHORITY_WITHDRAWN",
	"The Run's authority for this command was withdrawn."
)]
#[case(
	PodEnd::BrowserError { code: "c".into(), words: words() },
	FaultKind::Invalid, "browser_error", EndStatus::Failed, UNKNOWN, "BROWSER_ERROR: c: words",
	"The browser call did not succeed. The Runner's words are quoted."
)]
#[case(
	PodEnd::BrowserReportedError,
	FaultKind::Invalid,
	"browser_tool_error",
	EndStatus::Failed,
	UNKNOWN,
	"browser_tool_error",
	"The browser reported an error, which is quoted with the page's text."
)]
#[case(
	PodEnd::PatchHelperFailed { words: words() },
	FaultKind::Conflict, "patch_helper_failed", EndStatus::Uncertain, MAY,
	"FILE_HELPER_FAILED: words",
	"The file helper stopped while applying this patch. The files it names may be partly changed."
)]
#[case(
	PodEnd::PatchDiskFull { words: words() },
	FaultKind::Invalid, "scratch_disk_full", EndStatus::Failed, MAY, "SCRATCH_DISK_FULL: words",
	"The Scratch Space is full, so the patch did not finish. The files it names may be partly changed."
)]
#[case(
	PodEnd::WriteHelperFailed { words: words() },
	FaultKind::Conflict, "write_helper_failed", EndStatus::Uncertain, MAY,
	"FILE_HELPER_FAILED: words",
	"The file helper stopped while writing this file. The path may or may not hold the new content."
)]
#[case(
	PodEnd::WriteDiskFull { words: words() },
	FaultKind::Invalid, "scratch_disk_full", EndStatus::Failed, MAY, "SCRATCH_DISK_FULL: words",
	"The Scratch Space is full, so the file write did not finish."
)]
#[case(
	PodEnd::PreviewNotServing { stop_reason: "start_failed".into(), startup_log: words() },
	FaultKind::Conflict, "preview_not_serving", EndStatus::Failed, MAY,
	"PREVIEW_NOT_SERVING: start_failed",
	"The Live preview is not serving. Its command may have run. The stop reason and the end of its startup log are quoted."
)]
#[case(
	PodEnd::ResultWithheld { words: words() },
	FaultKind::Conflict, "result_withheld", EndStatus::Uncertain, UNKNOWN, "words",
	"The call ran, but its result could not be recorded or shown. The reason is quoted."
)]
#[case(
	PodEnd::PythonSessionError { words: words() },
	FaultKind::Invalid, "python_session_error", EndStatus::Failed, UNKNOWN, "words",
	"The Python session did not complete the cell. Its words are quoted."
)]
fn an_end_keeps_its_code_words_and_status(
	#[case] end: PodEnd,
	#[case] kind: FaultKind,
	#[case] code: &str,
	#[case] status: EndStatus,
	#[case] same_call: SameCall,
	#[case] sentence: &str,
	#[case] statement: &str,
) {
	// Act
	let explanation = end.explain();
	let receipt = end.receipt("op-1");

	// Assert
	assert_eq!(end.kind(), kind);
	assert_eq!(end.sentence(), sentence);
	assert_eq!(end.status(), status);
	assert_eq!(explanation.code().as_str(), code);
	assert_eq!(explanation.message().as_str(), statement);
	assert_eq!(explanation.same_call(), same_call);

	assert_eq!(receipt["operation_id"], "op-1");
	assert_eq!(receipt["error"]["message"], sentence);
	let result = ReceiptRefusal::result(&receipt).expect("the receipt names its cause");
	let (word, agent_status) = match status {
		EndStatus::Failed => ("failed", AgentStatus::Failed),
		EndStatus::Uncertain => ("uncertain", AgentStatus::Uncertain),
	};
	assert_eq!(receipt["status"], word);
	assert_eq!(result.status(), agent_status);
	let error = result.explanation().expect("an error result");
	assert_eq!(error.code().as_str(), code);
	assert_eq!(error.may_have_run(), Some(true));
}

#[test]
fn a_raised_fault_is_a_typed_refusal_that_survives_storage() {
	// Arrange
	let fault = PodFault::InvalidLogLimit { maximum: 100 };

	// Act
	let error = crate::Error::from(fault.clone());
	let crate::Error::ToolRefused(refusal) = error else {
		panic!("expected a typed refusal");
	};
	let stored = serde_json::to_value(&*refusal).expect("serializable refusal");
	let read: ReceiptRefusal = serde_json::from_value(stored).expect("readable refusal");

	// Assert
	assert_eq!(read.pod_fault(), Some(&fault));
}

/// The codes an operation of this family stores in its `error`. A Runner error code with no
/// statement of its own is read under the general code, with its words quoted.
#[rstest]
#[case("COMMAND_TIMED_OUT", "command_timed_out")]
#[case("EXECUTION_UNVERIFIED", "execution_unverified")]
#[case("PYTHON_ERROR", "python_error")]
#[case("PYTHON_SESSION_ENDED", "python_session_ended")]
#[case("POD_INTERRUPTED", "pod_interrupted")]
#[case("CANCELLED", "command_cancelled")]
#[case("AUTHORITY_WITHDRAWN", "authority_withdrawn")]
#[case("PYTHON_SESSION_ERROR", "python_session_error")]
#[case("PYTHON_RESULT_INVALID", "python_result_invalid")]
#[case("RUN_NOT_ACTIVE", "run_not_active")]
#[case("CAPABILITIES_DISABLED", "capabilities_disabled")]
#[case("TASK_CAPACITY_EXHAUSTED", "task_capacity_exhausted")]
#[case("TASK_POD_PLACEMENT_CHANGED", "task_pod_placement_changed")]
#[case("SCRATCH_SPACE_UNAVAILABLE", "scratch_space_unavailable")]
#[case("SPACE_BASE_STAGING_STALLED", "space_base_staging_stalled")]
#[case("EXECUTION_PATH_REMOVED", "execution_path_removed")]
#[case("SCRATCH_ACCESS_DENIED", "scratch_access_denied")]
#[case("FORBIDDEN", "access_refused")]
#[case("NOT_FOUND", "not_found")]
#[case("CONFLICT", "conflict")]
#[case("INVALID_INPUT", "invalid_input")]
#[case("POD_PROCESS_LIMIT", "pod_process_limit")]
#[case("PYTHON_UNAVAILABLE", "python_unavailable")]
#[case("ADMISSION_FAILED", "admission_failed")]
#[case("SESSION_RESET", "session_reset")]
#[case("STARTUP_FAILED", "pod_reported_error")]
#[case("COMMAND_FAILED", "pod_reported_error")]
#[case("SOMETHING_NEW", "pod_reported_error")]
fn a_stored_code_reads_as_its_cause(#[case] stored: &str, #[case] code: &str) {
	let cause = PodCause::of_code(stored, "words", None);
	assert_eq!(cause.explain().code().as_str(), code);
}

#[rstest]
#[case::success(json!({"status": "completed", "exit_code": 1}), false)]
#[case::null_error(json!({"status": "completed", "error": null}), false)]
#[case::running(json!({"status": "running"}), false)]
fn a_receipt_without_an_error_is_done(#[case] receipt: Value, #[case] replay_safe: bool) {
	// Act
	let result = result_of("shell", receipt.clone(), replay_safe);

	// Assert
	assert_eq!(result, AgentResult::Done { data: receipt });
}

#[rstest]
#[case::nothing_ran(
	json!({"status": "failed", "effects_may_have_occurred": false,
		"error": {"code": "TASK_CAPACITY_EXHAUSTED", "message": "full"}}),
	false, AgentStatus::Rejected, "task_capacity_exhausted"
)]
#[case::it_ran(
	json!({"status": "failed", "effects_may_have_occurred": true,
		"error": {"code": "COMMAND_TIMED_OUT", "message": "stopped", "details": {"limit_seconds": 120}}}),
	false, AgentStatus::Failed, "command_timed_out"
)]
#[case::outcome_unknown(
	json!({"status": "uncertain"}), true, AgentStatus::Uncertain, "execution_unverified"
)]
#[case::unsaid_and_replay_safe(
	json!({"status": "running", "error": {"code": "PYTHON_UNAVAILABLE", "message": "none"}}),
	true, AgentStatus::Failed, "python_unavailable"
)]
#[case::unsaid_and_not_replay_safe(
	json!({"status": "running", "error": {"code": "PYTHON_UNAVAILABLE", "message": "none"}}),
	false, AgentStatus::Uncertain, "python_unavailable"
)]
#[case::blocked_and_replay_safe(
	json!({"status": "blocked", "error": "held"}), true, AgentStatus::Failed, "pod_reported_error"
)]
#[case::blocked_and_not_replay_safe(
	json!({"status": "blocked", "error": "held"}),
	false, AgentStatus::Uncertain, "pod_reported_error"
)]
#[case::refused(
	json!({"status": "refused", "error": {"code": "RUN_NOT_ACTIVE", "message": "ended"}}),
	false, AgentStatus::Rejected, "run_not_active"
)]
#[case::refused_after_a_part_was_kept(
	json!({"status": "refused", "part_committed": true,
		"error": {"code": "RUN_NOT_ACTIVE", "message": "ended"}}),
	false, AgentStatus::Failed, "run_not_active"
)]
#[case::browser_error(
	json!({"is_error": true, "content": []}),
	false, AgentStatus::Uncertain, "browser_tool_error"
)]
fn a_receipt_with_an_error_states_whether_anything_ran(
	#[case] receipt: Value,
	#[case] replay_safe: bool,
	#[case] status: AgentStatus,
	#[case] code: &str,
) {
	// Act
	let result = result_of("shell_poll", receipt, replay_safe);

	// Assert
	assert_eq!(result.status(), status);
	let error = result.explanation().expect("an error result");
	assert_eq!(error.code().as_str(), code);
}

#[test]
fn a_receipt_keeps_its_output_as_a_quote_of_the_tool() {
	// Arrange
	let receipt = json!({
		"status": "failed",
		"exit_code": 7,
		"effects_may_have_occurred": true,
		"error": {"code": "PYTHON_ERROR", "message": "raised"},
	});

	// Act
	let result = result_of("code_interpreter", receipt, false);

	// Assert
	let quotes = quoted(result.explanation().expect("an error result"));
	let tool = QuoteAuthor::Tool {
		name: ToolName::parse("code_interpreter").expect("a tool name"),
	};
	let (author, output) = quotes.last().expect("the receipt is quoted");
	assert_eq!(*author, tool);
	assert!(output.contains("\"exit_code\":7"), "{output}");
	assert!(!output.contains("PYTHON_ERROR"), "{output}");
}

#[test]
fn a_named_refusal_in_a_receipt_wins_over_its_error() {
	// Arrange
	let receipt = json!({
		"status": "refused",
		"error": {"code": "CONFLICT", "message": "other words"},
		"refusal": PodFault::CopyWouldDisclose.refusal(),
	});

	// Act
	let result = result_of("file_read", receipt, true);

	// Assert
	assert_eq!(result.status(), AgentStatus::Rejected);
	let error = result.explanation().expect("an error result");
	assert_eq!(error.code().as_str(), "copy_would_disclose");
}

#[rstest]
#[case::failed(json!({"status": "failed", "error": {"code": "patch_helper_failed"}}), true)]
#[case::uncertain(json!({"status": "uncertain", "error": {"code": "patch_claim_changed"}}), true)]
#[case::other_volume(
	json!({"status": "rejected", "error": {"code": "scratch_volume_changed"}}), true
)]
#[case::rejected(json!({"status": "rejected", "error": {"code": "invalid_patch_grammar"}}), false)]
#[case::done(json!({"status": "done", "data": {}}), false)]
#[case::not_a_result(json!({"status": "completed"}), false)]
fn a_patch_that_did_not_succeed_after_it_was_sent_leaves_files_in_doubt(
	#[case] stored: Value,
	#[case] in_doubt: bool,
) {
	assert_eq!(files_may_differ(&stored), in_doubt);
}

#[rstest]
#[case("shell", true)]
#[case("shell_poll", true)]
#[case("shell_cancel", true)]
#[case("code_interpreter", true)]
#[case("python_poll", true)]
#[case("python_cancel", true)]
#[case("process_list", true)]
#[case("process_log", true)]
#[case("process_stop", true)]
#[case("file_read", true)]
#[case("file_search", true)]
#[case("apply_patch", true)]
#[case("live_preview_start", true)]
#[case("live_preview_stop", true)]
#[case("browser_navigate", true)]
#[case("memory_search", false)]
#[case("team_send", false)]
fn only_receipts_of_this_family_are_read_here(#[case] name: &str, #[case] covered: bool) {
	assert_eq!(covers(name), covered);
}

/// A tool of this family that `covers` does not name would have its receipts read without its own cases.
/// `attachment_copy` is not here: the shared builtin adapter reads its refusals. The tools of
/// `core.scratch@1` are retired and are only ever refused.
#[test]
fn every_tool_of_this_family_has_its_receipts_read_here() {
	let family = [
		"core.files@1",
		"core.sandbox@1",
		"core.processes@1",
		"core.preview@1",
		crate::browser::PROVIDER,
	];
	for name in crate::tool::ALL_BUILTINS.iter().copied() {
		let ours = crate::tool::providers::core_provider(name)
			.is_some_and(|provider| family.contains(&provider));
		if ours && name != "attachment_copy" {
			assert!(covers(name), "{name}");
		}
	}
}

#[rstest]
#[case(RunnerAnswer::CommandNotFound.code(), &["process_list"])]
#[case(RunnerAnswer::NotBackground.code(), &["process_list"])]
#[case(PodFault::ProcessUnavailable { id: "p1".into() }.explain().code(), &["process_list"])]
#[case(RunnerAnswer::CommandConflict.code(), &["shell_poll"])]
#[case(PodFault::RetiredFileTool { name: words() }.explain().code(), &["shell", "apply_patch"])]
#[case(RunnerAnswer::ScratchDiskFull.code(), &["shell"])]
#[case(PodEnd::PatchDiskFull { words: words() }.explain().code(), &["shell"])]
#[case(RunnerAnswer::PythonUnavailable.code(), &["shell"])]
#[case(PodFault::AttachmentNeedsPageImage.explain().code(), &["attachment_copy"])]
#[case(
	PodFault::AttachmentNotModelInput { media_type: words() }.explain().code(),
	&["attachment_copy"]
)]
#[case(PodFault::CopyWouldDisclose.explain().code(), &[])]
#[case(RunnerAnswer::InvalidPath.code(), &[])]
fn a_way_forward_is_offered_by_operation(#[case] code: AgentCode, #[case] operations: &[&str]) {
	let names: Vec<_> = ways(code, None).iter().map(|tool| tool.name()).collect();
	assert_eq!(names, operations);
}

#[test]
fn a_read_of_a_discarded_layer_names_who_and_when() {
	// Act
	let fault = PodFault::TaskLayerDiscarded {
		task: Uuid::nil(),
		by: "bob".into(),
		at: DateTime::UNIX_EPOCH,
	};

	// Assert: a person reads it too, so the words carry the name and the time.
	assert_eq!(fault.kind(), FaultKind::NotFound);
	assert_eq!(fault.explain().code().as_str(), "task_layer_discarded");
	assert_eq!(fault.explain().same_call(), FAILS);
	let words = fault.to_string();
	assert!(words.contains("was discarded"), "{words}");
	assert!(words.contains(r#""discarded_by":"bob""#), "{words}");
	assert!(
		words.contains(r#""discarded_at":"1970-01-01T00:00:00Z""#),
		"{words}"
	);
}
