//! Takes secrets out of what an adapter reports, so that the rest of a step can be shown.
use super::*;
use regex::{Captures, Regex, Replacer};
use std::{borrow::Cow, ops::Range, sync::LazyLock};

/// What stands where a secret or the path of a credential was.
pub const REDACTED: &str = "[REDACTED]";

/// Types and empty values that source code writes behind `token:`.
const NOT_A_VALUE: [&str; 14] = [
	"String",
	"str",
	"string",
	"number",
	"boolean",
	"bool",
	"bytes",
	"None",
	"nil",
	"null",
	"undefined",
	"true",
	"false",
	REDACTED,
];

fn regex(pattern: &str) -> Regex {
	Regex::new(pattern).expect("valid pattern")
}

/// Colours and cursor movements of a terminal. They hide what they divide.
static TERMINAL: LazyLock<Regex> =
	LazyLock::new(|| regex(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))"));
static URL_ACCOUNT: LazyLock<Regex> =
	LazyLock::new(|| regex(r#"([A-Za-z][A-Za-z0-9+.-]*://)[^\s/?#"'<>]+@"#));
/// A character that JSON or a shell writes as an escape, like the end of a line. Its letter is not
/// part of the word that follows.
const ESCAPE: &str = r"\\(?:u[0-9A-Fa-f]{4}|x[0-9A-Fa-f]{2}|[0-7]{1,3}|[abefnrtv])";
static ESCAPED: LazyLock<Regex> = LazyLock::new(|| regex(&format!("^{ESCAPE}")));

/// Keys of OpenAI, Anthropic, GitHub, Google, AWS and Slack, and signed web tokens.
static KEY_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
	const KEYS: &str = concat!(
		r"sk-[A-Za-z0-9_-]{16,}|gh[pousr]_[A-Za-z0-9]{20,}",
		r"|github_pat_[A-Za-z0-9_]{20,}|AIza[A-Za-z0-9_-]{20,}|A[KS]IA[A-Z0-9]{16}",
		r"|xox[a-z]-[A-Za-z0-9-]{10,}",
		r"|eyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]*",
	);
	regex(&format!("(^|[^A-Za-z0-9]|{ESCAPE})(?:{KEYS})"))
});
/// A key in PEM, also one whose last line is missing.
static PRIVATE_KEY: LazyLock<Regex> = LazyLock::new(|| {
	regex(concat!(
		r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----",
		r"(?:(?s:.*?)-----END [A-Z0-9 ]*PRIVATE KEY-----|[A-Za-z0-9+/=:,\s\\-]*)",
	))
});
static BEARER: LazyLock<Regex> =
	LazyLock::new(|| regex(&format!(r"(\b|{ESCAPE})Bearer[ \t]+[A-Za-z0-9._~+/=-]+")));
/// What a secret is called where it gets its value.
const NAME: &str = "(?:API[_-]?KEY|ACCESS[_-]?KEY|SECRET[_-]?KEY|PRIVATE[_-]?KEY|SECRET|TOKEN\
	|PASSWORD|PASSWD|CREDENTIALS?|AUTHORIZATION)";

/// Its value: in quotes, also those of a quoted JSON text, or up to what ends a word. A quote that
/// is never closed holds the rest of its line, unless it closes what began before the name. A word
/// does not begin with any of `never_first`.
fn value(never_first: &str) -> String {
	[
		r#"(\\+"[^"\r\n]*"|"(?:[^"\\\r\n]|\\.)*"|'[^'\r\n]*'"#,
		r#"|\\*"[^\s"\\,;&|)\]}][^"\r\n]*|'[^\s'\\,;&|)\]}][^'\r\n]*"#,
		r#"|(?:(?:Bearer|Basic|Token|Digest)[ \t]+)?[^\s"'&,;:=>\\"#,
		never_first,
		r#"][^\s"'&,;\\]*)"#,
	]
	.concat()
}

/// `API_KEY=…`, `"password": "…"` and `Authorization: Basic …`.
static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
	regex(&format!(
		r#"(?i)({NAME}\\*["']?[ \t]*(?::=|=|:)[ \t]*){}"#,
		value("")
	))
});
/// `--password …`, also as two items of a JSON array. A line of a diff begins with one `-` too.
static FLAG: LazyLock<Regex> = LazyLock::new(|| {
	regex(&format!(
		r#"(?i)((?:(?:^|[\s"'(=]|{ESCAPE})--|[ \t"'(=]-)(?:[a-z0-9]+[_-])*{NAME}(?:[ \t]+|\\*["'][ \t]*,\s*)){}"#,
		value("-")
	))
});
/// The longest run of characters that a path is written with.
static WORD: LazyLock<Regex> = LazyLock::new(|| regex(r"[\p{Alphabetic}\p{N}/._~-]+"));
/// The same for an External Agent, whose home directory is its signed-in account.
static WORD_WITH_HOME: LazyLock<Regex> =
	LazyLock::new(|| regex(r"(?:\$\{HOME\}|\$HOME|[\p{Alphabetic}\p{N}/._~-])+"));

/// `text` without secrets, credential paths and characters that nobody sees.
///
/// [`RunActivity::record`] accepts what this returns, and text without any of those comes back as
/// it is.
pub fn redact_text(text: &str, harness: HarnessKind) -> String {
	let text = replaced(&TERMINAL, Cow::Borrowed(text), "");
	let text = visible(text);
	let text = replaced(&URL_ACCOUNT, text, "${1}[REDACTED]@");
	let text = replaced(&PRIVATE_KEY, text, REDACTED);
	let text = replaced(&KEY_TOKEN, text, "${1}[REDACTED]");
	let text = replaced(&BEARER, text, "${1}Bearer [REDACTED]");
	let text = replaced(&ASSIGNMENT, text, hide_value);
	let text = replaced(&FLAG, text, hide_value);
	// Last: a secret that goes away can leave a path behind that starts at the root.
	without_credential_paths(&text, harness)
}

