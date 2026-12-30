//! Retrieval observed by the host. Never an Evidence Requirement or a delivery receipt.
use crate::{context::ContextEvent, provider::ToolCall};
use serde_json::{Value, json};
use std::collections::BTreeMap;

type RetrievalKey = (String, String, i64, String, u64);
type ByteRange = (u64, u64);

#[derive(Default)]
pub struct Retrieval(BTreeMap<RetrievalKey, Vec<ByteRange>>);

impl Retrieval {
	/// Callers partition by the current Participant Run/attempt and resolve
	/// the operation from the admitted binding before supplying a file_read.
	pub fn record(&mut self, call: &ToolCall, result: &Value) {
		if ContextEvent::is_withheld_result(result) || ContextEvent::is_elided_result(result) {
			return;
		}
		let r = crate::agent_result::payload(result);
		let a = &call.arguments;
		let f = &r["file"];
		let drive = &a["drive"];
		let (
			Some(node),
			Some(path),
			Some(version),
			Some(digest),
			Some(size),
			Some(start),
			Some(text),
		) = (
			drive["node"].as_str(),
			drive["path"].as_str(),
			r["version"].as_i64(),
			f["digest"].as_str(),
			f["size"].as_u64(),
			r["offset"].as_u64(),
			r["content"].as_str(),
		)
		else {
			return;
		};
		let Some(end) = start.checked_add(text.len() as u64) else {
			return;
		};
		// Drive text pagination rounds down to the first byte of the
		// requested scalar. It may exceed max_bytes for that scalar alone.
		// Invalid supplied fields cannot be treated as omitted defaults.
		if (a.get("offset").is_some() && a["offset"].as_u64().is_none())
			|| (a.get("max_bytes").is_some() && a["max_bytes"].as_u64().is_none())
			|| (drive.get("version").is_some() && drive["version"].as_i64() != Some(version))
			|| (a.get("expected_digest").is_some() && a["expected_digest"].as_str() != Some(digest))
		{
			return;
		}
		let requested = a["offset"].as_u64().unwrap_or(0);
		let limit = a["max_bytes"].as_u64().unwrap_or(65536);
		let first = text.chars().next().map_or(0, |c| c.len_utf8() as u64);
		if node.is_empty()
			|| path.trim_matches('/').is_empty()
			|| digest.is_empty()
			|| !matches!(limit, 1..=1048576)
			|| requested < start
			|| requested - start >= first
			|| (end - requested > limit && end - start != first)
			|| !r["error"].is_null()
			|| r["encoding"] != "utf8"
			|| version <= 0
			|| f["path"] != path.trim_matches('/')
			|| text.is_empty()
			|| end > size
			|| f["added_in_version"]
				.as_i64()
				.is_none_or(|v| v <= 0 || v > version)
			|| r["bytes"].as_u64() != Some(text.len() as u64)
			|| (end < size && r["next_offset"].as_u64() != Some(end))
			|| (end == size && !r["next_offset"].is_null())
		{
			return;
		}
		self.0
			.entry((
				node.into(),
				path.trim_matches('/').into(),
				version,
				digest.into(),
				size,
			))
			.or_default()
			.push((start, end));
	}

	pub fn ranges(self) -> Vec<Value> {
		self.0.into_iter().map(|((node,path,version,digest,size),mut spans)|{
            spans.sort_unstable();
            let mut union:Vec<(u64,u64)>=vec![];
            for (start,end) in spans {
                if let Some(last)=union.last_mut() && start<=last.1 {last.1=last.1.max(end)}
                else {union.push((start,end))}
            }
            json!({"node":node,"path":path,"version":version,"digest":digest,"size":size,"retrieved_half_open":union})
        }).collect()
	}
}
