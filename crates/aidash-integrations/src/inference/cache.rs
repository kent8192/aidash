//! Observe exactly what the adapter sends. We serialize each array item into
//! the HTTP buffer once. Only the bytes just written are fed into the MAC.
//! The previous length splits one update, independent of the history length.
use super::CacheSaltKeys;
use crate::Result;
use aidash_application::ports::{InferenceProgressSink, cache::CacheProbe};
use aidash_domain::provider::{
	ModelContext, ModelRequest,
	cache::{Baseline, Cause, Diagnostic, Evidence, Previous, Seal, Section, Snapshot},
};
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;

type Key = Hmac<Sha256>;

struct Stream {
	mac: Key,
	bytes: u64,
}

impl Stream {
	fn new(key: &Key, label: &[u8]) -> Self {
		let mut mac = key.clone();
		mac.update(label);
		mac.update(&[0]);
		Self { mac, bytes: 0 }
	}

	fn feed(&mut self, bytes: &[u8]) {
		self.mac.update(bytes);
		self.bytes += bytes.len() as u64;
	}

	fn field(&mut self, name: &str, bytes: &[u8]) {
		self.fragments(name, [bytes]);
	}

	fn fragments<const N: usize>(&mut self, name: &str, parts: [&[u8]; N]) {
		let len = parts.iter().map(|b| b.len() as u64).sum::<u64>();
		// Field names are part of the domain, not billable input.
		self.mac.update(name.as_bytes());
		self.mac.update(&[0]);
		self.mac.update(&len.to_be_bytes());
		for bytes in parts {
			self.feed(bytes);
		}
	}

	fn seal(&self) -> Seal {
		Seal {
			bytes: self.bytes,
			digest: self.mac.clone().finalize().into_bytes().into(),
		}
	}
}

struct Wire<'a> {
	probe: &'a CacheProbe,
	route: Stream,
	session: Stream,
	instructions: Stream,
	tools: Stream,
	initial: Stream,
	history: Stream,
	prefix: Option<Seal>,
	summary_bytes: u64,
	tail: Stream,
}

impl<'a> Wire<'a> {
	fn new(probe: &'a CacheProbe, key: &Key, provider: &str, session: Option<&str>) -> Self {
		let mut route = Stream::new(key, b"route");
		route.field("provider", provider.as_bytes());
		let mut session_key = Stream::new(key, b"session");
		session_key.field("session", session.unwrap_or_default().as_bytes());
		Self {
			probe,
			route,
			session: session_key,
			instructions: Stream::new(key, b"instructions"),
			tools: Stream::new(key, b"tools"),
			initial: Stream::new(key, b"initial"),
			history: Stream::new(key, b"history"),
			prefix: None,
			summary_bytes: 0,
			tail: Stream::new(key, b"tail"),
		}
	}

	fn history(&mut self, bytes: &[u8]) {
		if self.prefix.is_none()
			&& let Previous::Known(b) = &self.probe.previous
		{
			let remain = b.snapshot.history.bytes.saturating_sub(self.history.bytes);
			if remain <= bytes.len() as u64 {
				let (first, rest) = bytes.split_at(remain as usize);
				self.history.feed(first);
				self.prefix = Some(self.history.seal());
				self.history.feed(rest);
				return;
			}
		}
		self.history.feed(bytes);
	}

	fn finish(mut self, key: &Key) -> Diagnostic {
		self.history(&[]);
		let mut index = Stream::new(key, b"capability-index");
		index.feed(self.probe.index.as_bytes());
		let mut skills = Stream::new(key, b"skills");
		for skill in &self.probe.skills {
			skills.field("body", skill.as_bytes());
		}
		let snapshot = Snapshot {
			key_version: self.probe.scope.key_version,
			route: self.route.seal().digest,
			session: self.session.seal().digest,
			instructions: self.instructions.seal(),
			tools: self.tools.seal(),
			capability_index: index.seal().digest,
			skills: skills.seal().digest,
			initial: self.initial.seal(),
			history: self.history.seal(),
			tail_bytes: self.tail.bytes,
			tail_digest: self.tail.seal().digest,
			summary_bytes: self.summary_bytes,
			compactions: self.probe.compactions,
			generation: self.probe.generation,
			media_epoch: self.probe.media_epoch,
			fallback: self.probe.fallback,
		};
		let evidence = match &self.probe.previous {
			Previous::First => Evidence {
				cause: Cause::Initial,
				required_bytes: Some(0),
				preserved_bytes: Some(0),
				eligible_tokens: Some(0),
				reused_tokens: Some(0),
				..Default::default()
			},
			Previous::Gap => Evidence::default(),
			Previous::Known(b) => compare(b, &snapshot, self.prefix.as_ref(), self.probe),
		};
		Diagnostic { snapshot, evidence }
	}
}