/// Take out of a step what [`RunActivity::record`] would refuse it for, and any secret.
pub fn redact_activity(new: &mut NewActivity, harness: HarnessKind) {
	new.label = redact_text(&new.label, harness);
	new.status = new
		.status
		.take()
		.map(|status| redact_text(&status, harness));
	new.payload = redact_fields(std::mem::take(&mut new.payload), harness);
}

/// The same for structured values, names of fields included.
pub fn redact_value(value: Value, harness: HarnessKind) -> Value {
	match value {
		Value::String(text) => Value::String(redact_text(&text, harness)),
		Value::Array(items) => items
			.into_iter()
			.map(|item| redact_value(item, harness))
			.collect(),
		Value::Object(fields) => Value::Object(redact_fields(fields, harness)),
		plain => plain,
	}
}

fn redact_fields(fields: Map<String, Value>, harness: HarnessKind) -> Map<String, Value> {
	fields
		.into_iter()
		.map(|(key, value)| (redact_text(&key, harness), redact_value(value, harness)))
		.collect()
}

fn replaced<'a>(pattern: &Regex, text: Cow<'a, str>, with: impl Replacer) -> Cow<'a, str> {
	let changed = match pattern.replace_all(&text, with) {
		Cow::Borrowed(_) => None,
		Cow::Owned(changed) => Some(changed),
	};
	changed.map_or(text, Cow::Owned)
}

fn hide_value(found: &Captures<'_>) -> String {
	let (name, value) = (&found[1], &found[2]);
	let is_quote = |c| matches!(c, '\\' | '"' | '\'');
	let bare = value.trim_start_matches(is_quote);
	let opening = &value[..value.len() - bare.len()];
	let secret = bare.trim_end_matches(is_quote);
	let closing = &bare[secret.len()..];
	if secret.is_empty() || NOT_A_VALUE.contains(&secret) {
		return found[0].to_owned();
	}
	format!("{name}{opening}{REDACTED}{closing}")
}

/// Nobody sees a control character, so it does not divide a path.
fn visible(text: Cow<'_, str>) -> Cow<'_, str> {
	let is_hidden = |c: char| c.is_control() && !c.is_whitespace();
	if text.contains(is_hidden) {
		Cow::Owned(text.replace(is_hidden, ""))
	} else {
		text
	}
}

fn without_credential_paths(text: &str, harness: HarnessKind) -> String {
	let mut kept = String::with_capacity(text.len());
	let mut end = 0;
	for path in credential_paths(text, harness) {
		kept.push_str(&text[end..path.start]);
		kept.push_str(REDACTED);
		end = path.end;
	}
	kept.push_str(&text[end..]);
	kept
}

/// Whether a path anywhere in `text` leads to where credentials are mounted.
pub(super) fn text_names_credentials(text: &str, harness: HarnessKind) -> bool {
	credential_paths(&visible(Cow::Borrowed(text)), harness)
		.next()
		.is_some()
}

/// The same for any text in `value`, names of fields included.
pub fn names_credentials(value: &Value, harness: HarnessKind) -> bool {
	any_text(value, &|text| text_names_credentials(text, harness))
}

/// The paths in `text` that lead to where credentials are mounted. It reads paths that are written
/// out; a command that puts one together is for the sandbox to refuse.
fn credential_paths(text: &str, harness: HarnessKind) -> impl Iterator<Item = Range<usize>> {
	let words = if harness.is_external() {
		&WORD_WITH_HOME
	} else {
		&WORD
	};
	words.find_iter(text).filter_map(move |word| {
		let backslash = word.start().checked_sub(1);
		let start = backslash
			.and_then(|at| {
				ESCAPED
					.find(text.get(at..)?)
					.map(|escape| at + escape.end())
			})
			.unwrap_or(word.start());
		let word = start..word.end();
		let path = text.get(word.clone())?;
		// A flag may have its path attached, as in `-C/run/secrets`.
		let first = path.find(['/', '$'])?;
		let flag = if path.starts_with('-') { first } else { 0 };
		let path = &path[flag..];
		let leads = match path.strip_prefix('~') {
			Some(rest) if rest.starts_with('/') => harness.is_external(),
			_ if path.contains('$') => leads_to_credentials(
				&path
					.replace("${HOME}", "/profile")
					.replace("$HOME", "/profile"),
			),
			_ => leads_to_credentials(path),
		};
		leads.then_some(word.start + flag..word.end)
	})
}

/// Whether `path` is in one of [`CREDENTIAL_ROOTS`]. A relative one that climbs out of where it
/// starts is read from the root, because nothing here tells which directory that is.
fn leads_to_credentials(path: &str) -> bool {
	let mut from_root = path.starts_with('/');
	let mut parts = Vec::new();
	for part in path.split('/') {
		match part {
			"" | "." => {}
			".." => from_root |= parts.pop().is_none(),
			part => parts.push(part),
		}
	}
	if !from_root {
		return false;
	}
	let path = format!("/{}/", parts.join("/"));
	CREDENTIAL_ROOTS.iter().any(|root| path.starts_with(root))
}

#[cfg(test)]
mod tests;
