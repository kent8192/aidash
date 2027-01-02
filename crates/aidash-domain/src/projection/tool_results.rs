//! Deterministic representations for results that have already passed their
//! normal read and authorization path. The Context Journal stays complete.
use super::native::NativeMessage;
use crate::context::{ContextEvent, offload};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Versioned files and Skill files carry their immutable identity under a
/// tool-specific member. Do not interpret arbitrary result data as metadata.
fn read_metadata<'a>(name: &str, data: &'a Value) -> Option<&'a Value> {
	match name {
		"file_read" => data.get("metadata"),
		"skill_asset_read" => data.get("skill"),
		_ => None,
	}
}

/// Keyed by a versioned read, retaining a position in the current projection.
/// Compare full content before referencing, including on a repeated version.
/// The map cannot outlive the visible history, even across compaction.
#[derive(Default)]
pub(super) struct VisibleReads {
	full: BTreeMap<(String, String, String), usize>,
}

impl VisibleReads {
	/// Called once as the paired tool result enters the visible projection.
	pub(super) fn reference(
		&mut self,
		earlier: &[NativeMessage],
		call: &crate::provider::ToolCall,
		data: &mut Value,
	) {
		let name = call.name.as_str();
		if !matches!(name, "file_read" | "skill_asset_read") {
			return;
		}
		if crate::agent_result::is_error(data) {
			return;
		}
		let data = crate::agent_result::payload_mut(data);
		if data.get("error").is_some_and(|v| !v.is_null())
			|| data.get("ok") == Some(&Value::Bool(false))
			|| data.get("truncated") == Some(&Value::Bool(true))
			|| data.get("eof") == Some(&Value::Bool(false))
			|| ["next_offset", "next_cursor"]
				.iter()
				.any(|key| data.get(key).is_some_and(|v| !v.is_null()))
			|| data
				.get("status")
				.and_then(Value::as_str)
				.is_some_and(|s| !matches!(s, "completed" | "ok" | "success"))
			|| ContextEvent::is_withheld_result(data)
			|| ContextEvent::is_elided_result(data)
			|| offload::is_marker(data)
		{
			return;
		}
		// A pinned Skill is immutable within the Run. Bind the reference to
		// the handler's resolved path even when the caller omitted it.
		let pinned = if name == "skill_asset_read"
			&& let Some(alias) = data
				.get("alias")
				.and_then(Value::as_str)
				.filter(|s| !s.is_empty())
			&& let Some(path) = data
				.get("path")
				.and_then(Value::as_str)
				.filter(|s| !s.is_empty())
		{
			Some(json!({"alias":alias,"path":path}))
		} else {
			None
		};
		let Some(version) = pinned.as_ref().or_else(|| {
			["version", "version_id", "revision", "sha256", "digest"]
				.iter()
				.filter_map(|k| data.get(k))
				.chain(read_metadata(name, data).and_then(|m| m.get("digest")))
				.find(|v| v.is_u64() || v.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 256))
		}) else {
			return;
		};
		let identity = (
			call.name.clone(),
			call.arguments.to_string(),
			version.to_string(),
		);
		if let Some(&previous) = self.full.get(&identity)
			&& let NativeMessage::Tool {
				envelope: first, ..
			} = &earlier[previous]
			&& crate::agent_result::payload(&first.content) == data
			&& let Some(seq) = first.revision
		{
			let reference = json!({
				"contract":"aidash.context.visible-result/1",
				"same_as_journal_seq":seq, "version":version,
			});
			if reference.to_string().len() < data.to_string().len() {
				*data = reference;
				return;
			}
		}
		self.full.insert(identity, earlier.len());
	}
}

