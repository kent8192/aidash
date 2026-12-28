//! The ACP records a job has streamed so far. When the job ends without a final
//! reply, they are the only account of its session (ADR 0187, ADR 0252).
use super::{Jobs, io};
use crate::Reply;
use serde_json::{Value, json};
use std::{
	fs::{self, File},
	io::Write,
	os::unix::fs::OpenOptionsExt,
	path::PathBuf,
	sync::Mutex,
};

/// The bounds `aidash-acp` puts on the history of its final reply.
const MAX_BYTES: usize = 4 << 20;
const MAX_RECORDS: usize = 4096;

struct Open {
	file: File,
	bytes: usize,
	records: usize,
}
pub(super) struct Stream(Mutex<Option<Open>>);
impl Stream {
	/// Save `line` when it is one complete record. Returns whether it is one.
	pub(super) fn keep(&self, line: &[u8]) -> bool {
		if !is_record(line) {
			return false;
		}
		let Ok(mut slot) = self.0.lock() else {
			return true;
		};
		if let Some(open) = slot.as_mut() {
			open.bytes += line.len();
			open.records += 1;
			// Stop at the first record that is not saved, so the file has no gap.
			if open.bytes > MAX_BYTES
				|| open.records > MAX_RECORDS
				|| open.file.write_all(line).is_err()
			{
				*slot = None;
			}
		}
		true
	}
}

fn is_record(line: &[u8]) -> bool {
	line.ends_with(b"\n")
		&& serde_json::from_slice::<Value>(line).is_ok_and(|record| {
			record["sequence"].is_u64()
				&& ["source", "session_id", "method"]
					.iter()
					.all(|key| record[*key].is_string())
		})
}

/// The reply of a job that never sent one. The caller must not read it as proof
/// that the prompt was not sent.
fn reply(saved: &[u8]) -> Option<Value> {
	let records: Vec<Value> = saved
		.split_inclusive(|&b| b == b'\n')
		.take_while(|line| is_record(line))
		.filter_map(|line| serde_json::from_slice(line).ok())
		.collect();
	let queued = records.iter().find(|record| {
		record["source"] == "client"
			&& record["method"] == "session/prompt"
			&& record["payload"]["phase"] == "queued"
	});
	let session = queued.or(records.first())?["session_id"].clone();
	Some(json!({
		"status": "failed",
		"reason": "disconnected",
		"prompt_queued": queued.is_some(),
		"session": session,
		"history_truncated": true,
		"records": records,
	}))
}

impl Jobs {
	fn history_path(&self, id: &str) -> PathBuf {
		self.root.join(format!("{id}.history"))
	}
	pub(super) fn stream_history(&self, id: &str) -> Reply<Stream> {
		let file = File::options()
			.mode(0o600)
			.create(true)
			.write(true)
			.truncate(true)
			.open(self.history_path(id))
			.map_err(io)?;
		Ok(Stream(Mutex::new(Some(Open {
			file,
			bytes: 0,
			records: 0,
		}))))
	}
	/// The settled outcome of a job whose prompt may have run.
	pub(super) fn uncertain(&self, id: &str, error: &str) -> Value {
		let mut outcome = json!({"status":"uncertain","error":error});
		if let Some(reply) = fs::read(self.history_path(id))
			.ok()
			.and_then(|saved| reply(&saved))
		{
			outcome["reply"] = reply;
		}
		outcome
	}
	/// The records hold the person's materials, so they end with the job.
	pub(super) fn remove_history(&self, id: &str) -> Reply<()> {
		match fs::remove_file(self.history_path(id)) {
			Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(io(error)),
			_ => Ok(()),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn record(sequence: u64, method: &str, payload: Value) -> String {
		let source = if payload["phase"] == "queued" {
			"client"
		} else {
			"live"
		};
		format!(
			"{}\n",
			json!({"actor":"external_agent","source":source,"sequence":sequence,
				"observed_at_unix_ms":1,"session_id":"s-1","method":method,"payload":payload})
		)
	}

	#[test]
	fn a_torn_history_keeps_every_complete_record_and_its_session() {
		let mut saved = record(1, "session/prompt", json!({"phase":"queued"}));
		saved += &record(2, "session/update", json!({"sessionUpdate":"plan"}));
		let complete = reply(saved.as_bytes()).unwrap();
		assert_eq!(complete["session"], "s-1");
		assert_eq!(complete["prompt_queued"], true);
		assert_eq!(complete["history_truncated"], true);
		let torn = &saved.as_bytes()[..saved.len() - 5];
		assert_eq!(reply(torn).unwrap()["records"].as_array().unwrap().len(), 1);
		assert!(reply(&saved.as_bytes()[..10]).is_none());
	}

	#[test]
	fn only_records_are_history() {
		for line in [
			"{\"permission_request\":{\"id\":\"p\"}}\n",
			"{\"status\":\"stopped\",\"reason\":\"end_turn\"}\n",
			"{\"sequence\":1,\"source\":\"live\",\"session_id\":\"s\",\"method\":\"m\"}",
			"not json\n",
		] {
			assert!(!is_record(line.as_bytes()), "{line}");
		}
	}
}
