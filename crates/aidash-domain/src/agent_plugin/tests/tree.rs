use super::*;
use crate::Error;
use rstest::rstest;

fn with_manifest(extra: Vec<PluginFile>) -> Vec<PluginFile> {
	let mut files = vec![manifest_file("demo")];
	files.extend(extra);
	files
}

fn padding(path: &str, len: usize) -> PluginFile {
	PluginFile {
		path: path.to_owned(),
		bytes: vec![b'x'; len],
	}
}

#[rstest]
#[case::empty("")]
#[case::empty_segment("a//b")]
#[case::absolute("/etc/passwd")]
#[case::trailing_slash("a/")]
#[case::current_directory("./a")]
#[case::dot_segment("a/./b")]
#[case::parent_segment("a/../b")]
#[case::leading_parent("../a")]
#[case::backslash("a\\b")]
#[case::newline("a\nb")]
#[case::nul("a\0b")]
#[case::too_long(&"a".repeat(241))]
fn invalid_paths_refuse_the_plugin(#[case] path: &str) {
	let files = with_manifest(vec![file(path, "x")]);
	assert_eq!(load(&files), Err(Rejection::InvalidPath(path.to_owned())));
}

#[test]
fn eight_mebibytes_load_and_one_more_byte_does_not() {
	let limit = 8 * 1024 * 1024;
	let manifest_len = manifest_file("demo").bytes.len();
	let at_limit = with_manifest(vec![padding("big.bin", limit - manifest_len)]);
	assert!(load(&at_limit).is_ok());
	let over = with_manifest(vec![padding("big.bin", limit - manifest_len + 1)]);
	assert_eq!(load(&over), Err(Rejection::PackageLimit));
}

#[test]
fn the_digest_ignores_input_order_and_sees_every_change() {
	let files = [file("a.txt", "hello"), file("dir/b.txt", "world")];
	let reversed = [files[1].clone(), files[0].clone()];
	assert_eq!(tree_digest(&files), tree_digest(&reversed));

	let one_byte = [file("a.txt", "hellp"), files[1].clone()];
	let renamed = [file("c.txt", "hello"), files[1].clone()];
	let extra = [files[0].clone(), files[1].clone(), file("e.txt", "")];
	let moved_boundary = [file("a.tx", "thello"), files[1].clone()];
	for changed in [&one_byte[..], &renamed[..], &extra[..], &moved_boundary[..]] {
		assert_ne!(tree_digest(&files), tree_digest(changed));
	}
}
