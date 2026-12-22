//! Aidash's own words, and the typed details they may carry.
//!
//! No function here takes a string that exists only at run time. A message is compile-time text,
//! so text from serde, SQL, HTTP, `Display` or `Debug` can reach an Agent only as a
//! [`Quote`](super::Quote).

use crate::registry::bindings::validate_alias;
use serde::Serialize;
use std::fmt::{self, Write as _};
use uuid::Uuid;

/// The longest path, in bytes, that a message carries.
const MAX_PATH_DETAIL_BYTES: usize = 1024;
/// The longest policy action name a message carries.
const MAX_ACTION_NAME_BYTES: usize = 128;

/// Text fixed when the program is compiled. An associated constant cannot hold a value made at
/// run time, not even a leaked one. [`statement!`](crate::statement),
/// [`agent_code!`](crate::agent_code) and [`field_name!`](crate::field_name) implement it.
pub trait StaticText {
	const TEXT: &'static str;
}

/// A sentence Aidash says, built by [`statement!`](crate::statement).
///
/// ```
/// use aidash_domain::{agent_result::PathDetail, statement};
/// let path = PathDetail::parse("src/lib.rs").unwrap();
/// let message = statement!("The file {path} was not read.", path = path);
/// assert_eq!(message.as_str(), "The file src/lib.rs was not read.");
/// ```
///
/// A string made at run time is not a statement.
///
/// ```compile_fail
/// use aidash_domain::statement;
/// let reason = std::env::args().collect::<String>();
/// let _ = statement!(&reason);
/// ```
///
/// Leaking it does not make it one.
///
/// ```compile_fail
/// use aidash_domain::statement;
/// let _ = statement!(String::from("text").leak());
/// ```
///
/// Nor is a `Debug` rendering, whether as the message or as a detail of it.
///
/// ```compile_fail
/// use aidash_domain::statement;
/// let error = std::fmt::Error;
/// let _ = statement!(&format!("{error:?}"));
/// ```
///
/// ```compile_fail
/// use aidash_domain::statement;
/// let error = std::fmt::Error;
/// let _ = statement!("The call was refused: {why}.", why = format!("{error:?}"));
/// ```
///
/// A statement has no conversion from a string.
///
/// ```compile_fail
/// use aidash_domain::agent_result::Statement;
/// let _ = Statement::from(String::new());
/// ```
///
/// It cannot be read from stored JSON either.
///
/// ```compile_fail
/// use aidash_domain::agent_result::Statement;
/// let _: Statement = serde_json::from_str("\"text\"").unwrap();
/// ```
///
/// A template and its details must name each other.
///
/// ```compile_fail
/// use aidash_domain::statement;
/// let _ = statement!("The item at index {index} was not accepted.");
/// ```
///
/// ```compile_fail
/// use aidash_domain::statement;
/// let _ = statement!("The item was not accepted.", index = 2_u64);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Statement(String);

impl Statement {
	/// Fill the placeholders of `T::TEXT`. Call [`statement!`](crate::statement), which checks
	/// at compile time that the template and the details match.
	#[doc(hidden)]
	pub fn render<T: StaticText>(details: &[(&str, Detail)]) -> Self {
		let mut text = String::with_capacity(T::TEXT.len());
		let mut rest = T::TEXT;
		// One pass over the template, so a detail that holds braces stays as it is.
		while let Some((before, after)) = rest.split_once('{') {
			text.push_str(before);
			let Some((name, tail)) = after.split_once('}') else {
				text.push('{');
				rest = after;
				break;
			};
			match details.iter().find(|(given, _)| *given == name) {
				Some((_, detail)) => write!(text, "{detail}"),
				None => write!(text, "{{{name}}}"),
			}
			.expect("writing to a String cannot fail");
			rest = tail;
		}
		text.push_str(rest);
		Self(text)
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl fmt::Display for Statement {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.0)
	}
}

/// A value a message names. There is no free-text kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Detail {
	Id(Uuid),
	Number(i128),
	Path(PathDetail),
	Tool(ToolName),
	Field(FieldName),
	/// The kind of permission a refusal asks for.
	Action(ActionName),
}

impl fmt::Display for Detail {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Id(id) => id.fmt(f),
			Self::Number(number) => number.fmt(f),
			Self::Path(path) => f.write_str(&path.0),
			Self::Tool(tool) => f.write_str(&tool.0),
			Self::Field(field) => f.write_str(field.0),
			Self::Action(action) => f.write_str(&action.0),
		}
	}
}

impl From<Uuid> for Detail {
	fn from(id: Uuid) -> Self {
		Self::Id(id)
	}
}

/// The type of an integer literal that names none.
impl From<i32> for Detail {
	fn from(number: i32) -> Self {
		Self::Number(number.into())
	}
}

impl From<u32> for Detail {
	fn from(number: u32) -> Self {
		Self::Number(number.into())
	}
}

impl From<u64> for Detail {
	fn from(number: u64) -> Self {
		Self::Number(number.into())
	}
}

impl From<usize> for Detail {
	fn from(number: usize) -> Self {
		Self::Number(number as i128)
	}
}

