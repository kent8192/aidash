//! What an Agent must change about a refused capability input (#1184 Q20).
//!
//! A message an Agent cannot act on is a lost turn. Each code here states what
//! is wrong, the allowed values and one corrected example; risky inputs are
//! refused rather than corrected.

/// Guidance for an Agent-owned refusal code. `None` means the code is not the
/// Agent's to fix (environment, person or authority).
pub fn guidance(code: &str) -> Option<&'static str> {
	Some(match code {
		"INVALID_READ_RANGE" => {
			"What is wrong: the read offset or size is outside the record. Allowed: offset 0 up to the end, and a positive max_bytes or max_chars. Example: read with offset 0 and max_bytes 65536, then continue from next_offset."
		}
		"READ_TIME_LIMIT" => {
			"What is wrong: the read did not finish within its time budget. Allowed: a smaller range per call. Example: request max_bytes 65536 at offset 0, then continue from next_offset."
		}
		"INVALID_BACKGROUND_OPTIONS" => {
			"What is wrong: the Background options conflict. Allowed: background with either a deadline or notify_on_exit, not both. Example: {\"background\":true,\"notify_on_exit\":true} without seconds."
		}
		"DISPLAY_LIMIT" => {
			"What is wrong: the request asks for more displays or decoded bytes than one result holds. Allowed: at most eight displays and 24 MiB of decoded images. Example: return one 1 MiB PNG."
		}
		"INVALID_DISPLAY" => {
			"What is wrong: a display is malformed or undecodable. Allowed: a base64 image with its media kind and dimensions. Example: {\"kind\":\"image/png\",\"data\":\"iVBOR...\",\"width\":640,\"height\":480}."
		}
		"INVALID_SKILL_DIGEST" => {
			"What is wrong: the Skill digest is malformed. Allowed: no digest at all, since skill_id alone selects the Skill this Run pinned. Example: call skill_load with {\"skill_id\":\"<skill_id from skill_list>\"} and leave out expected_digest, or leave out digest for skill_read."
		}
		"SKILL_CONTENT_CHANGED" => {
			"What is wrong: the given Skill digest is not the content this Run pinned. Allowed: no digest at all, since skill_id alone selects the pinned Skill. Example: call skill_load with {\"skill_id\":\"<skill_id from skill_list>\"} and leave out expected_digest, or leave out digest for skill_read."
		}
		"INVALID_SKILL_ENCODING" => {
			"What is wrong: the Skill file is not UTF-8 text. Allowed: UTF-8 encoded text. Example: rewrite the file as UTF-8 before loading it."
		}
		"PAGE_IMAGE_UNSUPPORTED" => {
			"What is wrong: this source or format cannot be opened as a page image. Allowed: PDF, DOCX, PPTX and XLSX from Thread Attachments, Drive Files, Reference files or Reference Documents. Example: call file_read with attachment_id, representation=page_image and page=1 for a PDF attached to the Thread."
		}
		"PAGE_IMAGE_RANGE" => {
			"What is wrong: the page number is outside the document. Allowed: page 1 up to the document's last page. Example: request page 1 of a three-page PDF."
		}
		"READ_BUDGET" => {
			"What is wrong: the byte or character budget cannot contain the next unit. Allowed: a budget at least as large as one UTF-8 character (up to 4 bytes) and larger than 0. Example: max_bytes 65536 at offset 0."
		}
		_ => return None,
	})
}

/// The Agent-owned string codes produced by the capability use cases.
pub const AGENT_CODES: &[&str] = &[
	"INVALID_READ_RANGE",
	"READ_TIME_LIMIT",
	"INVALID_BACKGROUND_OPTIONS",
	"DISPLAY_LIMIT",
	"INVALID_DISPLAY",
	"INVALID_SKILL_DIGEST",
	"SKILL_CONTENT_CHANGED",
	"INVALID_SKILL_ENCODING",
	"PAGE_IMAGE_UNSUPPORTED",
	"PAGE_IMAGE_RANGE",
	"READ_BUDGET",
];

/// Append the guidance once, keeping an already-corrected message stable.
pub fn describe(code: &str) -> String {
	match guidance(code) {
		Some(guidance) if !guidance.is_empty() => format!("{code}. {guidance}"),
		_ => code.to_owned(),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn every_agent_code_states_the_problem_allowed_values_and_an_example() {
		for code in AGENT_CODES {
			let text = guidance(code).unwrap_or_else(|| panic!("{code} has no guidance"));
			for part in ["What is wrong:", "Allowed:", "Example:"] {
				assert!(text.contains(part), "{code} lacks {part}: {text}");
			}
		}
	}

	#[test]
	fn environment_and_authority_codes_are_not_agent_guidance() {
		for code in [
			"runner_disk_full",
			"startup_failed",
			"Forbidden",
			"MCP_TIMEOUT",
		] {
			assert!(guidance(code).is_none(), "{code}");
		}
	}
}
