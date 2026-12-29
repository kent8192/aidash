use super::*;
use rstest::rstest;

#[test]
fn content_decides_how_a_file_is_read_whatever_its_declared_type() {
	assert_eq!(readability(b"# plan\n"), Readability::Text);
	assert_eq!(readability("東京の資料".as_bytes()), Readability::Text);
	assert_eq!(readability(b"%PDF-1.7"), Readability::Parser);
	assert_eq!(readability(b"PK\x03\x04"), Readability::Parser);
	assert_eq!(readability(b"PKCE flow notes"), Readability::Text);
	assert_eq!(
		readability(&[0x93, 0xfa, 0x96, 0x7b]),
		Readability::Unsupported
	);
	assert_eq!(readability(b"text\0with nul"), Readability::Unsupported);
	assert_eq!(sniffed_media_type(b"%PDF-1.7"), "application/pdf");
	// A part that cuts a character in two still reads as text once the rest
	// arrives, unless the file really ends there.
	let text = "東京の資料".as_bytes();
	let mut whole = ReadabilityCheck::default();
	assert_eq!(whole.feed(&text[..4]), None);
	assert_eq!(whole.feed(&text[4..]), None);
	assert_eq!(whole.finish(), Readability::Text);
	let mut cut = ReadabilityCheck::default();
	assert_eq!(cut.feed(&text[..4]), None);
	assert_eq!(cut.finish(), Readability::Unsupported);
	let mut invalid = ReadabilityCheck::default();
	assert_eq!(
		invalid.feed(&[0x93, 0xfa, 0x96, 0x7b]),
		Some(Readability::Unsupported)
	);
	assert_eq!(sniffed_media_type(b"# plan"), "text/plain");
}

#[rstest]
#[case::text(&[b"\xe6\x9d\xb1".as_slice(), b"\xe4\xba\xac\n".as_slice()], Readability::Text)]
#[case::pdf(&[b"%PDF-1.7".as_slice(), b"\0binary".as_slice()], Readability::Parser)]
#[case::workbook(&[b"PK\x03\x04".as_slice(), b"\0".as_slice()], Readability::Parser)]
#[case::nul(&[b"text".as_slice(), b"\0".as_slice()], Readability::Unsupported)]
#[case::invalid(&[b"\xff".as_slice()], Readability::Unsupported)]
#[case::cut_at_end(&[b"ok\xe6\x9d".as_slice()], Readability::Unsupported)]
fn readability_is_decided_from_parts_as_from_the_whole(
	#[case] parts: &[&[u8]],
	#[case] expected: Readability,
) {
	let mut check = ReadabilityCheck::default();
	for part in parts {
		if check.feed(part).is_some() {
			break;
		}
	}
	assert_eq!(check.finish(), expected);
	assert_eq!(readability(&parts.concat()), expected);
}