fn compare(
	previous: &Baseline,
	current: &Snapshot,
	prefix: Option<&Seal>,
	policy: &CacheProbe,
) -> Evidence {
	let old = &previous.snapshot;
	let mut e = Evidence {
		previous: Some(previous.attempt),
		elapsed_ms: Some(previous.elapsed_ms),
		uncertain_output_tokens: previous.output,
		eligible_upper_bound: previous.input,
		..Default::default()
	};
	if old.key_version != current.key_version {
		e.cause = Cause::KeyRotation;
		return e;
	}
	// Compute the contract before checking any model-visible bytes.
	let route_changed = old.route != current.route;
	let routing_lost = !route_changed && old.session != current.session;
	let rewrite = if policy.access_removed {
		Some(Cause::Authorization)
	} else if policy.rebuild || !old.fallback && current.fallback {
		Some(Cause::CompatibilityFallback)
	} else if route_changed {
		Some(Cause::RouteChange)
	} else if current.generation > old.generation {
		Some(Cause::HeadRebase)
	} else if current.compactions > old.compactions {
		Some(Cause::Compaction)
	} else if current.media_epoch > old.media_epoch {
		Some(Cause::ImageCompaction)
	} else {
		None
	};
	let head = old.instructions.bytes + old.tools.bytes;
	let stable = head + old.initial.bytes;
	let required = match rewrite {
		Some(Cause::CompatibilityFallback | Cause::RouteChange | Cause::HeadRebase) => 0,
		Some(_) => stable,
		None => stable + old.history.bytes,
	};
	e.required_bytes = Some(required);
	e.divergence = if old.instructions != current.instructions {
		Some(if old.capability_index != current.capability_index {
			Section::CapabilityIndex
		} else if old.skills != current.skills {
			Section::Skills
		} else {
			Section::Instructions
		})
	} else if old.tools != current.tools {
		Some(Section::Tools)
	} else if old.initial != current.initial || prefix != Some(&old.history) {
		Some(Section::History)
	} else if route_changed || routing_lost {
		Some(Section::Route)
	} else {
		None
	};
	let head_changed = old.instructions != current.instructions || old.tools != current.tools;
	let history_changed = old.initial != current.initial || prefix != Some(&old.history);
	e.violation = required > 0
		&& (head_changed || old.initial != current.initial || rewrite.is_none() && history_changed);
	e.cause = if routing_lost {
		Cause::UnexpectedRouting
	} else if e.violation {
		if head_changed {
			Cause::UnexpectedHead
		} else {
			Cause::UnexpectedHistory
		}
	} else {
		rewrite.unwrap_or(Cause::NewInput)
	};
	// A digest proves equality of the full required span, or a mismatch.
	// It does not locate a byte inside an unequal span. Do not invent a
	// byte count or shrink the denominator to the last matching field.
	if !e.violation {
		e.preserved_bytes = Some(required);
	}
	e.identical_input = rewrite.is_none()
		&& e.divergence.is_none()
		&& old.history == current.history
		&& old.tail_digest == current.tail_digest
		&& old.tail_bytes == current.tail_bytes;
	if rewrite.is_none() && (old.tail_bytes == 0 || e.identical_input) {
		e.eligible_tokens = previous.input;
	}
	e
}

/// Counts the trailing request-scoped items using the same conditions as
/// NativeContext::chat_messages. Each is a user message on both protocols.
fn shape(request: &ModelRequest) -> (usize, bool, bool) {
	match &request.context {
		ModelContext::Native(native) => {
			let anchored: usize = request
				.media_anchors
				.values()
				.map(|range| range.len())
				.sum();
			let tail = native.volatile != "{}"
				|| native.harness.is_some()
				|| request.content_parts.len() > anchored;
			let summary = native.run_message_summary.is_some();
			(
				usize::from(tail) + usize::from(summary),
				summary,
				native.stable_attachment_count() > 0,
			)
		}
		ModelContext::Sampling(sampling) => (sampling.sampling_messages.len(), false, false),
	}
}

fn field(out: &mut Vec<u8>, name: &str) -> Result<()> {
	serde_json::to_writer(&mut *out, name)?;
	out.push(b':');
	Ok(())
}

