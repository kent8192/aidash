//! Recognize a direction in its original prose, before an ACP call may ask for approval.
use std::sync::LazyLock;

use pulldown_cmark::{Event, Parser, Tag};
use regex::Regex;

use super::Harness;

// Accept an imperative, a polite request, or a standing instruction with a
// scope such as “For slide requests, use Claude Code”. Capture the destination
// at the point where the instruction names it, not from a later comparison.
static ENGLISH: LazyLock<Regex> = LazyLock::new(|| {
	Regex::new(concat!(
		r"(?ix)^(?:(?:for|when|if|on)\s+[^,:.!?]+[,:]\s+)?",
		r"(?:(?:could|can|would|will)\s+you\s+)?(?:please\s+)?",
		r"(?:(?:use|ask|have|call|run|invoke)\s+",
		r"|(?:delegate|send|assign|route|hand\s+off)\s+[^.!?]+?\s+to\s+",
		r"|(?:make|create|draft|write|edit|fix|check|review|verify|test|build|prepare)\s+[^.!?]+?\s+(?:with|using|via)\s+)",
		r#"[\s`*"']*(?P<target>claude\s+code|codex|antigravity|(?:an?\s+)?external\s+(?:agent|harness)|acp)(?-u:\b)"#,
	))
	.expect("valid English delegation pattern")
});

static JAPANESE: LazyLock<Regex> = LazyLock::new(|| {
	Regex::new(concat!(
		r"(?i)(?P<target>claude\s+code|codex|antigravity|外部(?:エージェント|ハーネス)|acp)",
		r#"[\s`*"'」』]*(?:を|に|で|は|経由で)(?:[^。！？\n「」『』]{0,160}?)"#,
		r"(?:使って|使用して|使う|使用する|任せて|任せる|頼んで|頼む|依頼して|依頼する|",
		r"委任して|委任する|お願い(?:します|したい)?|してください|してほしい|して欲しい|作って|直して|やって|試して|すること)(?:ください)?[\s。！？!?]*$",
	))
	.expect("valid Japanese delegation pattern")
});

static NAMED_HARNESS: LazyLock<Regex> = LazyLock::new(|| {
	Regex::new(r"(?i)(?-u:\b)(?:claude\s+code|codex|antigravity)(?-u:\b)")
		.expect("valid harness pattern")
});

static JAPANESE_REFUSAL: LazyLock<Regex> = LazyLock::new(|| {
	Regex::new(r"(?i)(?:claude\s+code|codex|antigravity|外部(?:エージェント|ハーネス)|acp)\s*(?:を|に|で|は)\s*(?:使わない|使わず|使用しない|使用せず|呼ばない|任せない|依頼しない|頼まない)")
		.expect("valid Japanese negative delegation pattern")
});

/// A direction must occur as complete, unquoted prose in the source. A named
/// destination must match the call; a direction to use ACP leaves it open.
/// The harness still determines whether a standing instruction applies to the
/// specific subtask and follows any model named in the source.
pub fn permits(source: &str, direction: &str, harness: Harness) -> bool {
	let direction = direction.trim();
	if direction.is_empty() || direction.len() > 4096 {
		return false;
	}
	let excluded: Vec<_> = Parser::new(source)
		.into_offset_iter()
		.filter_map(|(event, range)| match event {
			Event::Start(Tag::BlockQuote(_) | Tag::CodeBlock(_)) | Event::Html(_) => Some(range),
			_ => None,
		})
		.collect();
	let matches_prose = source.match_indices(direction).any(|(offset, _)| {
		let end = offset + direction.len();
		!excluded
			.iter()
			.any(|range| range.start < end && offset < range.end)
			&& starts_clause(&source[..offset])
			&& ends_clause(&source[end..])
	});
	if !matches_prose || direction.starts_with(['"', '\'', '`', '「', '『', '“']) {
		return false;
	}
	let target = ENGLISH
		.captures(direction)
		.or_else(|| {
			if direction.contains(['「', '『']) || JAPANESE_REFUSAL.is_match(direction) {
				return None;
			}
			JAPANESE.captures(direction)
		})
		.and_then(|capture| capture.name("target"));
	let Some(target) = target else {
		return false;
	};
	if let Some(named) = named_harness(target.as_str()) {
		return named == harness;
	}
	// A general ACP request may also name its destination later in the same
	// instruction, e.g. “Use ACP to ask Codex”.
	let mut named = NAMED_HARNESS
		.find_iter(direction)
		.filter_map(|name| named_harness(name.as_str()));
	let Some(first) = named.next() else {
		return true;
	};
	first == harness || named.any(|choice| choice == harness)
}

