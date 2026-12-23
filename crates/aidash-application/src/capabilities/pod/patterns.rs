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
				while let Some(c) = chars.next() {
					if c == '\\' {
						// The next character itself, never a regex class like `\w`.
						let literal = chars.next_if(|&c| c != ']').unwrap_or(c);
						pattern.push_str(&regex::escape(&literal.to_string()));
						continue;
					}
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

/// The compiled size one directory's ignore rules may take, for each rule and
/// for each byte of them. It follows the source, so the limits on a listing's
/// rules also bound what all its directories hold together.
const COMPILED_RULE: usize = 8 << 10;
const COMPILED_RULE_BYTE: usize = 512;
/// The most a directory's rules take for a matching cache.
const MATCH_CACHE: usize = 2 << 20;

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
		let bytes: usize = lines.iter().map(String::len).sum();
		let size = lines.len() * COMPILED_RULE + bytes * COMPILED_RULE_BYTE;
		Ok(Self {
			set: RegexSetBuilder::new(rules().map(|(source, _)| translate(source, false)))
				.size_limit(size)
				.dfa_size_limit(size.min(MATCH_CACHE))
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
	#[case::class_escape_is_literal(r"[\w]", "a", false)]
	#[case::class_escaped_letter(r"[\w]", "w", true)]
	#[case::class_escaped_dash(r"[a\-z]", "b", false)]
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

	#[rstest]
	#[case::file_rule(&["*.tmp", "!keep.tmp"], "keep.tmp", false, Some(false))]
	#[case::later_directory_rule(&["generated/", "!generated/"], "generated/out", false, Some(false))]
	#[case::later_ignore(&["!generated/", "generated/"], "generated/out", false, Some(true))]
	#[case::directory_itself(&["generated/"], "generated", true, Some(true))]
	#[case::no_rule(&["generated/"], "generated", false, None)]
	fn the_last_ignore_rule_for_a_path_decides(
		#[case] lines: &[&str],
		#[case] path: &str,
		#[case] is_directory: bool,
		#[case] verdict: Option<bool>,
	) {
		let lines: Vec<_> = lines.iter().map(|line| line.to_string()).collect();
		assert_eq!(
			IgnoreRules::new(&lines)
				.unwrap()
				.verdict(path, is_directory),
			verdict
		);
	}

	#[rstest]
	#[case::wildcards("**/node_modules/**/*.min.js")]
	#[case::classes("*.[!0-9][^a-z]?")]
	#[case::one_star("*")]
	#[case::accents("ドキュメント/**/*.草稿")]
	fn a_common_ignore_rule_fits_its_compiled_size(#[case] rule: &str) {
		assert!(IgnoreRules::new(&[rule.to_owned()]).is_ok());
	}
}
