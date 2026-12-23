use super::*;

const LIMITS: Limits = Limits {
	max_pattern_bytes: 1024,
	max_nfa_size_bytes: 1 << 20,
	max_scan_duration: Duration::from_secs(2),
	max_documents: 3,
	max_total_scanned_bytes: 4096,
};

#[test]
fn japanese_multiline_spans_preserve_source_offsets_and_line_numbers() {
	let text = "前\n手順は\n東京です\n次";
	let pattern = Ere::compile("手順.\n(東|東京)", true, LIMITS).unwrap();
	let result = pattern.scan(["", text]);
	assert!(!result.truncated);
	assert_eq!(
		result.hits,
		[Hit {
			document: 1,
			bytes: 4..20,
			from_line: 2,
			through_line: 3,
			snippet: "手順は\n東京です"
		}]
	);
	let result = Ere::compile("^東京.*$", true, LIMITS).unwrap().scan([text]);
	assert_eq!(result.hits[0].bytes, 14..26);
	assert_eq!(result.hits[0].snippet, "東京です");
	assert!(
		Ere::compile("前.手", true, LIMITS)
			.unwrap()
			.scan([text])
			.hits
			.is_empty()
	);
}

#[test]
fn scalar_ranges_ascii_classes_case_and_width() {
	for (pattern, sensitive, text, expected) in [
		("[[:alpha:]]+", true, "東京ＡBé", Some(9..10)),
		("[[:digit:]]{2,3}", true, "１２3456", Some(6..9)),
		("[あ-ん]+", true, "aかな", Some(1..7)),
		("é", false, "É", Some(0..2)),
		("é", true, "É", None),
		("a", false, "Ａ", None),
		("é", true, "e\u{301}", None),
		(r"\(a\)\.", true, "x(a).", Some(1..5)),
		("a(b|bc)*", true, "abbc", Some(0..4)),
		("(a?)*", true, "baa", Some(0..0)),
		("([^b]+|b)", true, "あb", Some(0..3)),
		("a.*z|b", true, "abz", Some(0..3)),
	] {
		let result = Ere::compile(pattern, sensitive, LIMITS)
			.unwrap()
			.scan([text]);
		assert_eq!(
			result.hits.first().map(|h| h.bytes.clone()),
			expected,
			"{pattern}"
		);
	}
}

#[test]
fn rejects_non_ere_and_malformed_input_before_search() {
	for unsupported in [
		"",
		r"(a)\1",
		"(?=x)",
		"(?<!a)",
		"(?:x)",
		"(?i)x",
		"[.ch.]",
		"[=a=]",
		"[[.ch.]]",
		"[[=a=]]",
		"[[:word:]]",
		"[a&&b]",
		"[a--b]",
		"[a~~b]",
		r"\w",
		r"\d",
		r"\p{Han}",
		r"\b",
		r"\x61",
		r"[\d]",
		"x*?",
		"a++",
		"x{1,0}",
		"a{256}",
		"[x",
		"x]",
		"(x",
		"x)",
		"x|",
		"|x",
		"()",
		"[z-a]",
		"^*",
		"a\\",
	] {
		assert_eq!(
			Ere::compile(unsupported, true, LIMITS).unwrap_err(),
			Syntax,
			"{unsupported}"
		);
	}
}

#[test]
fn compile_limits_fail_explicitly_and_scans_report_partial_results() {
	assert_eq!(
		Ere::compile(
			"東",
			true,
			Limits {
				max_pattern_bytes: 2,
				..LIMITS
			}
		)
		.unwrap_err(),
		EreError::PatternLimit
	);
	assert_eq!(
		Ere::compile(
			"x{255}",
			true,
			Limits {
				max_nfa_size_bytes: 64,
				..LIMITS
			}
		)
		.unwrap_err(),
		EreError::NfaLimit
	);
	let pattern = Ere::compile(
		"東",
		true,
		Limits {
			max_total_scanned_bytes: 6,
			..LIMITS
		},
	)
	.unwrap();
	let full = pattern.scan(["東京"]);
	assert!(!full.truncated);
	assert_eq!(full.hits.len(), 1);
	let partial = pattern.scan(["東京", "東"]);
	assert!(partial.truncated);
	assert_eq!(partial.hits, full.hits);
	let zero = pattern.scan(["西"]);
	assert!(zero.hits.is_empty() && !zero.truncated);
	let cut = pattern.scan(["西", "西", "西"]);
	assert!(cut.hits.is_empty() && cut.truncated);
	let pattern = Ere::compile("x", true, LIMITS).unwrap();
	assert!(!pattern.scan([""; 3]).truncated);
	assert!(pattern.scan(["", "", "", "x"]).truncated);
	let timed = Ere::compile(
		"x",
		true,
		Limits {
			max_scan_duration: Duration::ZERO,
			..LIMITS
		},
	)
	.unwrap()
	.scan(["x"]);
	assert!(timed.truncated && timed.hits.is_empty());
}
