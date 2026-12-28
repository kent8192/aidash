use super::*;
use rstest::rstest;

fn cursor() -> SearchCursor {
	SearchCursor {
		query: "q".into(),
		node: "team".into(),
		path: "books/b.txt".into(),
		line: 12,
	}
}

#[test]
fn a_cursor_round_trips_for_the_same_query_only() {
	let encoded = cursor().encode();
	assert_eq!(SearchCursor::decode(&encoded, "q").unwrap(), cursor());
	assert!(matches!(
		SearchCursor::decode(&encoded, "other"),
		Err(Error::ToolRefused(_))
	));
	assert!(matches!(
		SearchCursor::decode("%%%", "q"),
		Err(Error::ToolRefused(_))
	));
}

/// The lines of `text` when it arrives in parts of `part` bytes, up to its end
/// or its first line that is too long, and the most bytes held at once.
fn read_in_parts(text: &[u8], part: usize) -> (Vec<Vec<u8>>, bool, usize) {
	let mut parts = text.chunks(part).peekable();
	let mut lines = Lines::default();
	let mut read = Vec::new();
	let mut held = 0;
	loop {
		match lines.next() {
			Line::More => {
				let part = parts.next().unwrap_or_default();
				lines.push(part, parts.peek().is_none());
				held = held.max(lines.bytes.len());
			}
			Line::Read(line) => read.push(line.to_vec()),
			Line::TooLong => return (read, true, held),
			Line::End => return (read, false, held),
		}
	}
}

#[test]
fn a_line_longer_than_the_bound_is_never_held_whole() {
	let mut text = b"short\n".to_vec();
	text.extend(std::iter::repeat_n(b'x', 4 * SEARCH_LINE_BYTES));
	text.extend(b"\nafter\n");
	let (lines, too_long, held) = read_in_parts(&text, 1024);
	assert_eq!(lines, [b"short\n"]);
	assert!(too_long);
	assert!(held <= SEARCH_LINE_BYTES + 1024, "{held}");
}

fn candidate(size: u64, text: bool, skip: usize) -> Candidate {
	Candidate {
		entry: Uuid::new_v4(),
		node: "team".into(),
		path: "a".into(),
		version: 1,
		digest: "d".into(),
		media_type: "text/plain".into(),
		text: text.then(|| StoredBlob::new("acme", "d", size)),
		skip,
	}
}

#[test]
fn a_plan_ends_at_what_one_call_reads_at_most() {
	let mut plan = Plan::new(2);
	// What an earlier part left of a file is unknown, so it does not count.
	plan.push(candidate(SEARCH_SCAN_BYTES, true, 1));
	plan.push(candidate(SEARCH_SCAN_BYTES - 1, true, 0));
	assert!(!plan.is_full());
	plan.push(candidate(1, true, 0));
	assert!(plan.is_full());

	let mut plan = Plan::new(2);
	plan.push(candidate(SEARCH_SCAN_BYTES, false, 0));
	assert!(!plan.is_full());
	plan.push(candidate(1, false, 0));
	assert!(plan.is_full());
}