/// A bounded preview keeps the fields that locate evidence or determine the
/// next action. Unknown shapes retain the existing Journal Query preview.
pub fn compact_marker(seq: u64, name: &str, result: &Value) -> Value {
	let Some(fields) = result.as_object() else {
		return offload::marker(seq, result);
	};
	let priority: &[&str] = match name {
		"skill_asset_read" => &[
			"alias",
			"skill_id",
			"digest",
			"path",
			"offset",
			"next_offset",
		],
		"file_read" | "file_save" | "file_import" | "artifact_publish" | "file_search" => &[
			"path",
			"file_id",
			"version",
			"version_id",
			"sha256",
			"digest",
			"offset",
			"next_offset",
			"eof",
		],
		"message_read" | "message_post" | "message_search" => &[
			"task_id",
			"message_id",
			"reply_to_id",
			"recipient_run_ids",
			"task_seq",
			"priority",
			"notice_id",
			"author",
			"next_cursor",
		],
		"shell" | "shell_poll" | "code_interpreter" | "python_poll" => {
			&["command_id", "exit_code", "signal", "stderr", "stdout"]
		}
		"peer_wait" | "participant_list" | "task_wait" | "work_claim" | "candidate_submit"
		| "help_request" => &["task_id", "run_id", "claim_id", "candidate_id", "outcome"],
		_ => &[
			"id",
			"version",
			"revision",
			"url",
			"source",
			"citation",
			"next_cursor",
			"next_offset",
		],
	};
	let mut preview = serde_json::Map::new();
	for &key in ["error", "code", "status", "ok"]
		.iter()
		.chain(priority)
		.chain(["truncated", "message", "evidence"].iter())
	{
		let Some(value) = fields.get(key).or_else(|| match key {
			"digest" | "path" | "skill_id" => read_metadata(name, result)?.get(key),
			_ => None,
		}) else {
			continue;
		};
		let abbreviated = match value {
			Value::String(text)
				if matches!(key, "error" | "message" | "stderr" | "stdout")
					&& text.chars().count() > 80 =>
			{
				Value::String(format!("{}…", text.chars().take(79).collect::<String>()))
			}
			_ => value.clone(),
		};
		preview.insert(key.into(), abbreviated);
		if serde_json::to_string(&preview)
			.expect("JSON map")
			.chars()
			.count() > offload::MAX_MARKER_HEAD_CHARS
		{
			preview.remove(key);
		}
	}
	if preview.is_empty() {
		return offload::marker(seq, result);
	}
	let mut marker = offload::headless_marker(seq);
	marker["head"] = Value::String(Value::Object(preview).to_string());
	marker
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::context::Context;
	use crate::projection::{
		ProjectionVersion,
		native::native_context,
		rollout::{Features, Pin},
	};
	use crate::provider::ToolCall;
	use rstest::rstest;

	#[rstest]
	fn compact_errors_and_identifiers_survive_large_payloads() {
		let full = json!({"content":"data".repeat(5000),"path":"p","error":"denied","version":"v1","next_offset":99});
		let m = compact_marker(12, "file_read", &full);
		assert!(offload::is_marker(&m));
		let preview: Value = serde_json::from_str(m["head"].as_str().unwrap()).unwrap();
		assert_eq!(
			preview,
			json!({"path":"p","error":"denied","version":"v1","next_offset":99})
		);
		assert_eq!(m["journal"]["from_seq"], 12);
	}

	fn read(ctx: &mut Context, id: &str, version: &str, content: &str) {
		push_read(
			ctx,
			id,
			"file_read",
			json!({"path":"file"}),
			json!({"content":content.repeat(300),"version":version}),
		);
	}

	fn push_read(ctx: &mut Context, id: &str, name: &str, arguments: Value, result: Value) {
		ctx.push(ContextEvent::Assistant {
			epoch: ctx.history.len() as i64,
			text: String::new(),
			calls: vec![id.into()],
			reasoning: None,
			provider_activity: vec![],
		});
		ctx.push(ContextEvent::tool(
			ToolCall {
				id: id.into(),
				name: name.into(),
				arguments,
			},
			result,
		));
	}

	#[rstest]
	#[case("file_read", "metadata", json!({"scope":"workspace_files","file_id":"00000000-0000-0000-0000-000000000001","version":2,"representation":"text"}))]
	#[case("skill_asset_read","skill",json!({"alias":"guide","path":"a.txt"}))]
	fn versioned_file_and_skill_reads_use_their_nested_metadata(
		#[case] name: &str,
		#[case] metadata: &str,
		#[case] args: Value,
	) {
		let mut ctx = Context::default();
		let digest = "sha256:".to_owned() + &"a".repeat(64);
		let identity = if name == "file_read" {
			json!({"digest":digest,"path":"a.txt","added_in_version":2,"size":2000,"media_type":"text/plain"})
		} else {
			json!({"digest":digest,"skill_id":"s","name":"example","origin":"local"})
		};
		let full = json!({
			(metadata):identity,
			"content":"data".repeat(500),"encoding":"utf8","offset":0,"next_offset":null
		});
		let mut revised = full.clone();
		revised[metadata]["digest"] = json!("sha256:other");
		let mut incomplete = full.clone();
		incomplete["next_offset"] = json!(2000);
		let mut unversioned = full.clone();
		unversioned[metadata]["digest"] = Value::Null;
		for (i, data) in [
			full.clone(),
			full.clone(),
			revised,
			incomplete.clone(),
			incomplete,
			unversioned.clone(),
			unversioned,
		]
		.into_iter()
		.enumerate()
		{
			push_read(&mut ctx, &format!("read-{i}"), name, args.clone(), data);
		}
		ctx.cache_pin = Some(Pin {
			features: Features {
				tool_results: true,
				..Default::default()
			},
			task_state: false,
			salt_version: 1,
		});
		let projection = native_context(&ctx, &json!({}));
		let contents: Vec<_> = projection
			.history
			.into_iter()
			.filter_map(|item| match item {
				NativeMessage::Tool { envelope, .. } => Some(envelope.content),
				_ => None,
			})
			.collect();
		assert_eq!(contents.len(), 7);
		assert_eq!(contents[0], full);
		assert_eq!(contents[1]["same_as_journal_seq"], 2);
		assert_eq!(contents[1]["version"], digest);
		assert!(
			contents[2..]
				.iter()
				.all(|result| result["content"] == full["content"])
		);
		let marker = compact_marker(1, name, &full);
		let preview: Value = serde_json::from_str(marker["head"].as_str().unwrap()).unwrap();
		assert_eq!(preview["digest"], digest);
		assert!(preview.get("content").is_none());
	}

	#[rstest]
	fn digest_free_skill_asset_reads_deduplicate_by_alias_and_path() {
		let mut ctx = Context::default();
		let full = json!({
			"alias":"skill_guide_12345678",
			"path":"references/notes.md",
			"content":"data".repeat(500),
			"offset":0,
			"next_offset":null,
			"truncated":false
		});
		push_read(
			&mut ctx,
			"asset-1",
			"skill_asset_read",
			json!({"alias":"skill_guide_12345678","path":"references/notes.md"}),
			full.clone(),
		);
		push_read(
			&mut ctx,
			"asset-2",
			"skill_asset_read",
			json!({"alias":"skill_guide_12345678","path":"references/notes.md"}),
			full.clone(),
		);
		ctx.cache_pin = Some(Pin {
			features: Features {
				tool_results: true,
				..Default::default()
			},
			task_state: false,
			salt_version: 1,
		});
		let contents: Vec<_> = native_context(&ctx, &json!({}))
			.history
			.into_iter()
			.filter_map(|item| match item {
				NativeMessage::Tool { envelope, .. } => Some(envelope.content),
				_ => None,
			})
			.collect();
		assert_eq!(contents.len(), 2);
		assert_eq!(contents[0], full);
		assert_eq!(contents[1]["same_as_journal_seq"], 2);
		assert_eq!(
			contents[1]["version"],
			json!({"alias":"skill_guide_12345678","path":"references/notes.md"})
		);
	}

	#[rstest]
	#[case(1)]
	#[case(16)]
	#[case(1024)]
	fn a_summary_and_an_append_keep_the_same_visible_state_and_read_base(#[case] turns: usize) {
		let mut ctx = Context {
			native_revision: ProjectionVersion::NativeV5,
			cache_pin: Some(Pin {
				features: Features {
					rendering: true,
					tool_results: true,
					..Default::default()
				},
				task_state: false,
				salt_version: 1,
			}),
			..Default::default()
		};
		let append = |ctx: &mut Context, index: usize| {
			ctx.push(ContextEvent::StepState {
				state: json!({"stable":"unchanged".repeat(32),"turn":index}),
				harness: None,
			});
			read(ctx, &format!("call-{index}"), "immutable", "same");
		};
		for index in 0..turns {
			append(&mut ctx, index);
		}
		let through = ctx.history.last().unwrap().seq;
		let before = native_context(&ctx, &json!({})).history;
		assert_eq!(before.len(), 3 * turns);
		append(&mut ctx, turns);
		let after = native_context(&ctx, &json!({})).history;
		let continuation = crate::projection::native::summary_continuation(
			&ctx,
			&json!({}),
			through,
			json!({}),
			"Summarize",
		);
		assert_eq!(continuation.history, before);
		assert_eq!(after[..before.len()], before);
		let NativeMessage::StepState { state, .. } = &after[before.len()] else {
			panic!("missing step delta");
		};
		assert_eq!(state.content["changed"], json!({"turn": turns}));
		let NativeMessage::Tool { envelope, .. } = after.last().unwrap() else {
			panic!("missing tool result");
		};
		assert_eq!(envelope.content["same_as_journal_seq"], ctx.history[2].seq);
	}

	#[rstest]
	fn references_only_survive_while_identical_full_results_remain_visible() {
		let mut ctx = Context {
			native_revision: ProjectionVersion::NativeV4,
			cache_pin: Some(Pin {
				features: Features {
					tool_results: true,
					..Default::default()
				},
				task_state: false,
				salt_version: 1,
			}),
			..Default::default()
		};
		read(&mut ctx, "a", "1", "one");
		read(&mut ctx, "b", "1", "one");
		read(&mut ctx, "c", "2", "one");
		read(&mut ctx, "d", "1", "changed");
		let render = |ctx: &Context| {
			native_context(ctx, &json!({}))
				.history
				.into_iter()
				.filter_map(|item| {
					if let NativeMessage::Tool { envelope, .. } = item {
						Some(envelope.content)
					} else {
						None
					}
				})
				.collect::<Vec<_>>()
		};
		let original = render(&ctx);
		assert_eq!(original[1]["same_as_journal_seq"], 2);
		assert!(original[2].get("content").is_some());
		assert!(original[3].get("content").is_some());
		if let ContextEvent::Tool { result, .. } = &mut ctx.history[1].event {
			*result = ContextEvent::revoked_result("a");
		}
		let after = render(&ctx);
		assert!(ContextEvent::is_revoked_result(&after[0]));
		assert_eq!(after[1], original[0]);
		ctx.history.drain(..2);
		assert_eq!(render(&ctx)[0], original[0]);
	}
}