/// Serialize a Chat message once. Borrow its model-visible ranges directly
/// from the HTTP payload, even if a text breakpoint moved past large images.
/// The API represents marked strings as one text block. A marker itself
/// is transport metadata and does not belong to the model-visible prefix.
fn message<'a>(out: &'a mut Vec<u8>, item: &Value, breakpoints: bool) -> Result<[&'a [u8]; 3]> {
	let start = out.len();
	let parts = item.get("content").and_then(Value::as_array);
	let Some(parts) = parts.filter(|_| breakpoints) else {
		serde_json::to_writer(&mut *out, item)?;
		return Ok([&out[start..], &[], &[]]);
	};
	let single = parts.len() == 1
		&& parts[0]["type"] == "text"
		&& parts[0]["text"].is_string()
		&& parts[0].as_object().is_some_and(|part| {
			part.keys()
				.all(|name| matches!(name.as_str(), "type" | "text" | "cache_control"))
		});
	let marked = parts
		.iter()
		.rposition(|p| p["type"] == "text" && p.get("cache_control").is_some());
	if !single && marked.is_none() {
		serde_json::to_writer(&mut *out, item)?;
		return Ok([&out[start..], &[], &[]]);
	}
	// A single text block keeps just the encoded string between the
	// surrounding message fields. A multi-part message drops one member.
	let mut before = start;
	let mut kept = start..start;
	let mut after = start;
	out.push(b'{');
	for (i, (name, value)) in item
		.as_object()
		.expect("content belongs to a message")
		.iter()
		.enumerate()
	{
		if i != 0 {
			out.push(b',');
		}
		field(out, name)?;
		if name != "content" {
			serde_json::to_writer(&mut *out, value)?;
			continue;
		}
		before = out.len();
		out.push(b'[');
		for (index, part) in parts.iter().enumerate() {
			if index != 0 {
				out.push(b',');
			}
			if !single && marked != Some(index) {
				serde_json::to_writer(&mut *out, part)?;
				continue;
			}
			out.push(b'{');
			for (position, (key, member)) in
				part.as_object().expect("text block").iter().enumerate()
			{
				let member_start = out.len();
				if position != 0 {
					out.push(b',');
				}
				field(out, key)?;
				let value_start = out.len();
				serde_json::to_writer(&mut *out, member)?;
				if single && key == "text" {
					kept = value_start..out.len();
				} else if !single && key == "cache_control" {
					before = member_start;
					// Remove the adjacent comma, whichever side it is on.
					after = out.len() + usize::from(position == 0);
				}
			}
			out.push(b'}');
		}
		out.push(b']');
		if single {
			after = out.len();
		}
	}
	out.push(b'}');
	Ok([&out[start..before], &out[kept], &out[after..]])
}

fn encode_body(body: &Value, request: &ModelRequest, wire: &mut Wire<'_>) -> Result<Vec<u8>> {
	let Some(map) = body.as_object() else {
		return Ok(serde_json::to_vec(body)?);
	};
	let mut out = vec![b'{'];
	let (tail, summary, initial) = shape(request);
	for (n, (name, value)) in map.iter().enumerate() {
		if n > 0 {
			out.push(b',');
		}
		field(&mut out, name)?;
		if matches!(name.as_str(), "messages" | "input")
			&& let Some(items) = value.as_array()
		{
			wire.route.field("wire", name.as_bytes());
			let stable_end = items.len().saturating_sub(tail);
			let mut first = true;
			let mut head_tools = request.in_history_exposure && !request.tools.is_empty();
			out.push(b'[');
			for (i, item) in items.iter().enumerate() {
				if i > 0 {
					out.push(b',');
				}
				let parts = message(&mut out, item, request.cache_breakpoints)?;
				let len = parts.iter().map(|s| s.len() as u64).sum::<u64>();
				if i == 0 && matches!(item["role"].as_str(), Some("system" | "developer")) {
					wire.instructions.fragments(name, parts);
				} else if i >= stable_end {
					for part in parts {
						wire.tail.feed(part);
					}
					if i == stable_end && summary {
						wire.summary_bytes = len;
					}
				} else if first && head_tools && item["type"] == "additional_tools" {
					wire.tools.fragments("additional_tools", parts);
					// Only the fixed definitions precede the initial context.
					head_tools = false;
				} else {
					if first && initial {
						for part in parts {
							wire.initial.feed(part);
						}
					} else {
						for part in parts {
							wire.history(part);
						}
					}
					first = false;
				}
			}
			out.push(b']');
		} else {
			let start = out.len();
			serde_json::to_writer(&mut out, value)?;
			let bytes = &out[start..];
			match name.as_str() {
				"instructions" => wire.instructions.field(name, bytes),
				"tools" | "response_format" | "text" => wire.tools.field(name, bytes),
				"session_id" | "prompt_cache_key" => wire.session.field(name, bytes),
				"model"
				| "provider"
				| "reasoning"
				| "transforms"
				| "truncation"
				| "prompt_cache_options" => wire.route.field(name, bytes),
				_ => {}
			}
		}
	}
	out.push(b'}');
	Ok(out)
}

