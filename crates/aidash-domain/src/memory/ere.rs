//! POSIX ERE subset for document search (ADR 0217).
//!
//! UTF-8 is preserved byte-for-byte, including width and combining characters.
//! Optional case folding uses Unicode simple folding. POSIX named classes
//! (including alpha and digit) are ASCII, ranges use scalar order. LF separates
//! lines for ^ and $, dot excludes LF, and a literal LF can span lines.
//! Supports grouping, alternation, greedy * + ? and {m}, {m,}, {m,n} up to
//! 255. Only ERE punctuation may be backslash-quoted. Inside brackets use
//! single characters, ranges or POSIX classes, with optional leading negation.
//! No locale elements, set operations, empty branches or Perl extensions.
//!
//! Returns the leftmost-longest match per matching document, with an exclusive
//! UTF-8 byte end. Only complete documents are searched, in input order.
use regex_automata::{
	nfa::thompson::{NFA, State, WhichCaptures},
	util::{primitives::StateID, syntax},
};
use std::{
	ops::Range,
	str::Chars,
	time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy)]
pub struct Limits {
	pub max_pattern_bytes: usize,
	pub max_nfa_size_bytes: usize,
	pub max_scan_duration: Duration,
	pub max_documents: usize,
	pub max_total_scanned_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit<'a> {
	pub document: usize,
	pub bytes: Range<usize>,
	pub from_line: usize,
	pub through_line: usize,
	/// Complete touched lines, excluding their final LF.
	pub snippet: &'a str,
}

#[derive(Debug, Default)]
pub struct Scan<'a> {
	pub hits: Vec<Hit<'a>>,
	pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EreError {
	#[error("invalid or unsupported POSIX ERE")]
	Syntax,
	#[error("memory pattern exceeds byte limit")]
	PatternLimit,
	#[error("memory pattern exceeds compiled size limit")]
	NfaLimit,
}

use EreError::Syntax;

fn interval(input: &mut Chars<'_>, output: &mut String) -> Result<(), EreError> {
	let (bounds, rest) = input.as_str().split_once('}').ok_or(Syntax)?;
	let (lo, hi) = bounds.split_once(',').unwrap_or((bounds, bounds));
	let number = |s: &str| {
		if !s.bytes().all(|b| b.is_ascii_digit()) {
			return Err(Syntax);
		}
		s.parse::<u8>().map_err(|_| Syntax)
	};
	let min = number(lo)?;
	if !hi.is_empty() && number(hi)? < min {
		return Err(Syntax);
	}
	output.push('{');
	output.push_str(bounds);
	output.push('}');
	*input = rest.chars();
	Ok(())
}

fn bracket(input: &mut Chars<'_>, output: &mut String) -> Result<(), EreError> {
	let raw = input.as_str();
	if raw.starts_with(['.', '='])
		&& raw
			.split_once(']')
			.is_some_and(|(v, _)| v.len() > 1 && v.as_bytes().last() == v.as_bytes().first())
	{
		return Err(Syntax);
	}
	output.push('[');
	if raw.starts_with('^') {
		input.next();
		output.push('^');
	}
	let mut any = false;
	while let Some(c) = input.next() {
		match c {
			']' if any => {
				output.push(']');
				return Ok(());
			}
			'[' => {
				let (name, rest) = input
					.as_str()
					.strip_prefix(':')
					.and_then(|s| s.split_once(":]"))
					.ok_or(Syntax)?;
				if !matches!(
					name,
					"alnum"
						| "alpha" | "blank"
						| "cntrl" | "digit"
						| "graph" | "lower"
						| "print" | "punct"
						| "space" | "upper"
						| "xdigit"
				) {
					return Err(Syntax);
				}
				output.push_str(&format!("[:{name}:]"));
				*input = rest.chars();
			}
			']' | '-' | '\\' => return Err(Syntax),
			_ => {
				if matches!(c, '&' | '~') && input.as_str().starts_with(c) {
					return Err(Syntax);
				}
				output.push_str(&format!("\\x{{{:x}}}", c as u32));
				if input.as_str().starts_with('-') {
					input.next();
					let end = input.next().ok_or(Syntax)?;
					if matches!(end, '[' | ']' | '-' | '\\') || c > end {
						return Err(Syntax);
					}
					output.push_str(&format!("-\\x{{{:x}}}", end as u32));
				}
			}
		}
		any = true;
	}
	Err(Syntax)
}

/// Recognize ERE before passing canonical syntax to the Rust regex compiler.
fn translate(pattern: &str) -> Result<String, EreError> {
	let mut input = pattern.chars();
	let mut output = String::new();
	let (mut depth, mut branch, mut repeatable) = (0usize, false, false);
	while let Some(c) = input.next() {
		match c {
			'(' | '|' => {
				if c == '(' {
					depth += 1;
				} else if !branch {
					return Err(Syntax);
				}
				output.push(c);
				branch = false;
				repeatable = false;
				continue;
			}
			')' if branch && depth > 0 => {
				depth -= 1;
				output.push(c);
			}
			')' | ']' | '}' => return Err(Syntax),
			'[' => bracket(&mut input, &mut output)?,
			'\\' => {
				let escaped = input.next().ok_or(Syntax)?;
				if !r"\.^$|?*+()[]{}".contains(escaped) {
					return Err(Syntax);
				}
				output.extend(['\\', escaped]);
			}
			'?' | '+' | '*' | '{' => {
				if !repeatable {
					return Err(Syntax);
				}
				if c == '{' {
					interval(&mut input, &mut output)?;
				} else {
					output.push(c);
				}
				repeatable = false;
				continue;
			}
			_ => output.push(c),
		}
		repeatable = !matches!(c, '^' | '$');
		branch = true;
	}
	if !branch || depth != 0 {
		return Err(Syntax);
	}
	Ok(output)
}