impl From<i64> for Detail {
	fn from(number: i64) -> Self {
		Self::Number(number.into())
	}
}

impl From<PathDetail> for Detail {
	fn from(path: PathDetail) -> Self {
		Self::Path(path)
	}
}

impl From<ToolName> for Detail {
	fn from(tool: ToolName) -> Self {
		Self::Tool(tool)
	}
}

impl From<FieldName> for Detail {
	fn from(field: FieldName) -> Self {
		Self::Field(field)
	}
}

impl From<ActionName> for Detail {
	fn from(action: ActionName) -> Self {
		Self::Action(action)
	}
}

/// A policy action such as `task.delegate`: two or more dot-separated words of lowercase
/// letters, digits and `_`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionName(String);

impl ActionName {
	pub fn parse(action: &str) -> Option<Self> {
		let word = |word: &str| {
			!word.is_empty()
				&& word
					.bytes()
					.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
		};
		let fits = action.len() <= MAX_ACTION_NAME_BYTES && action.contains('.');
		(fits && action.split('.').all(word)).then(|| Self(action.to_owned()))
	}
}

/// A tool name, by the rule for Tool Binding aliases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ToolName(String);

impl ToolName {
	pub fn parse(name: &str) -> Option<Self> {
		validate_alias(name).ok().map(|()| Self(name.to_owned()))
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}
}

/// A path on one line. A path may hold almost any character, so this is the one detail that
/// keeps run-time text of any wording: pass it paths only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathDetail(String);

impl PathDetail {
	pub fn parse(path: &str) -> Option<Self> {
		let fits = !path.is_empty() && path.len() <= MAX_PATH_DETAIL_BYTES;
		(fits && !path.chars().any(char::is_control)).then(|| Self(path.to_owned()))
	}
}

/// A field of an input schema, built by [`field_name!`](crate::field_name). A field the caller
/// made up is outside text and goes in a [`Quote`](super::Quote).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldName(&'static str);

impl FieldName {
	#[doc(hidden)]
	pub const fn of<T: StaticText>() -> Self {
		Self(T::TEXT)
	}
}

/// Fail compilation unless the placeholders of `template` and `names` are the same set.
#[doc(hidden)]
pub const fn check_template(template: &str, names: &[&str]) {
	assert!(names.len() <= 64, "a statement takes at most 64 details");
	let bytes = template.as_bytes();
	let mut used = 0_u64;
	let mut at = 0;
	while at < bytes.len() {
		if bytes[at] == b'{' {
			let start = at + 1;
			let mut end = start;
			while end < bytes.len() && bytes[end] != b'}' {
				end += 1;
			}
			assert!(end < bytes.len(), "a statement placeholder is not closed");
			let mut found = false;
			let mut index = 0;
			while index < names.len() {
				if is_at(bytes, start, end, names[index].as_bytes()) {
					used |= 1 << index;
					found = true;
				}
				index += 1;
			}
			assert!(found, "a statement placeholder has no detail");
			at = end;
		}
		at += 1;
	}
	let mut index = 0;
	while index < names.len() {
		assert!(
			used & (1 << index) != 0,
			"a statement does not use one of its details"
		);
		index += 1;
	}
}

/// Whether `bytes[start..end]` is `name`. `const fn` cannot compare slices.
const fn is_at(bytes: &[u8], start: usize, end: usize, name: &[u8]) -> bool {
	if end - start != name.len() {
		return false;
	}
	let mut index = 0;
	while index < name.len() {
		if bytes[start + index] != name[index] {
			return false;
		}
		index += 1;
	}
	true
}

/// Build a [`Statement`](crate::agent_result::Statement) from compile-time text. `{name}` in the
/// text is replaced by the [`Detail`](crate::agent_result::Detail) given as `name = value`.
///
/// State facts and available means in English. Do not tell the Agent what to do.
#[macro_export]
macro_rules! statement {
	($template:expr $(, $name:ident = $value:expr)* $(,)?) => {{
		struct __StatementText;
		impl $crate::agent_result::StaticText for __StatementText {
			const TEXT: &'static str = $template;
		}
		const _: () =
			$crate::agent_result::check_template($template, &[$(stringify!($name)),*]);
		$crate::agent_result::Statement::render::<__StatementText>(&[
			$((stringify!($name), $crate::agent_result::Detail::from($value))),*
		])
	}};
}

/// Build an [`AgentCode`](crate::agent_result::AgentCode) from compile-time text.
#[macro_export]
macro_rules! agent_code {
	($code:expr) => {{
		struct __AgentCodeText;
		impl $crate::agent_result::StaticText for __AgentCodeText {
			const TEXT: &'static str = $code;
		}
		$crate::agent_result::AgentCode::of::<__AgentCodeText>()
	}};
}

/// Build a [`FieldName`](crate::agent_result::FieldName) from compile-time text.
#[macro_export]
macro_rules! field_name {
	($field:expr) => {{
		struct __FieldNameText;
		impl $crate::agent_result::StaticText for __FieldNameText {
			const TEXT: &'static str = $field;
		}
		$crate::agent_result::FieldName::of::<__FieldNameText>()
	}};
}