pub(super) fn encode(
	body: &Value,
	request: &ModelRequest,
	provider: &str,
	session: Option<&str>,
	keys: Option<&CacheSaltKeys>,
	progress: &dyn InferenceProgressSink,
) -> Result<Vec<u8>> {
	let Some(probe) = progress.cache_probe() else {
		return Ok(serde_json::to_vec(body)?);
	};
	let Some(key) = keys.and_then(|keys| keys.diagnostic_key(&probe.scope).ok()) else {
		return Ok(serde_json::to_vec(body)?);
	};
	let mut wire = Wire::new(probe, &key, provider, session);
	let encoded = encode_body(body, request, &mut wire)?;
	let diagnostic = wire.finish(&key);
	if diagnostic.evidence.violation || diagnostic.evidence.cause == Cause::UnexpectedRouting {
		debug_assert!(
			!probe.strict,
			"pinned Native prefix contract violated in {:?}",
			diagnostic.evidence.divergence
		);
		tracing::warn!(section = ?diagnostic.evidence.divergence, "Native prefix changed unexpectedly");
	}
	probe.offer(diagnostic);
	Ok(encoded)
}

#[cfg(test)]
mod tests {
	use super::super::CacheSaltKey;
	use super::*;
	use aidash_domain::projection::CacheScope;
	use rstest::rstest;
	use serde_json::json;
	use uuid::Uuid;

	fn probe(tenant: &str, version: u32, old: Option<Snapshot>) -> CacheProbe {
		let scope = CacheScope {
			tenant: tenant.to_owned(),
			key_version: version,
		};
		CacheProbe::new(
			scope,
			old.map_or(Previous::First, |snapshot| {
				Previous::Known(Box::new(Baseline {
					attempt: Uuid::nil(),
					elapsed_ms: 3_600_000,
					snapshot,
					input: Some(20_000),
					output: Some(1_000),
				}))
			}),
		)
	}

	fn observe(probe: &CacheProbe, request: &ModelRequest, body: &Value) -> Diagnostic {
		let keys = CacheSaltKeys::new(
			&[
				CacheSaltKey {
					version: 1,
					secret: "key-one".into(),
				},
				CacheSaltKey {
					version: 2,
					secret: "key-two".into(),
				},
			],
			2,
		)
		.unwrap();
		let bytes = encode(
			body,
			request,
			"fixture",
			Some("private-session"),
			Some(&keys),
			probe,
		)
		.unwrap();
		assert_eq!(bytes, serde_json::to_vec(body).unwrap());
		let diagnostic = probe.take().unwrap();
		let serialized = serde_json::to_string(&diagnostic).unwrap();
		assert!(serialized.len() < 4096);
		for text in [
			"private-session",
			"secret-instructions",
			"private-history",
			"key-one",
			"key-two",
			"tenant-a",
		] {
			assert!(!serialized.contains(text));
		}
		diagnostic
	}