fn named_harness(name: &str) -> Option<Harness> {
	match name
		.split_ascii_whitespace()
		.next()?
		.to_ascii_lowercase()
		.as_str()
	{
		"codex" => Some(Harness::Codex),
		"antigravity" => Some(Harness::Antigravity),
		"claude" => Some(Harness::ClaudeCode),
		_ => None,
	}
}

fn starts_clause(before: &str) -> bool {
	let line = before.rsplit('\n').next().unwrap_or_default().trim();
	line.is_empty()
		|| matches!(line, "-" | "*" | "+")
		|| line.ends_with(['.', '!', '?', '。', '！', '？'])
}

fn ends_clause(after: &str) -> bool {
	let line = after.split('\n').next().unwrap_or_default().trim_start();
	line.is_empty() || line.starts_with(['.', '!', '?', '。', '！', '？'])
}

#[cfg(test)]
mod tests {
	use super::{Harness::*, permits};

	#[test]
	fn recognizes_direct_requests_and_standing_instructions() {
		for (source, direction, harness) in [
			(
				"Create a deck. Use Claude Code for the slides.",
				"Use Claude Code for the slides",
				ClaudeCode,
			),
			(
				"- For slides, use `Claude Code`.",
				"For slides, use `Claude Code`.",
				ClaudeCode,
			),
			(
				"Could you delegate the UI check to Antigravity?",
				"Could you delegate the UI check to Antigravity?",
				Antigravity,
			),
			("Use ACP for the charts.", "Use ACP for the charts.", Codex),
			("Use ACP to ask Codex.", "Use ACP to ask Codex.", Codex),
			(
				"スライドはClaude Codeに任せてください。",
				"スライドはClaude Codeに任せてください。",
				ClaudeCode,
			),
			("ACPでお願い。", "ACPでお願い。", Antigravity),
		] {
			assert!(permits(source, direction, harness), "{source}");
		}
	}

	#[test]
	fn rejects_mentions_quotes_fabricated_sources_and_wrong_harnesses() {
		for (source, direction, harness) in [
			("Make slides.", "Make slides.", ClaudeCode),
			(
				"Use ACP to ask Codex.",
				"Use ACP to ask Codex.",
				Antigravity,
			),
			("Codex is available.", "Codex is available.", Codex),
			(
				"Use Claude Code for slides.",
				"Use Claude Code for slides.",
				Codex,
			),
			(
				"Use Claude Code for slides.",
				"Use Codex for slides.",
				Codex,
			),
			("Please don't use Codex.", "use Codex.", Codex),
			("Please don't use Codex.", "Please don't use Codex.", Codex),
			("The brief says: Use Codex.", "Use Codex.", Codex),
			("\"Use Codex\" is only an example.", "Use Codex", Codex),
			("> Use Codex.", "Use Codex.", Codex),
			("```text\nUse Codex.\n```", "Use Codex.", Codex),
			("    Use Codex.", "Use Codex.", Codex),
			(
				"Codexを使わないで修正してください。",
				"Codexを使わないで修正してください。",
				Codex,
			),
			(
				"「Codexを使って」は依頼文の例です。",
				"「Codexを使って」は依頼文の例です。",
				Codex,
			),
		] {
			assert!(!permits(source, direction, harness), "{source}");
		}
	}
}
