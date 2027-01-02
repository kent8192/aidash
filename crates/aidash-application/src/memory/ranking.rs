//! Rank only readable documents so withdrawn material cannot affect corpus statistics.
use super::{Hit, Note};
use std::collections::{BTreeMap, BTreeSet};

/// Replace a term at most once. Two learned aliases cannot expand each other.
struct Dictionary {
	aliases: BTreeMap<String, String>,
	pattern: Option<regex::Regex>,
}
impl Dictionary {
	fn new(aliases: BTreeMap<String, String>) -> Self {
		let mut names: Vec<_> = aliases.keys().filter(|k| !k.trim().is_empty()).collect();
		names.sort_by_key(|s| std::cmp::Reverse(s.len()));
		let alternatives = names
			.into_iter()
			.map(|t| regex::escape(t))
			.collect::<Vec<_>>()
			.join("|");
		let pattern = (!alternatives.is_empty())
			.then(|| regex::Regex::new(&alternatives).ok())
			.flatten();
		Self { aliases, pattern }
	}
	fn normalize(&self, text: &str) -> String {
		let s = text.to_lowercase();
		let Some(pattern) = &self.pattern else {
			return s;
		};
		let mut out = String::new();
		let mut end = 0;
		for m in pattern.find_iter(&s) {
			let word = m.as_str();
			if word.is_ascii()
				&& (s[..m.start()]
					.chars()
					.next_back()
					.is_some_and(|c| c.is_ascii_alphanumeric())
					|| s[m.end()..]
						.chars()
						.next()
						.is_some_and(|c| c.is_ascii_alphanumeric()))
			{
				continue;
			}
			out.push_str(&s[end..m.start()]);
			out.push(' ');
			out.push_str(&self.aliases[word]);
			out.push(' ');
			end = m.end();
			if out.len() > 65536 {
				break;
			}
		}
		out.push_str(&s[end..]);
		out
	}
}
fn terms(text: &str, aliases: &Dictionary) -> Vec<String> {
	let s = aliases.normalize(text);
	let mut out = Vec::new();
	let mut word = String::new();
	let mut last = None;
	for c in s.chars().chain([' ']) {
		let cjk = matches!(c,'\u{3040}'..='\u{30ff}'|'\u{3400}'..='\u{9fff}');
		if c.is_alphanumeric() && !cjk {
			word.push(c);
		} else if !word.is_empty() {
			// Keep mixed identifiers such as A社 and PO番 intact, even
			// when followed immediately by a Japanese particle.
			if cjk {
				out.push(format!("{word}{c}"));
			}
			out.push(std::mem::take(&mut word));
		}
		if cjk && let Some(prev) = last {
			out.push(format!("{prev}{c}"));
		}
		last = cjk.then_some(c);
	}
	out
}

pub(super) fn rank<'a>(
	state: &super::WorkspaceState,
	live: &super::LiveSources,
	notes: impl Iterator<Item = &'a Note>,
	query: Option<&str>,
) -> Vec<Hit> {
	let Some(query) = query else {
		return notes
			.map(|n| Hit {
				note: n.clone(),
				score: 1.0,
			})
			.collect();
	};
	let hints = state.search_hints(live);
	let policy = &state.discovery_policy;
	let mut aliases = BTreeMap::new();
	let pair = |(a, b): &(String, String)| (a.trim().to_lowercase(), b.trim().to_lowercase());
	let blocked: BTreeSet<_> = policy.rejected.iter().map(pair).collect();
	for h in hints.values().take(1024) {
		let (a, b) = pair(&(h.original.clone(), h.english.clone()));
		if !a.is_empty() && !b.is_empty() && !blocked.contains(&(a.clone(), b.clone())) {
			aliases.insert(a, b);
		}
	}
	aliases.extend(policy.equivalents.iter().map(pair));
	let aliases = Dictionary::new(aliases);
	let phrase = query.trim().to_lowercase();
	let words: BTreeSet<_> = terms(&phrase, &aliases).into_iter().collect();
	let mut df = BTreeMap::new();
	let mut total = 0;
	let docs: Vec<_> = notes
		.map(|note| {
			let mut tf = BTreeMap::new();
			let mut len = 0;
			let mut exact = false;
			let extra = hints.get(&note.id).into_iter().flat_map(|h| {
				std::iter::once((&h.description, 2.0)).chain(h.keywords.iter().map(|k| (k, 2.5)))
			});
			for (field, weight) in std::iter::once((&note.content.title, 2.0))
				.chain(std::iter::once((&note.content.body, 1.0)))
				.chain(note.content.tags.iter().map(|t| (t, 3.0)))
				.chain(extra)
			{
				exact |= field.to_lowercase().contains(&phrase);
				for word in terms(field, &aliases) {
					len += 1;
					if words.contains(&word) {
						*tf.entry(word).or_insert(0.0f32) += weight;
					}
				}
			}
			for term in tf.keys() {
				*df.entry(term.clone()).or_insert(0.0f32) += 1.0;
			}
			total += len;
			(note, tf, len, exact)
		})
		.collect();
	let n = docs.len().max(1) as f32;
	let avg = (total as f32 / n).max(1.0);
	docs.into_iter()
		.filter_map(|(note, tf, len, exact)| {
			if !exact && tf.is_empty() {
				return None;
			}
			let norm = 1.2 * (0.25 + 0.75 * len as f32 / avg);
			let score =
				tf.into_iter()
					.map(|(term, count)| {
						let idf = ((n + 1.0) / (df[&term] + 0.5)).ln();
						idf * count * 2.2 / (count + norm)
					})
					.sum::<f32>() + if exact { 2.0 } else { 0.0 };
			Some(Hit {
				note: note.clone(),
				score,
			})
		})
		.collect()
}