	#[rstest]
	#[case("messages", "system")]
	#[case("input", "developer")]
	fn adapter_changes_are_measured_after_serialization(#[case] array: &str, #[case] role: &str) {
		let mut request = ModelRequest::default();
		request.context = ModelContext::native_data(&json!({}));
		let mut body = json!({
			"model":"fixture", "tools":[{"name":"read"}],
			array: [{"role": role, "content":"secret-instructions"},{"role":"user","content":"private-history"}]
		});
		let original = observe(&probe("tenant-a", 1, None), &request, &body);
		assert_eq!(original.evidence.cause, Cause::Initial);
		let next = || probe("tenant-a", 1, Some(original.snapshot.clone()));
		body[array]
			.as_array_mut()
			.unwrap()
			.push(json!({"role":"assistant","content":"step 2"}));
		let append = observe(&next(), &request, &body);
		assert_eq!(append.evidence.cause, Cause::NewInput);
		assert_eq!(
			append.evidence.required_bytes,
			append.evidence.preserved_bytes
		);
		assert_eq!(append.evidence.elapsed_ms, Some(3_600_000));
		assert_eq!(append.evidence.eligible_tokens, Some(20_000));
		assert_eq!(append.evidence.reused_tokens, None);
		assert_ne!(
			append.snapshot.instructions,
			observe(&probe("tenant-b", 1, None), &request, &body)
				.snapshot
				.instructions
		);
		let rotated = observe(
			&probe("tenant-a", 2, Some(original.snapshot.clone())),
			&request,
			&body,
		);
		assert_eq!(rotated.evidence.cause, Cause::KeyRotation);
		assert!(!rotated.evidence.violation);
		body[array][1]["content"] = json!("mutated");
		let changed = observe(&next(), &request, &body);
		assert_eq!(changed.evidence.divergence, Some(Section::History));
		assert!(changed.evidence.violation);
		assert_eq!(
			changed.evidence.required_bytes,
			append.evidence.required_bytes
		);
		assert_eq!(changed.evidence.eligible_tokens, Some(20_000));
		let mut compacted = next();
		compacted.compactions = 1;
		let compact = observe(&compacted, &request, &body);
		assert_eq!(compact.evidence.cause, Cause::Compaction);
		assert!(compact.evidence.required_bytes.unwrap() > 0);
		assert!(compact.evidence.required_bytes < append.evidence.required_bytes);
		assert_eq!(compact.evidence.eligible_tokens, None);
		body["tools"][0]["name"] = json!("unexpected");
		let changed = observe(&compacted, &request, &body);
		assert_eq!(changed.evidence.divergence, Some(Section::Tools));
		assert!(changed.evidence.violation);
	}

	#[rstest]
	#[case(1)]
	#[case(16)]
	#[case(1024)]
	fn moving_tail_does_not_change_the_protected_history(#[case] size: usize) {
		let request = ModelRequest::default();
		let mut messages = vec![json!({"role":"system","content":"secret-instructions"})];
		messages.extend(
			(0..size).map(|n| json!({"role":"user","content":format!("private-history-{n}")})),
		);
		messages.push(json!({"role":"user","content":"clock 0, budget 1"}));
		let mut body = json!({"messages":messages});
		let first = observe(&probe("tenant-a", 1, None), &request, &body);
		body["messages"][size + 1]["content"] = json!("clock 9, budget 0");
		let next = observe(
			&probe("tenant-a", 1, Some(first.snapshot.clone())),
			&request,
			&body,
		);
		assert_eq!(next.snapshot.history, first.snapshot.history);
		assert_eq!(next.evidence.cause, Cause::NewInput);
		assert_eq!(next.evidence.eligible_tokens, None);
		assert_eq!(next.evidence.eligible_upper_bound, Some(20_000));
	}

	#[rstest]
	fn chat_markers_move_without_fabricating_a_history_rewrite() {
		let request = ModelRequest {
			context: ModelContext::native_data(&json!({})),
			cache_breakpoints: true,
			..Default::default()
		};
		let mut body = json!({"messages":[{"role":"system","content":"system"},
			{"role":"user","content":[{"type":"text","text":"private-history","cache_control":{"type":"ephemeral"}}]}]});
		let first = observe(&probe("tenant-a", 1, None), &request, &body);
		body["messages"][1]["content"] = json!("private-history");
		body["messages"]
			.as_array_mut()
			.unwrap()
			.push(json!({"role":"assistant","content":"new"}));
		let next = observe(&probe("tenant-a", 1, Some(first.snapshot)), &request, &body);
		assert_eq!(next.evidence.cause, Cause::NewInput);
	}

	#[rstest]
	#[case(json!([{"type":"text","text":"Initial","cache_control":{"type":"ephemeral"}}]),json!("Initial"))]
	#[case(json!([{"type":"text","text":"Initial"}]),json!("Initial"))]
	#[case(json!([{"type":"text","text":"Page","cache_control":{"type":"ephemeral"}},{"type":"image_url","image_url":{"url":"data:png,AA"}}]),json!([{"type":"text","text":"Page"},{"type":"image_url","image_url":{"url":"data:png,AA"}}]))]
	fn chat_normalizes_only_the_marker_without_copying_media(
		#[case] content: Value,
		#[case] expected: Value,
	) {
		let value = json!({"role":"user","content":content});
		let mut encoded = vec![b'['];
		let visible = message(&mut encoded, &value, true).unwrap().concat();
		assert_eq!(&encoded[1..], serde_json::to_vec(&value).unwrap());
		assert_eq!(
			visible,
			serde_json::to_vec(&json!({"role":"user","content":expected})).unwrap()
		);
	}
}
