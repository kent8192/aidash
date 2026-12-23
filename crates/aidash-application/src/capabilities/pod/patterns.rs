//! The Runner's path patterns (`runner/crates/aidash-pod-helper/src/files/walk.rs`),
//! so a saved tree selects the files a live Pod selects. Keep both in step.
use regex::{Regex, RegexSet, RegexSetBuilder};

/// Compile a shell-style pattern. In a `search` it covers the whole path and
/// `*` also takes `/`. Otherwise it follows `.gitignore`: one without a `/`
/// matches at any depth, `*` stays inside one component and `**` does not.
pub(super) fn glob(source: &str, search: bool) -> Result<Regex, regex::Error> {
	Regex::new(&translate(source, search))
}

fn translate(source: &str, search: bool) -> String {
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
	pattern
}

/// One include or exclude rule.
pub(super) struct Rule {
	matcher: Regex,
	directory: bool,
}

impl Rule {
	pub(super) fn new(source: &str) -> Result<Self, regex::Error> {
		Ok(Self {
			matcher: glob(source, false)?,
			directory: source.ends_with('/'),
		})
	}

	/// Whether the rule takes in the file `path`.
	pub(super) fn matches(&self, path: &str) -> bool {
		if !self.directory {
			return self.matcher.is_match(path);
		}
		parents(path).any(|parent| self.matcher.is_match(parent))
	}
}

fn parents(path: &str) -> impl Iterator<Item = &str> {
	path.match_indices('/').map(|(end, _)| &path[..end])
}

/// The largest compiled form of one directory's ignore rules.
const COMPILED_RULES: usize = 64 << 20;

/// The rules of one directory's ignore files, compiled together: a server
/// holds them for every directory of a tree a Task wrote.
#[derive(Default)]
pub(super) struct IgnoreRules {
	set: RegexSet,
	/// Whether each rule is for directories only, and whether it is negated.
	kinds: Vec<(bool, bool)>,
}

impl IgnoreRules {
	/// The rule lines of an ignore file.
	pub(super) fn lines(text: &str) -> impl Iterator<Item = &str> {
		text.lines()
			.map(|mut line| {
				while line.ends_with(' ') && !line.ends_with("\\ ") {
					line = &line[..line.len() - 1];
				}
				line
			})
			.filter(|line| !line.is_empty() && !line.starts_with('#'))
	}

	/// Compile rule `lines`, the later ones outranking the earlier.
	pub(super) fn new(lines: &[String]) -> Result<Self, regex::Error> {
		let rules = || {
			lines.iter().map(|line| {
				let source = line.strip_prefix('!').unwrap_or(line);
				(source, line.starts_with('!'))
			})
		};
		Ok(Self {
			set: RegexSetBuilder::new(rules().map(|(source, _)| translate(source, false)))
				.size_limit(COMPILED_RULES)
				.build()?,
			kinds: rules()
				.map(|(source, negated)| (source.ends_with('/'), negated))
				.collect(),
		})
	}

	/// Whether the last rule for `path` ignores it; `None` when no rule is.
	pub(super) fn verdict(&self, path: &str, is_directory: bool) -> Option<bool> {
		let last = |path: &str, wanted: &dyn Fn(bool) -> bool| {
			self.set
				.matches(path)
				.into_iter()
				.filter(|&rule| wanted(self.kinds[rule].0))
				.next_back()
		};
		let mut found = last(path, &|directory| !directory || is_directory);
		if self.kinds.iter().any(|(directory, _)| *directory) {
			for parent in parents(path) {
				found = found.max(last(parent, &|directory| directory));
			}
		}
		found.map(|rule| !self.kinds[rule].1)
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
		assert_eq!(Rule::new(pattern).unwrap().matches(path), matches);
	}
}
