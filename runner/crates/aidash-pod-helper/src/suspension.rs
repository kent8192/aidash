//! Placement and process checks shared by suspend and rebind.
use super::*;

/// The comm field may contain spaces, parentheses and even non-UTF-8 bytes.
pub fn process(stat: &[u8]) -> Result<(i32, bool)> {
	let end = stat
		.iter()
		.rposition(|&b| b == b')')
		.context("missing comm")?;
	let mut fields = std::str::from_utf8(&stat[end + 1..])?.split_ascii_whitespace();
	let state = fields.next().context("missing state")?;
	let parent = fields.next().context("missing parent")?.parse()?;
	ensure!(parent >= 0, "invalid parent");
	Ok((parent, state == "Z"))
}

pub fn validate(mut old: Value, new: &Value) -> Result<()> {
	let generation = |p: &Value| {
		p["task_generation"]
			.as_u64()
			.filter(|n| *n > 0)
			.context("missing generation")
	};
	ensure!(generation(new)? > generation(&old)?, "stale generation");
	old["task_generation"] = new["task_generation"].clone();
	if let Some(size) = old["capacity"]["storage_bytes"].as_u64() {
		let requested = new["capacity"]["storage_bytes"]
			.as_u64()
			.context("missing storage")?;
		ensure!(requested >= size, "storage cannot shrink");
		old["capacity"]["storage_bytes"] = json!(requested);
	}
	ensure!(old == *new, "placement changed");
	Ok(())
}

#[test]
fn parses_process_state_after_the_last_parenthesis() {
	assert_eq!(process(b"12 (a ) b\xff) S 42 8").unwrap(), (42, false));
	assert_eq!(process(b"12 (zombie) Z 1").unwrap(), (1, true));
	assert!(process(b"bad stat").is_err());
}

#[test]
fn rebind_only_advances_generation_and_storage() {
	let old =
		json!({"task_id":"a","task_generation":3,"capacity":{"storage_bytes":8,"cpu_millis":400}});
	let mut next = old.clone();
	for n in [2, 3, 4] {
		next["task_generation"] = json!(n);
		assert_eq!(validate(old.clone(), &next).is_ok(), n == 4);
	}
	next["capacity"]["storage_bytes"] = json!(7);
	assert!(validate(old.clone(), &next).is_err());
	next["capacity"]["storage_bytes"] = json!(10);
	validate(old.clone(), &next).unwrap();
	next["task_id"] = json!("b");
	assert!(validate(old, &next).is_err());
}
