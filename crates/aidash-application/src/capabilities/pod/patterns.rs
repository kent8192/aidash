//! The Runner's path patterns (`runner/crates/aidash-pod-helper/src/files/walk.rs`),
//! so a saved tree selects the files a live Pod selects. Keep both in step.
use regex::Regex;

/// Compile a shell-style pattern. In a `search` it covers the whole path and
/// `*` also takes `/`. Otherwise it follows `.gitignore`: one without a `/`
/// matches at any depth, `*` stays inside one component and `**` does not.
pub(super) fn glob(source: &str, search: bool) -> Result<Regex, regex::Error> {
	let mut pattern = String::from("(?s)^");
	if !search && !source.trim_end_matches('/').contains('/') {
		pattern.push_str("(?:.*/)?");
	}
	let source = if search {
		source
	} else {
		source.trim_matches('/')
	};
	let mut chars = source.chars().peekable();
	while let Some(c) = chars.next() {
		match c {
			'*' if search => pattern.push_str(".*"),
			'*' if chars.next_if_eq(&'*').is_some() => {
				pattern.push_str(if chars.next_if_eq(&'/').is_some() {
					"(?:.*/)?"
				} else {
					".*"
				});
			}
			'*' => pattern.push_str("[^/]*"),
			'?' => pattern.push_str(if search { "." } else { "[^/]" }),
			'[' if chars.clone().any(|c| c == ']') => {
				pattern.push('[');
				if chars.next_if_eq(&'!').is_some() {
					pattern.push('^');
				}
				for c in chars.by_ref() {
					pattern.push(c);
					if c == ']' {
						break;
					}
				}
			}
			_ => {
				let c = if !search && c == '\\' {
					chars.next().unwrap_or(c)
				} else {
					c
				};
				pattern.push_str(&regex::escape(&c.to_string()));
			}
		}
	}
	pattern.push_str("\\z");
	Regex::new(&pattern)
}

/// One include, exclude or ignore rule.
pub(super) struct Rule {
	matcher: Regex,
	directory: bool,
	pub(super) negated: bool,
}

impl Rule {
	pub(super) fn new(source: &str, negated: bool) -> Result<Self, regex::Error> {
		Ok(Self {
			matcher: glob(source, false)?,
			directory: source.ends_with('/'),
			negated,
		})
	}

	/// The rules of an ignore file.
	pub(super) fn of_file(text: &str) -> Result<Vec<Self>, regex::Error> {
		text.lines()
			.map(|mut line| {
				while line.ends_with(' ') && !line.ends_with("\\ ") {
					line = &line[..line.len() - 1];
				}
				line
			})
			.filter(|line| !line.is_empty() && !line.starts_with('#'))
			.map(|line| {
				Self::new(
					line.strip_prefix('!').unwrap_or(line),
					line.starts_with('!'),
				)
			})
			.collect()
	}

	pub(super) fn matches(&self, path: &str, is_directory: bool) -> bool {
		if !self.directory {
			return self.matcher.is_match(path);
		}
		(is_directory && self.matcher.is_match(path))
			|| path
				.match_indices('/')
				.any(|(end, _)| self.matcher.is_match(&path[..end]))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	#[case::any_depth_needs_a_slash("**/*.rs", "main.rs", false)]
	#[case::star_takes_a_slash("*.rs", "src/main.rs", true)]
	#[case::nested("**/*.rs", "src/main.rs", true)]
	#[case::class("*.[ch]", "hello.c", true)]
	#[case::negated_class("*.[!ch]", "hello.c", false)]
	#[case::negated_range("*.[!0-9]", "hello.c", true)]
	#[case::open_bracket("a[b", "a[b", true)]
	#[case::dot_is_literal("a.c", "abc", false)]
	#[case::whole_path("src", "src/main.rs", false)]
	fn a_search_glob_matches_as_the_runner_does(
		#[case] pattern: &str,
		#[case] path: &str,
		#[case] matches: bool,
	) {
		assert_eq!(glob(pattern, true).unwrap().is_match(path), matches);
	}

	#[rstest]
	#[case::any_depth("*.tmp", "a/b.tmp", true)]
	#[case::one_component("a/*.tmp", "a/b/c.tmp", false)]
	#[case::recursive("a/**/c.tmp", "a/c.tmp", true)]
	#[case::directory("generated/", "a/generated/out", true)]
	#[case::not_a_file("generated/", "generated", false)]
	fn a_rule_matches_as_the_runner_does(
		#[case] pattern: &str,
		#[case] path: &str,
		#[case] matches: bool,
	) {
		assert_eq!(
			Rule::new(pattern, false).unwrap().matches(path, false),
			matches
		);
	}
}
