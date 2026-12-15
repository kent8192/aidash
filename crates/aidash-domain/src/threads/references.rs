//! Immutable excerpts of Cards named in a request.
use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

pub fn numbers(request: &str) -> Result<Vec<i64>> {
	let mut seen = BTreeSet::new();
	let mut numbers = Vec::new();
	for (start, prefix) in request.match_indices("@T-") {
		let tail = &request[start + prefix.len()..];
		let len = tail.bytes().take_while(u8::is_ascii_digit).count();
		if len == 0 {
			continue;
		}
		let number = tail[..len]
			.parse::<i64>()
			.map_err(|_| Error::Invalid("referenced Thread".into()))?;
		if seen.insert(number) {
			numbers.push(number);
		}
	}
	Ok(numbers)
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Reference {
	pub thread_id: Uuid,
	pub number: i64,
	pub title: String,
	pub request: Option<String>,
	pub final_answer: Option<String>,
}
impl Reference {
	pub fn snapshot(
		thread_id: Uuid,
		number: i64,
		title: &str,
		request: Option<&str>,
		answer: Option<&str>,
	) -> Self {
		let excerpt = |text: &str| text.chars().take(2000).collect();
		Self {
			thread_id,
			number,
			title: excerpt(title),
			request: request.map(excerpt),
			final_answer: answer.map(excerpt),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn references_preserve_first_mentions_and_limit_each_excerpt_by_character() {
		assert_eq!(numbers("See @T-9, @T-11 and @T-9.").unwrap(), vec![9, 11]);
		assert!(numbers("See @T-999999999999999999999999").is_err());
		let text = "港".repeat(2001);
		let snapshot = Reference::snapshot(Uuid::nil(), 9, &text, Some(&text), None);
		assert_eq!(snapshot.title, "港".repeat(2000));
		assert_eq!(snapshot.request.as_deref(), Some(snapshot.title.as_str()));
		assert!(snapshot.final_answer.is_none());
	}
}
