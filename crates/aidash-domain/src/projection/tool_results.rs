//! Deterministic representations for results that have already passed their
//! normal read and authorization path. The Context Journal stays complete.
use super::native::NativeMessage;
use crate::context::{ContextEvent, offload};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Drive text and Skill files carry their immutable identity under a
/// tool-specific member. Do not interpret arbitrary result data as metadata.
fn read_metadata<'a>(name: &str, data: &'a Value) -> Option<&'a Value> {
	match name {
		"file_read" => data.get("file").or_else(|| data.get("metadata")),
		"skill_read" | "skill_asset_read" => data.get("skill"),
		_ => None,
	}
}

/// Keyed by a versioned read, retaining a position in the current projection.
/// Compare full content before referencing, including on a repeated version.
/// The map cannot outlive the visible history, even across compaction.
pub(super) fn reference_visible_reads(history: &mut [NativeMessage]) {
	let mut visible = BTreeMap::new();
	let mut calls = BTreeMap::new();
	for index in 0..history.len() {
		let (earlier, rest) = history.split_at_mut(index);
		match &mut rest[0] {
			NativeMessage::Assistant { tool_calls, .. } => {
				calls.clear();
				for call in tool_calls {
					if matches!(
						call.name.as_str(),
						"file_read"
							| "workspace_read" | "thread_read"
							| "skill_read" | "skill_asset_read"
					) {
						calls.insert(
							call.id.clone(),
							(call.name.clone(), call.arguments.to_string()),
						);
					}
				}
			}
			NativeMessage::Tool {
				tool_call_id,
				envelope,
				media,
			} if media.is_empty() => {
				let Some((name, args)) = calls.remove(tool_call_id) else {
					continue;
				};
				let data = &envelope.content;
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
					continue;
				}
				let Some(version) = ["version", "version_id", "revision", "sha256", "digest"]
					.iter()
					.filter_map(|k| data.get(k))
					.chain(read_metadata(&name, data).and_then(|m| m.get("digest")))
					.find(|v| {
						v.is_u64() || v.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 256)
					})
				else {
					continue;
				};
				let identity = (name, args, version.to_string());
				if let Some(&previous) = visible.get(&identity)
					&& let NativeMessage::Tool {
						envelope: first, ..
					} = &earlier[previous]
					&& first.content == *data
					&& let Some(seq) = first.revision
				{
					let reference = json!({
						"contract":"aidash.context.visible-result/1",
						"same_as_journal_seq":seq, "version":version,
					});
					if reference.to_string().len() < data.to_string().len() {
						envelope.content = reference;
						continue;
					}
				}
				visible.insert(identity, index);
			}
			_ => {}
		}
	}
}

/// A bounded preview keeps the fields that locate evidence or determine the
/// next action. Unknown shapes retain the existing Journal Query preview.
pub fn compact_marker(seq: u64, name: &str, result: &Value) -> Value {
	let Some(fields) = result.as_object() else {
		return offload::marker(seq, result);
	};
	let priority: &[&str] = match name {
		"skill_read" | "skill_asset_read" => {
			&["skill_id", "digest", "path", "offset", "next_offset"]
		}
		"file_read" | "file_write" | "workspace_read" | "file_search" => &[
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
		"thread_read" | "thread_message" | "thread_search" => {
			&["thread_id", "message_id", "seq", "sender", "next_cursor"]
		}
		"command" | "shell" | "exec" | "command_status" => {
			&["command_id", "exit_code", "signal", "stderr", "stdout"]
		}
		"task_create" | "task_wait" | "task_delegate" | "task_outcome" => {
			&["task_id", "run_id", "outcome", "result_id"]
		}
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
	#[case("file_read", "file", json!({"drive":{"node":"input","path":"a.txt"}}))]
	#[case("skill_read", "skill", json!({"skill_id":"s","path":"SKILL.md"}))]
	fn versioned_drive_and_skill_reads_use_their_nested_metadata(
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
		let mut projection = native_context(&ctx, &json!({}));
		reference_visible_reads(&mut projection.history);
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
	fn references_only_survive_while_identical_full_results_remain_visible() {
		let mut ctx = Context {
			native_revision: ProjectionVersion::NativeV4,
			cache_pin: Some(Pin {
				features: Features {
					tool_results: true,
					..Default::default()
				},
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