#[derive(Debug)]
pub struct Ere {
	nfa: NFA,
	limits: Limits,
}

impl Ere {
	pub fn compile(pattern: &str, case_sensitive: bool, limits: Limits) -> Result<Self, EreError> {
		if pattern.len() > limits.max_pattern_bytes {
			return Err(EreError::PatternLimit);
		}
		let translated = translate(pattern)?;
		let nfa = NFA::compiler()
			.configure(
				NFA::config()
					.which_captures(WhichCaptures::None)
					.nfa_size_limit(Some(limits.max_nfa_size_bytes)),
			)
			.syntax(
				syntax::Config::new()
					.case_insensitive(!case_sensitive)
					.multi_line(true),
			)
			.build(&translated)
			.map_err(|err| {
				if err.size_limit().is_some() {
					EreError::NfaLimit
				} else {
					Syntax
				}
			})?;
		if nfa.memory_usage() > limits.max_nfa_size_bytes {
			return Err(EreError::NfaLimit);
		}
		Ok(Self { nfa, limits })
	}

	pub fn scan<'a>(&self, documents: impl IntoIterator<Item = &'a str>) -> Scan<'a> {
		self.scan_since(documents, Instant::now())
	}
	/// Keep one deadline across separately fetched and authorized documents.
	pub fn scan_since<'a>(
		&self,
		documents: impl IntoIterator<Item = &'a str>,
		start: Instant,
	) -> Scan<'a> {
		let mut result = Scan::default();
		let mut remaining = self.limits.max_total_scanned_bytes;
		for (document, body) in documents.into_iter().enumerate() {
			if document >= self.limits.max_documents
				|| body.len() > remaining
				|| start.elapsed() >= self.limits.max_scan_duration
			{
				result.truncated = true;
				break;
			}
			remaining -= body.len();
			let Ok(hit) = self.find(body, start) else {
				result.truncated = true;
				break;
			};
			if let Some(bytes) = hit {
				let first = body[..bytes.start].rfind('\n').map_or(0, |i| i + 1);
				let last = if !bytes.is_empty() && body[..bytes.end].ends_with('\n') {
					bytes.end - 1
				} else {
					bytes.end
				};
				let end = body[last..].find('\n').map_or(body.len(), |i| last + i);
				let from_line = 1 + body[..first].matches('\n').count();
				let snippet = &body[first..end];
				let through_line = from_line + snippet.matches('\n').count();
				if start.elapsed() >= self.limits.max_scan_duration {
					result.truncated = true;
					break;
				}
				result.hits.push(Hit {
					document,
					bytes,
					from_line,
					through_line,
					snippet,
				});
			}
		}
		result
	}

	// Thompson simulation over Rust regex's NFA. Process starts oldest first:
	// a later start at the same state and offset cannot win. Each state is
	// expanded at most once per byte, including epsilon cycles. Unlike find_iter
	// this permits deadline checks inside a single long match.
	fn find(&self, body: &str, start: Instant) -> Result<Option<Range<usize>>, ()> {
		let mut seen = vec![usize::MAX; self.nfa.states().len()];
		let mut current = Vec::new();
		let mut next = Vec::new();
		let mut stack = Vec::<StateID>::new();
		let mut best: Option<Range<usize>> = None;
		for at in 0..=body.len() {
			if best.is_none() && body.is_char_boundary(at) {
				current.push((self.nfa.start_anchored(), at));
			}
			for (seed, from) in current.drain(..) {
				stack.push(seed);
				while let Some(id) = stack.pop() {
					if start.elapsed() >= self.limits.max_scan_duration {
						return Err(());
					}
					if seen[id.as_usize()] == at {
						continue;
					}
					seen[id.as_usize()] = at;
					let dest = match self.nfa.state(id) {
						State::Match { .. } => {
							if best.as_ref().is_none_or(|r| from <= r.start) {
								best = Some(from..at);
							}
							continue;
						}
						State::Fail => continue,
						State::Union { alternates } => {
							stack.extend(alternates.iter().copied());
							continue;
						}
						State::BinaryUnion { alt1, alt2 } => {
							stack.extend([*alt1, *alt2]);
							continue;
						}
						State::Look { look, next } => {
							if self.nfa.look_matcher().matches(*look, body.as_bytes(), at) {
								stack.push(*next);
							}
							continue;
						}
						State::Capture { next, .. } => {
							stack.push(*next);
							continue;
						}
						State::ByteRange { trans } => {
							trans.matches(body.as_bytes(), at).then_some(trans.next)
						}
						State::Sparse(s) => s.matches(body.as_bytes(), at),
						State::Dense(d) => d.matches(body.as_bytes(), at),
					};
					if let Some(dest) = dest {
						next.push((dest, from));
					}
				}
			}
			if best.is_some() && next.is_empty() {
				break;
			}
			std::mem::swap(&mut current, &mut next);
		}
		Ok(best)
	}
}

#[cfg(test)]
mod tests;
