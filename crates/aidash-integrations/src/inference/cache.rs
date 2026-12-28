//! Observe exactly what the adapter sends. We serialize each array item into
//! the HTTP buffer once. Only the bytes just written are fed into the MAC.
//! The previous length splits one update, independent of the history length.
use super::CacheSaltKeys;
use crate::Result;
use aidash_application::ports::{InferenceProgressSink, cache::CacheProbe};
use aidash_domain::provider::{
	InputFormat, ModelContext, ModelRequest,
	cache::{
		Baseline, Cause, Diagnostic, Evidence, HistoryWindow, Previous, Seal, Section, Snapshot,
	},
};
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;

type Key = Hmac<Sha256>;
mod media;

struct Stream {
	mac: Key,
	bytes: u64,
	// Only populated for a bounded, local divergence investigation.
	trace: Option<Vec<u8>>,
}

impl Stream {
	fn new(key: &Key, label: &[u8]) -> Self {
		let mut mac = key.clone();
		mac.update(label);
		mac.update(&[0]);
		Self {
			mac,
			bytes: 0,
			trace: None,
		}
	}

	fn feed(&mut self, bytes: &[u8]) {
		if let Some(trace) = &mut self.trace {
			trace.extend_from_slice(&bytes[..bytes.len().min(TRACE_LIMIT - trace.len())]);
		}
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

	/// Fork only the keyed state. A boundary must not alter the complete
	/// field digest or duplicate provisional bytes in a mismatch trace.
	fn boundary(&self, name: &str, bytes: &[u8]) -> Seal {
		let mut prefix = Self {
			mac: self.mac.clone(),
			bytes: self.bytes,
			trace: None,
		};
		prefix.field(name, bytes);
		prefix.seal()
	}
}

struct Wire<'a> {
	probe: &'a CacheProbe,
	route: Stream,
	session: Stream,
	instructions: Stream,
	prologue: Stream,
	tools: Stream,
	journal_prefix: Option<Seal>,
	initial: Stream,
	history: Stream,
	media: media::Media,
	prefix: Option<Seal>,
	summary_bytes: u64,
	tail: Stream,
}

impl<'a> Wire<'a> {
	fn new(
		probe: &'a CacheProbe,
		key: &Key,
		provider: &str,
		session: Option<&str>,
		request: &ModelRequest,
	) -> Self {
		let mut route = Stream::new(key, b"route");
		route.field("provider", provider.as_bytes());
		let mut session_key = Stream::new(key, b"session");
		session_key.field("session", session.unwrap_or_default().as_bytes());
		Self {
			probe,
			route,
			session: session_key,
			instructions: Stream::new(key, b"instructions"),
			prologue: Stream::new(key, b"prologue"),
			tools: Stream::new(key, b"tools"),
			journal_prefix: None,
			initial: Stream::new(key, b"initial"),
			history: Stream::new(key, b"history"),
			media: media::Media::plan(key, probe, request),
			prefix: None,
			summary_bytes: 0,
			tail: Stream::new(key, b"tail"),
		}
	}

	fn history(&mut self, mut bytes: &[u8]) {
		if self.prefix.is_none()
			&& let Previous::Known(b) = &self.probe.previous
		{
			// Capture both possible boundaries in the same streaming pass.
			// Neither the serialized prefix nor the media is read a second time.
			if self.media.matched.is_none()
				&& let Some(stop) = &self.media.cut
				&& stop.bytes <= b.snapshot.history.bytes
				&& let Some(offset) = stop.bytes.checked_sub(self.history.bytes)
				&& offset <= bytes.len() as u64
			{
				let (first, rest) = bytes.split_at(offset as usize);
				self.history.feed(first);
				self.media.matched = Some(self.history.seal());
				bytes = rest;
			}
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

	fn finish(mut self, key: &Key, input_format: InputFormat) -> Diagnostic {
		self.history(&[]);
		let mut index = Stream::new(key, b"capability-index");
		index.feed(self.probe.index.as_bytes());
		let mut skills = Stream::new(key, b"skills");
		for skill in &self.probe.skills {
			skills.field("body", skill.as_bytes());
		}
		let omissions = &self.probe.omissions;
		let digest = |label: &[u8], entries: &[aidash_domain::media::MediaKey]| {
			if entries.is_empty() {
				return None;
			}
			let mut stream = Stream::new(key, label);
			for item in entries {
				stream.feed(&item.seq.to_be_bytes());
				stream.feed(&(item.index as u64).to_be_bytes());
			}
			Some(stream.seal().digest)
		};
		let snapshot = Snapshot {
			key_version: self.probe.scope.key_version,
			memory_role: None,
			input_format: Some(input_format),
			route: self.route.seal().digest,
			session: self.session.seal().digest,
			instructions: self.instructions.seal(),
			prologue: self.prologue.seal(),
			tools: self.tools.seal(),
			before_journal: self
				.journal_prefix
				.clone()
				.filter(|_| self.probe.journal_tools == Some(0)),
			capability_index: index.seal().digest,
			skills: skills.seal().digest,
			initial: self.initial.seal(),
			history: self.history.seal(),
			before_media: None,
			media: self.media.finish(),
			unavailable_media: digest(b"unavailable-media", &omissions.unavailable),
			unsupported_media: digest(b"unsupported-media", &omissions.unsupported),
			tail_bytes: self.tail.bytes,
			tail_digest: self.tail.seal().digest,
			summary_bytes: self.summary_bytes,
			window: self.probe.window,
			isolated_reading: self.probe.isolated_reading,
			compactions: self.probe.compactions,
			authorization_rewrites: self.probe.authorization_rewrites,
			generation: self.probe.generation,
			media_epoch: self.probe.media_epoch,
			fallback: self.probe.fallback,
			public_skill_sources: true,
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
			Previous::Known(b) => compare(
				b,
				&snapshot,
				self.prefix.as_ref(),
				&self.media,
				self.journal_prefix.as_ref(),
				self.probe,
			),
		};
		Diagnostic { snapshot, evidence }
	}
}

fn compare(
	previous: &Baseline,
	current: &Snapshot,
	prefix: Option<&Seal>,
	media: &media::Media,
	journal_prefix: Option<&Seal>,
	policy: &CacheProbe,
) -> Evidence {
	let old = &previous.snapshot;
	let mut e = Evidence {
		previous: Some(previous.attempt),
		previous_input_tokens: previous.input,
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
	// A model switch or narrower provider preferences do not change the
	// renderer contract. Only a declared protocol switch changes the framing
	// from the first item, regardless of what the adapter actually emitted.
	let protocol_changed = old.input_format.is_some() && old.input_format != current.input_format;
	let route_changed = protocol_changed || old.route != current.route;
	let (summary_switch, window_change) = match (old.window, current.window) {
		(Some(HistoryWindow::StandaloneSummary), Some(HistoryWindow::ContinuedSummary { .. }))
		| (Some(HistoryWindow::ContinuedSummary { .. }), Some(HistoryWindow::StandaloneSummary)) => {
			(true, false)
		}
		(
			Some(HistoryWindow::ContinuedSummary { through: was }),
			Some(HistoryWindow::ContinuedSummary { through: now }),
		) => (false, now < was),
		(Some(HistoryWindow::Goal { .. }), Some(HistoryWindow::Goal { .. })) => {
			(false, old.window != current.window)
		}
		(a, b) if a == b => (false, false),
		// An older record without a selection cannot certify this comparison.
		_ => return e,
	};
	let isolation_released = old.isolated_reading && !current.isolated_reading;
	let routing_lost = !route_changed && !summary_switch && old.session != current.session;
	let rebuild = policy.rebuild || !old.fallback && current.fallback;
	// A head-rebuild route can introduce Journal retrieval exactly once.
	// The boundary is from the previous authenticated request, independent
	// of which bytes happen to match in this request.
	let journal = old.before_journal.as_ref().filter(|_| {
		!protocol_changed
			&& !rebuild
			&& !isolation_released
			&& current.generation == old.generation
			&& policy.journal_tools.is_some_and(|count| count > 0)
	});
	let rewrite = if protocol_changed {
		Some(Cause::RouteChange)
	} else if rebuild || summary_switch || isolation_released {
		Some(Cause::CompatibilityFallback)
	} else if current.generation > old.generation {
		Some(Cause::HeadRebase)
	} else if current.authorization_rewrites > old.authorization_rewrites {
		Some(Cause::Authorization)
	} else if current.compactions > old.compactions || window_change {
		Some(Cause::Compaction)
	} else if journal.is_some() {
		Some(Cause::CompatibilityFallback)
	} else if current.media_epoch > old.media_epoch {
		Some(Cause::ImageCompaction)
	} else if old.unavailable_media != current.unavailable_media {
		Some(Cause::Authorization)
	} else if old.unsupported_media != current.unsupported_media {
		Some(Cause::CompatibilityFallback)
	} else {
		None
	};
	let head = old.instructions.bytes + old.tools.bytes;
	let stable = head + old.initial.bytes;
	let text_auth_rewrite = rewrite == Some(Cause::Authorization)
		&& current.authorization_rewrites > old.authorization_rewrites;
	let media_rewrite = (matches!(rewrite, Some(Cause::Authorization | Cause::ImageCompaction))
		&& !text_auth_rewrite)
		|| rewrite == Some(Cause::CompatibilityFallback)
			&& !rebuild
			&& !summary_switch
			&& !isolation_released;
	let keep = media.cut.as_ref().filter(|_| media_rewrite);
	let required = match rewrite {
		_ if let Some(stable_tools) = journal => old.instructions.bytes + stable_tools.bytes,
		Some(Cause::RouteChange) => 0,
		Some(Cause::CompatibilityFallback) if summary_switch => 0,
		Some(Cause::HeadRebase) => old.prologue.bytes,
		Some(Cause::CompatibilityFallback) if rebuild || isolation_released => old.prologue.bytes,
		Some(Cause::Authorization) if text_auth_rewrite => head,
		Some(_) => stable + keep.map_or(0, |prefix| prefix.bytes),
		None => stable + old.history.bytes,
	};
	// A legacy first-image seal, an over-cap inventory or a partial group
	// cannot prove the exact affected boundary. Still check the head.
	e.required_bytes = (!media_rewrite || journal.is_some() || keep.is_some()).then_some(required);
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
		&& match rewrite {
			_ if journal.is_some() => {
				old.instructions != current.instructions || journal_prefix != journal
			}
			Some(Cause::HeadRebase) => old.prologue != current.prologue,
			Some(Cause::CompatibilityFallback) if rebuild || isolation_released => {
				old.prologue != current.prologue
			}
			Some(Cause::Authorization) if text_auth_rewrite => head_changed,
			Some(_) => {
				head_changed
					|| old.initial != current.initial
					|| keep.is_some() && media.matched.as_ref() != keep
			}
			None => head_changed || history_changed,
		};
	e.cause = if routing_lost {
		Cause::UnexpectedRouting
	} else if e.violation {
		if head_changed {
			Cause::UnexpectedHead
		} else {
			Cause::UnexpectedHistory
		}
	} else {
		rewrite.unwrap_or(if route_changed {
			Cause::RouteChange
		} else {
			Cause::NewInput
		})
	};
	// A digest proves equality of the full required span, or a mismatch.
	// It does not locate a byte inside an unequal span. Do not invent a
	// byte count or shrink the denominator to the last matching field.
	if !e.violation {
		e.preserved_bytes = e.required_bytes;
	}
	e.identical_input = rewrite.is_none()
		&& e.divergence.is_none()
		&& old.history == current.history
		&& old.tail_digest == current.tail_digest
		&& old.tail_bytes == current.tail_bytes;
	if !route_changed && rewrite.is_none() && (old.tail_bytes == 0 || e.identical_input) {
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

#[cfg(test)]
std::thread_local! {
	static SERIALIZED_ITEMS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether a member of a text part is a cache breakpoint, in the Chat or the
/// Responses spelling.
fn is_breakpoint(key: &str) -> bool {
	matches!(
		key,
		"cache_control" | aidash_domain::provider::responses::CACHE_BREAKPOINT_KEY
	)
}

/// Serialize a message or tool result once. Borrow its model-visible ranges
/// directly from the HTTP payload, even if a text breakpoint moved past large
/// images. A marked string becomes one text block: message content on Chat,
/// a tool result on Responses, whose messages are arrays either way. A marker
/// itself is transport metadata and does not belong to the model-visible prefix.
fn message<'a>(out: &'a mut Vec<u8>, item: &Value, breakpoints: bool) -> Result<[&'a [u8]; 3]> {
	#[cfg(test)]
	SERIALIZED_ITEMS.set(SERIALIZED_ITEMS.get() + 1);
	let start = out.len();
	let (body, text_type) = if item["type"] == "function_call_output" {
		("output", "input_text")
	} else {
		("content", "text")
	};
	let parts = item.get(body).and_then(Value::as_array);
	let Some(parts) = parts.filter(|_| breakpoints) else {
		serde_json::to_writer(&mut *out, item)?;
		return Ok([&out[start..], &[], &[]]);
	};
	let single = parts.len() == 1
		&& parts[0]["type"] == text_type
		&& parts[0]["text"].is_string()
		&& parts[0].as_object().is_some_and(|part| {
			part.keys()
				.all(|name| matches!(name.as_str(), "type" | "text") || is_breakpoint(name))
		});
	let marked = parts.iter().rposition(|part| {
		matches!(part["type"].as_str(), Some("text" | "input_text"))
			&& part
				.as_object()
				.is_some_and(|part| part.keys().any(|key| is_breakpoint(key)))
	});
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
		.expect("an input item with parts")
		.iter()
		.enumerate()
	{
		if i != 0 {
			out.push(b',');
		}
		field(out, name)?;
		if name != body {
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
				} else if !single && is_breakpoint(key) {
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

/// Capture the point after the ordinary functions, before any Journal
/// additions, closing delimiters or provider-owned tools. The plan route
/// wraps the functions in a namespace. Write each wire value only once.
fn function_boundary(
	out: &mut Vec<u8>,
	items: &[Value],
	request: &ModelRequest,
	journal: usize,
) -> Result<Option<usize>> {
	let count = request.tools.len();
	let ordinary = count.saturating_sub(journal);
	let mut boundary = None;
	let mut valid = items.len() >= count && journal <= count;
	out.push(b'[');
	for (i, item) in items.iter().enumerate() {
		if i == ordinary {
			boundary = Some(out.len());
		}
		if i > 0 {
			out.push(b',');
		}
		if i == 0
			&& item["type"] == "namespace"
			&& let Some(fields) = item.as_object()
		{
			out.push(b'{');
			for (n, (name, value)) in fields.iter().enumerate() {
				if n > 0 {
					out.push(b',');
				}
				field(out, name)?;
				if name == "tools"
					&& let Some(functions) = value.as_array()
				{
					boundary = function_boundary(out, functions, request, journal)?;
				} else {
					serde_json::to_writer(&mut *out, value)?;
				}
			}
			out.push(b'}');
			// Other top-level entries are provider-owned.
			for extra in &items[1..] {
				out.push(b',');
				serde_json::to_writer(&mut *out, extra)?;
			}
			out.push(b']');
			return Ok(boundary);
		}
		if (ordinary..count).contains(&i) {
			let name = item
				.get("name")
				.or_else(|| item.pointer("/function/name"))
				.and_then(Value::as_str);
			valid &= name == Some(request.tools[i].name.as_str());
		}
		serde_json::to_writer(&mut *out, item)?;
	}
	if ordinary == items.len() {
		boundary = Some(out.len());
	}
	out.push(b']');
	Ok(boundary.filter(|_| valid))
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
					// A permitted rebase may replace the capability index and
					// tool definitions, but the contract before them survives.
					let content = &item["content"];
					if let Some(text) = content.as_str().or_else(|| content[0]["text"].as_str())
						&& let Some(salt) = text.strip_suffix(&request.instructions)
						&& let Some(fixed) = request
							.instructions
							.get(..wire.probe.fixed_instruction_bytes)
					{
						let role = item["role"].as_str().expect("instruction role");
						wire.prologue
							.fragments(role, [salt.as_bytes(), fixed.as_bytes()]);
					}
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
						wire.media.observe(item, &wire.history);
						for part in parts {
							wire.history(part);
						}
					}
					first = false;
				}
			}
			out.push(b']');
		} else if name == "tools"
			&& let Some(count) = wire.probe.journal_tools
			&& let Some(items) = value.as_array()
		{
			let start = out.len();
			let stop = function_boundary(&mut out, items, request, count)?;
			wire.journal_prefix =
				stop.map(|stop| wire.tools.boundary("functions", &out[start..stop]));
			wire.tools.field(name, &out[start..]);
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

// On a mismatch only, try to reproduce the required bytes from the authorized
// renderer. Only a match to the *previous* persisted MAC can establish a byte
// offset. Never retain prompt bytes, re-read media or turn a mismatch into a
// shorter requirement. With no authenticated reconstruction the violation
// still fails preservation, but its position is unknown.
const TRACE_LIMIT: usize = 1024 * 1024;

fn verified_position(
	old: &Snapshot,
	actual: &Diagnostic,
	body: &Value,
	request: &ModelRequest,
	probe: &CacheProbe,
	key: &Key,
	keys: &CacheSaltKeys,
) -> Option<u64> {
	use aidash_domain::provider::responses;
	if !request.content_parts.is_empty() {
		return None;
	}
	let salt = request
		.cache_scope
		.as_ref()
		.map(|scope| keys.line(scope))
		.transpose()
		.ok()?
		.unwrap_or_default();
	let text = format!("{salt}{}", request.instructions);
	let expected = if body.get("messages").is_some() {
		let mut expected = request.input_body();
		let content = &mut expected["messages"][0]["content"];
		if content.is_array() {
			content[0]["text"] = Value::String(text);
		} else {
			*content = Value::String(text);
		}
		expected
	} else {
		let mut expected = if body.get("provider").is_some() {
			responses::encoded_openrouter_input_body(request).ok()?
		} else {
			let mut expected = responses::encoded_input_body(request).ok()?;
			super::responses::drop_unreplayable_reasoning(&mut expected);
			expected
		};
		super::responses::lead_with_instructions(&mut expected, &text);
		expected
	};
	let current = &actual.snapshot;
	type Select = for<'a, 'b> fn(&'a mut Wire<'b>) -> &'a mut Stream;
	let (base, required, history, select): (u64, &Seal, bool, Select) =
		if actual.evidence.required_bytes == Some(old.prologue.bytes) {
			(0, &old.prologue, false, |wire| &mut wire.prologue)
		} else if old.instructions != current.instructions {
			(0, &old.instructions, false, |wire| &mut wire.instructions)
		} else if old.tools != current.tools {
			(old.instructions.bytes, &old.tools, false, |wire| {
				&mut wire.tools
			})
		} else if old.initial != current.initial {
			(
				old.instructions.bytes + old.tools.bytes,
				&old.initial,
				false,
				|wire| &mut wire.initial,
			)
		} else {
			(
				old.instructions.bytes + old.tools.bytes + old.initial.bytes,
				&old.history,
				true,
				|wire| &mut wire.history,
			)
		};
	let capture = |value: &Value, authenticate: bool| {
		let mut wire = Wire::new(probe, key, "", None, request);
		select(&mut wire).trace = Some(Vec::new());
		encode_body(value, request, &mut wire).ok()?;
		wire.history(&[]);
		let matches = if history {
			wire.prefix.as_ref() == Some(required)
		} else {
			select(&mut wire).seal() == *required
		};
		if authenticate && !matches {
			return None;
		}
		let stream = select(&mut wire);
		Some((stream.bytes, stream.trace.take()?))
	};
	let (_, before) = capture(&expected, true)?;
	let (new_len, after) = capture(body, false)?;
	let common = before
		.iter()
		.zip(&after)
		.take_while(|(a, b)| a == b)
		.count() as u64;
	if common < required.bytes && (common < TRACE_LIMIT as u64 || new_len == common) {
		Some(base + common)
	} else {
		None
	}
}

/// Observe cache-prefix diagnostics for a streaming [`WireBody`] without
/// materializing binary media payloads in memory (ADR 0246).
pub(super) fn observe_wire_body(
	wire_body: &aidash_domain::provider::wire::WireBody,
	parts: &[aidash_domain::provider::ContentPart],
	request: &ModelRequest,
	provider: &str,
	session: Option<&str>,
	keys: Option<&CacheSaltKeys>,
	progress: &dyn InferenceProgressSink,
) -> Result<()> {
	let Some(probe) = progress.cache_probe() else {
		return Ok(());
	};
	if keys
		.and_then(|k| k.diagnostic_key(&probe.scope).ok())
		.is_none()
	{
		return Ok(());
	}
	use aidash_domain::provider::{ContentPart, wire::WireSegment};
	use sha2::Digest as _;
	let mut buf = Vec::new();
	for segment in &wire_body.segments {
		match segment {
			WireSegment::Bytes(bytes) => buf.extend_from_slice(bytes),
			WireSegment::MediaBase64 { index } => {
				let Some(part) = parts.get(*index) else {
					return Err(crate::Error::Invalid(
						"missing media part for wire slot".into(),
					));
				};
				let token = match part {
					ContentPart::Handle(handle) => {
						format!("aidash:handle:{}:{}", handle.sha256, handle.size_bytes)
					}
					ContentPart::Image { bytes, .. } | ContentPart::Audio { bytes, .. } => {
						format!("aidash:raw:{:x}:{}", Sha256::digest(bytes), bytes.len())
					}
					ContentPart::EncodedImage { base64, .. } => {
						format!(
							"aidash:b64:{:x}:{}",
							Sha256::digest(base64.as_bytes()),
							base64.len()
						)
					}
					ContentPart::Text(_) => {
						return Err(crate::Error::Invalid(
							"wire media slot points to text".into(),
						));
					}
				};
				buf.extend_from_slice(token.as_bytes());
			}
		}
	}
	let body: Value = serde_json::from_slice(&buf)?;
	let _ = encode(&body, request, provider, session, keys, progress)?;
	Ok(())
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
	let mut wire = Wire::new(probe, &key, provider, session, request);
	let encoded = encode_body(body, request, &mut wire)?;
	let mut diagnostic = wire.finish(&key, request.input_format);
	if diagnostic.evidence.violation
		&& let Previous::Known(old) = &probe.previous
		&& let Some(keys) = keys
	{
		diagnostic.evidence.preserved_bytes =
			verified_position(&old.snapshot, &diagnostic, body, request, probe, &key, keys);
	}
	if diagnostic.evidence.violation || diagnostic.evidence.cause == Cause::UnexpectedRouting {
		// Reject this attempt in development without unwinding the worker.
		// The harness still needs the witness and the pre-dispatch outcome.
		if cfg!(debug_assertions) && probe.strict {
			let failure =
				aidash_application::ports::cache::PrefixViolation(diagnostic.evidence.divergence);
			probe.offer(diagnostic);
			return Err(crate::Error::Port(Box::new(failure)));
		}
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

	fn encode_fixture(probe: &CacheProbe, request: &ModelRequest, body: &Value) -> Result<Vec<u8>> {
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
		encode(
			body,
			request,
			"fixture",
			Some("private-session"),
			Some(&keys),
			probe,
		)
	}

	fn observe(probe: &CacheProbe, request: &ModelRequest, body: &Value) -> Diagnostic {
		let bytes = encode_fixture(probe, request, body).unwrap();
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
		let request = ModelRequest {
			input_format: if array == "input" {
				InputFormat::Responses
			} else {
				InputFormat::Chat
			},
			context: ModelContext::native_data(&json!({})),
			..Default::default()
		};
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
		assert_eq!(append.evidence.previous_input_tokens, Some(20_000));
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
		assert_eq!(compact.evidence.previous_input_tokens, Some(20_000));
		body["tools"][0]["name"] = json!("unexpected");
		let changed = observe(&compacted, &request, &body);
		assert_eq!(changed.evidence.divergence, Some(Section::Tools));
		assert!(changed.evidence.violation);
	}

	#[rstest]
	#[case(InputFormat::Chat, "messages", "system")]
	#[case(InputFormat::Responses, "input", "developer")]
	fn a_planned_window_change_protects_the_head_and_only_relaxes_that_comparison(
		#[case] input_format: InputFormat,
		#[case] array: &str,
		#[case] role: &str,
	) {
		use aidash_domain::projection::{
			ProjectionVersion,
			native::{Envelope, NativeContext, Source, Trust},
		};
		let request = ModelRequest {
			input_format,
			context: ModelContext::Native(NativeContext {
				revision: ProjectionVersion::NativeV5,
				standalone: false,
				attachments: vec![Envelope {
					source: Source::Evidence,
					provenance: json!({}),
					revision: None,
					trust: Trust::Data,
					content: json!("goal"),
				}],
				history: vec![],
				run_message_summary: None,
				volatile: "{}".into(),
				harness: None,
			}),
			..Default::default()
		};
		let goal = |messages, attachments| HistoryWindow::Goal {
			messages,
			attachments,
		};
		let summary = |through| HistoryWindow::ContinuedSummary { through };
		let encode = |window, compactions, previous, initial, text| {
			let mut p = probe("tenant-a", 1, previous);
			p.window = Some(window);
			p.compactions = compactions;
			let body = json!({array:[{"role":role,"content":"secret-instructions"},
				{"role":"user","content":initial},{"role":"user","content":text}]});
			observe(&p, &request, &body)
		};
		for (old, new, fold) in [
			(goal(0, 0), goal(2, 0), 0),
			(goal(3, 0), goal(3, 1), 0),
			(goal(3, 1), goal(0, 0), 0),
			(summary(5), summary(12), 1),
			(summary(10), summary(6), 0),
		] {
			let first = encode(old, 0, None, "goal", "private-history");
			let stable = first.snapshot.instructions.bytes + first.snapshot.initial.bytes;
			let next = |initial| {
				encode(
					new,
					fold,
					Some(first.snapshot.clone()),
					initial,
					"shortened",
				)
			};
			let cut = next("goal");
			assert_eq!(cut.evidence.cause, Cause::Compaction);
			assert_eq!(cut.evidence.preserved_bytes, Some(stable));
			assert_eq!(cut.evidence.eligible_tokens, None);
			assert_eq!(next("other goal").evidence.cause, Cause::UnexpectedHistory);
			let bad = encode(new, fold, Some(cut.snapshot), "goal", "replaced again");
			assert_eq!(bad.evidence.cause, Cause::UnexpectedHistory);
			assert!(bad.evidence.violation);
		}
		let first = encode(summary(4), 0, None, "goal", "private-history");
		let longer = encode(
			summary(9),
			0,
			Some(first.snapshot.clone()),
			"goal",
			"replaced",
		);
		assert_eq!(longer.evidence.cause, Cause::UnexpectedHistory);
		let independent = encode(
			HistoryWindow::StandaloneSummary,
			0,
			Some(first.snapshot),
			"different",
			"independent",
		);
		assert_eq!(independent.evidence.cause, Cause::CompatibilityFallback);
		assert_eq!(independent.evidence.required_bytes, Some(0));
	}

	#[rstest]
	#[case::chat(InputFormat::Chat, "messages", "system")]
	#[case::responses(InputFormat::Responses, "input", "developer")]
	fn native_v5_summary_refresh_requires_intact_history_prefix(
		#[case] input_format: InputFormat,
		#[case] array: &str,
		#[case] role: &str,
	) {
		use aidash_domain::projection::{
			ProjectionVersion,
			native::{Envelope, NativeContext, RunMessageSummary, Source, Trust},
		};
		let make_request = |seq: u64, summary: &str| ModelRequest {
			input_format,
			context: ModelContext::Native(NativeContext {
				revision: ProjectionVersion::NativeV5,
				standalone: false,
				attachments: vec![Envelope {
					source: Source::Evidence,
					provenance: json!({}),
					revision: None,
					trust: Trust::Data,
					content: json!("goal"),
				}],
				history: vec![],
				run_message_summary: Some(Box::new(
					serde_json::from_value::<RunMessageSummary>(json!({
						"data": {
							"source": Source::RunMessageSummary,
							"provenance": {"through_input_seq": seq},
							"revision": seq,
							"trust": Trust::Data,
							"content": summary
						},
						"order": {
							"source": Source::Harness,
							"provenance": "aidash",
							"revision": Value::Null,
							"trust": Trust::Aidash,
							"content": {
								"run_message_order": format!("Inputs 1 through {seq} have been summarized.")
							}
						}
					}))
					.unwrap(),
				)),
				volatile: "{}".into(),
				harness: None,
			}),
			..Default::default()
		};
		let body = |tool_content: &str, summary: &str| {
			json!({
				array: [
					{"role": role, "content": "secret-instructions"},
					{"role": "user", "content": "goal"},
					{"role": "user", "content": tool_content},
					{"role": "user", "content": summary}
				]
			})
		};
		let first_req = make_request(185, "Summary through 185.");
		let mut first_probe = probe("tenant-a", 1, None);
		first_probe.strict = true;
		let first = observe(
			&first_probe,
			&first_req,
			&body("full thread_read payload", "Summary through 185."),
		);
		assert_eq!(first.evidence.cause, Cause::Initial);

		let second_req = make_request(186, "Summary through 186.");
		let mut preserved_probe = probe("tenant-a", 1, Some(first.snapshot.clone()));
		preserved_probe.strict = true;
		let preserved = observe(
			&preserved_probe,
			&second_req,
			&body("full thread_read payload", "Summary through 186."),
		);
		assert!(!preserved.evidence.violation);
		assert_eq!(preserved.evidence.divergence, None);
		assert_eq!(preserved.evidence.cause, Cause::NewInput);
		assert_eq!(
			preserved.evidence.preserved_bytes,
			preserved.evidence.required_bytes
		);

		let mut offloaded_probe = probe("tenant-a", 1, Some(first.snapshot.clone()));
		let offloaded = observe(
			&offloaded_probe,
			&second_req,
			&body("aidash.context.offloaded-result/1", "Summary through 186."),
		);
		assert!(offloaded.evidence.violation);
		assert_eq!(offloaded.evidence.divergence, Some(Section::History));
		assert_eq!(offloaded.evidence.cause, Cause::UnexpectedHistory);

		offloaded_probe = probe("tenant-a", 1, Some(first.snapshot));
		offloaded_probe.strict = true;
		let changed = body("aidash.context.offloaded-result/1", "Summary through 186.");
		let result = encode_fixture(&offloaded_probe, &second_req, &changed);
		if cfg!(debug_assertions) {
			let error = result.unwrap_err();
			assert!(error.provider_dispatch_blocked());
			let crate::Error::Port(source) = error else {
				panic!("expected a dispatch refusal")
			};
			let failure = source
				.downcast_ref::<aidash_application::ports::cache::PrefixViolation>()
				.unwrap();
			assert_eq!(failure.0, Some(Section::History));
		} else {
			assert_eq!(result.unwrap(), serde_json::to_vec(&changed).unwrap());
		}
		assert!(offloaded_probe.take().unwrap().evidence.violation);
	}

	#[rstest]
	#[case("messages", "system", InputFormat::Chat)]
	#[case("input", "developer", InputFormat::Responses)]
	fn third_request_distinguishes_a_load_from_a_changed_head(
		#[case] array: &str,
		#[case] role: &str,
		#[case] input_format: InputFormat,
	) {
		let request = ModelRequest {
			input_format,
			instructions: "contract\nindex A\nskill A".into(),
			context: ModelContext::native_data(&json!({})),
			..Default::default()
		};
		let mut body = json!({
			"model":"fixture", "tools":[{"name":"load"}],
			array:[{"role":role,"content":request.instructions},{"role":"user","content":"task"}]
		});
		let configured = |snapshot| {
			let mut probe = probe("tenant-a", 1, snapshot);
			probe.fixed_instruction_bytes = "contract".len();
			probe.index = "index A".into();
			probe.skills = vec!["skill A".into()];
			probe
		};
		let first = observe(&configured(None), &request, &body);
		body[array]
			.as_array_mut()
			.unwrap()
			.push(json!({"role":"assistant","content":"load A"}));
		let second = observe(&configured(Some(first.snapshot)), &request, &body);
		let previous = &second.snapshot;
		let third = || configured(Some(previous.clone()));
		body[array]
			.as_array_mut()
			.unwrap()
			.push(json!({"role":"user","content":"exposure A"}));
		let appended = observe(&third(), &request, &body);
		let now = &appended.snapshot;
		assert_eq!(now.instructions, previous.instructions);
		assert_eq!(now.tools, previous.tools);
		assert_eq!(now.capability_index, previous.capability_index);
		assert_eq!(now.skills, previous.skills);
		assert!(now.history.bytes > previous.history.bytes);
		assert_eq!(appended.evidence.divergence, None);
		assert_eq!(
			appended.evidence.required_bytes,
			appended.evidence.preserved_bytes
		);
		// Change exactly one input at a time. A reported cache miss by
		// itself cannot tell which of these transformations occurred.
		for section in [
			Section::Instructions,
			Section::CapabilityIndex,
			Section::Skills,
			Section::Tools,
			Section::History,
		] {
			let mut probe = third();
			let mut changed = body.clone();
			match section {
				Section::Instructions => {
					changed[array][0]["content"] = json!("rewritten\nindex A\nskill A")
				}
				Section::CapabilityIndex => {
					probe.index = "index B".into();
					changed[array][0]["content"] = json!("contract\nindex B\nskill A");
				}
				Section::Skills => {
					probe.skills = vec!["skill B".into()];
					changed[array][0]["content"] = json!("contract\nindex A\nskill B");
				}
				Section::Tools => changed["tools"][0]["name"] = json!("browse"),
				Section::History => changed[array][2]["content"] = json!("load B"),
				_ => unreachable!(),
			}
			let evidence = observe(&probe, &request, &changed).evidence;
			assert!(evidence.violation);
			assert_eq!(evidence.divergence, Some(section));
			assert_eq!(evidence.required_bytes, appended.evidence.required_bytes);

			// Pinned routes fail the dispatch in development only. Both builds
			// keep the same violation for settlement, including its denominator.
			probe.strict = true;
			let result = encode_fixture(&probe, &request, &changed);
			if cfg!(debug_assertions) {
				let error = result.unwrap_err();
				assert!(error.provider_dispatch_blocked());
				let crate::Error::Port(source) = error else {
					panic!("expected a dispatch refusal")
				};
				let failure = source
					.downcast_ref::<aidash_application::ports::cache::PrefixViolation>()
					.unwrap();
				assert_eq!(failure.0, Some(section));
			} else {
				assert_eq!(result.unwrap(), serde_json::to_vec(&changed).unwrap());
			}
			let pinned = probe.take().unwrap().evidence;
			assert!(pinned.violation);
			assert_eq!(pinned.divergence, Some(section));
			assert_eq!(pinned.required_bytes, evidence.required_bytes);
		}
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
		// Every original visible item contributes once, including when
		// the new item crosses the prior seal boundary.
		let visible_bytes: u64 = body["messages"].as_array().unwrap()[1..=size]
			.iter()
			.map(|m| serde_json::to_vec(m).unwrap().len() as u64)
			.sum();
		assert_eq!(first.snapshot.history.bytes, visible_bytes);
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
		assert_eq!(next.evidence.previous_input_tokens, Some(20_000));

		// A real append splits the stream at the previous boundary. Count
		// the required HTTP serialization of each item, including the system
		// message and moving tail. A second pass over history would exceed it.
		let new_item = json!({"role":"assistant","content":"new result"});
		let new_bytes = serde_json::to_vec(&new_item).unwrap().len() as u64;
		body["messages"]
			.as_array_mut()
			.unwrap()
			.insert(size + 1, new_item);
		SERIALIZED_ITEMS.set(0);
		let appended = observe(&probe("tenant-a", 1, Some(next.snapshot)), &request, &body);
		assert_eq!(SERIALIZED_ITEMS.get(), size + 3);
		assert_eq!(appended.snapshot.history.bytes, visible_bytes + new_bytes);
		assert_eq!(appended.evidence.cause, Cause::NewInput);
		assert_eq!(
			appended.evidence.preserved_bytes,
			appended.evidence.required_bytes
		);
	}

	#[rstest]
	#[case(InputFormat::Chat, false)]
	#[case(InputFormat::Responses, false)]
	#[case(InputFormat::Responses, true)]
	fn first_offload_extends_only_the_authorized_journal_tools(
		#[case] input_format: InputFormat,
		#[case] namespace: bool,
	) {
		use aidash_domain::provider::ToolSpec;
		let tool = |name: &str| ToolSpec {
			name: name.to_owned(),
			description: "stable".to_owned(),
			parameters: json!({"type":"object"}),
		};
		let mut request = ModelRequest {
			input_format,
			instructions: "secret-instructions".into(),
			tools: vec![tool("file_read"), tool("thread_read")],
			context: ModelContext::native_data(&json!({"task":"private-history"})),
			..Default::default()
		};
		let body = |request: &ModelRequest| match input_format {
			InputFormat::Chat => request.input_body(),
			InputFormat::Responses if namespace => {
				aidash_domain::provider::responses::encoded_input_body(request).unwrap()
			}
			InputFormat::Responses => {
				aidash_domain::provider::responses::encoded_openrouter_input_body(request).unwrap()
			}
		};
		// A predecessor collected a full tools witness without a Journal
		// boundary. An observation-only upgrade cannot rewrite that digest.
		let prior = observe(&probe("tenant-a", 1, None), &request, &body(&request));
		let mut first = probe("tenant-a", 1, Some(prior.snapshot));
		first.journal_tools = Some(0);
		let resumed = observe(&first, &request, &body(&request));
		assert_eq!(resumed.evidence.cause, Cause::NewInput);
		assert!(resumed.evidence.identical_input);
		let before = resumed.snapshot;
		request
			.tools
			.extend([tool("journal_read"), tool("journal_search")]);
		let replay = |old: &Snapshot, request: &ModelRequest, compactions: u64| {
			let mut next = probe("tenant-a", 1, Some(old.clone()));
			next.compactions = compactions;
			next.journal_tools = Some(2);
			observe(&next, request, &body(request))
		};
		let after = replay(&before, &request, 1);
		assert_eq!(after.evidence.cause, Cause::Compaction);
		assert!(!after.evidence.violation);
		assert!(after.evidence.required_bytes.unwrap() > before.instructions.bytes);
		assert_eq!(
			after.evidence.preserved_bytes,
			after.evidence.required_bytes
		);
		// Offloading a new result on arrival does not shorten prior history.
		let arrival = replay(&before, &request, 0);
		assert_eq!(arrival.evidence.cause, Cause::CompatibilityFallback);
		assert!(!arrival.evidence.violation);
		// No blanket exception at the transition or after the extension.
		request.tools[1].description.push('!');
		assert_eq!(
			replay(&before, &request, 1).evidence.cause,
			Cause::UnexpectedHead
		);
		request.tools[1] = tool("thread_read");
		request.tools[3].description.push('!');
		assert!(replay(&after.snapshot, &request, 2).evidence.violation);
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

	/// The Responses marker moves from one tool result to the next, and an
	/// unmarked request sends the same results as strings.
	#[rstest]
	fn responses_markers_move_without_fabricating_a_history_rewrite() {
		let request = ModelRequest {
			input_format: InputFormat::Responses,
			context: ModelContext::native_data(&json!({})),
			cache_breakpoints: true,
			..Default::default()
		};
		let text = |text: &str, marked: bool| {
			aidash_domain::provider::responses::input_text(json!(text), marked)
		};
		let result = |id: &str, output: Value| json!({"type":"function_call_output","call_id":id,"output":output});
		let mut body = json!({"input":[
			{"role":"developer","content":[text("system", true)]},
			{"role":"user","content":[text("task", false)]},
			result("a", json!([text("private-history", true)])),
		]});
		let first = observe(&probe("tenant-a", 1, None), &request, &body);
		body["input"][2] = result("a", json!([text("private-history", false)]));
		body["input"]
			.as_array_mut()
			.unwrap()
			.push(result("b", json!([text("new", true)])));
		let next = observe(
			&probe("tenant-a", 1, Some(first.snapshot.clone())),
			&request,
			&body,
		);
		assert_eq!(next.evidence.cause, Cause::NewInput);
		// Turning markers off changes only their framing.
		body["input"][0]["content"] = json!([text("system", false)]);
		body["input"][2] = result("a", json!("private-history"));
		let unmarked = ModelRequest {
			cache_breakpoints: false,
			..request.clone()
		};
		let plain = observe(
			&probe("tenant-a", 1, Some(first.snapshot.clone())),
			&unmarked,
			&body,
		);
		assert_eq!(plain.evidence.cause, Cause::NewInput);
		// A changed result is still a rewrite.
		body["input"][2] = result("a", json!("rewritten"));
		let changed = observe(
			&probe("tenant-a", 1, Some(first.snapshot)),
			&unmarked,
			&body,
		);
		assert_eq!(changed.evidence.cause, Cause::UnexpectedHistory);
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

	#[rstest]
	#[case::compatible_adapter(true, Cause::CompatibilityFallback)]
	#[case::exposure_rebase(false, Cause::HeadRebase)]
	fn legitimate_rebuild_still_protects_the_fixed_instructions(
		#[case] fallback: bool,
		#[case] cause: Cause,
	) {
		let mut request = ModelRequest {
			instructions: "contract and agent\nTools: a".into(),
			..Default::default()
		};
		let fixed = "contract and agent".len();
		let mut initial = probe("tenant-a", 1, None);
		initial.fixed_instruction_bytes = fixed;
		let first = observe(&initial, &request, &request.input_body());
		let mut next = probe("tenant-a", 1, Some(first.snapshot));
		next.fixed_instruction_bytes = fixed;
		next.fallback = fallback;
		next.generation = 1;
		request.instructions = "contract and agent\nTools: b".into();
		let rebuilt = observe(&next, &request, &request.input_body());
		assert_eq!(rebuilt.evidence.cause, cause);
		assert_eq!(rebuilt.evidence.required_bytes, Some(fixed as u64));
		assert_eq!(
			rebuilt.evidence.preserved_bytes,
			rebuilt.evidence.required_bytes
		);
		request.instructions = "contract and other\nTools: b".into();
		let changed = observe(&next, &request, &request.input_body());
		assert!(changed.evidence.violation);
		assert_eq!(changed.evidence.cause, Cause::UnexpectedHead);
	}

	#[rstest]
	fn a_pre_2014_skill_envelope_rebuilds_once_without_its_integrity_pins() {
		use aidash_domain::projection::{
			ProjectionVersion,
			native::{Envelope, NativeContext, Source, Trust},
		};
		let request = ModelRequest {
			context: ModelContext::Native(NativeContext {
				revision: ProjectionVersion::NativeV5,
				standalone: false,
				attachments: vec![Envelope {
					source: Source::ContextSource,
					provenance: json!({}),
					revision: None,
					trust: Trust::Data,
					content: json!("summary"),
				}],
				history: vec![],
				run_message_summary: None,
				volatile: "{}".into(),
				harness: None,
			}),
			..Default::default()
		};
		// The same persisted Run-volatility Skill contribution, as the previous
		// binary and this one render it into the stable initial context.
		let identity = json!({"source":"aidash://node/aidash.pdf","item":"registry_skills/aidash.pdf","range":null});
		let mut pinned = identity.clone();
		pinned["revision"] = json!("sha256:pin");
		let legacy = json!({"context_sources":[{"provenance":{"identity":pinned,
			"fetched_digest":"sha256:fetched","content_digest":"sha256:content"},"content":"summary"}]});
		let public =
			json!({"context_sources":[{"provenance":{"identity":identity},"content":"summary"}]});
		let turn = |previous: Option<Snapshot>, rebuild, initial: &Value, text| {
			let mut p = probe("tenant-a", 1, previous);
			p.rebuild = rebuild;
			let body = json!({"messages":[{"role":"system","content":"secret-instructions"},
				{"role":"user","content":initial.to_string()},{"role":"user","content":text}]});
			observe(&p, &request, &body)
		};
		let mut old = turn(None, false, &legacy, "private-history").snapshot;
		old.public_skill_sources = false;
		// Re-rendering without a recorded reason is the reported violation.
		let unplanned = turn(Some(old.clone()), false, &public, "private-history");
		assert!(unplanned.evidence.violation);
		assert_eq!(unplanned.evidence.cause, Cause::UnexpectedHistory);
		assert_eq!(unplanned.evidence.divergence, Some(Section::History));
		let rebased = turn(Some(old), true, &public, "private-history");
		assert!(!rebased.evidence.violation);
		assert_eq!(rebased.evidence.cause, Cause::CompatibilityFallback);
		assert!(rebased.snapshot.public_skill_sources);
		// The next unchanged turn keeps the whole prefix without another rebuild.
		let next = turn(Some(rebased.snapshot), false, &public, "private-history");
		assert!(!next.evidence.violation);
		assert_eq!(next.evidence.cause, Cause::NewInput);
		assert!(next.evidence.identical_input);
	}

	#[rstest]
	fn exact_first_divergence_uses_only_an_authenticated_reconstruction() {
		let request = ModelRequest {
			instructions: "contract".into(),
			..Default::default()
		};
		let mut actual = request.input_body();
		let first = observe(&probe("tenant-a", 1, None), &request, &actual);
		let next = probe("tenant-a", 1, Some(first.snapshot));
		let expected = serde_json::to_vec(&actual["messages"][0]).unwrap();
		let offset = expected.windows(8).position(|w| w == b"contract").unwrap() + 4;
		actual["messages"][0]["content"] = json!("contXact");
		let changed = observe(&next, &request, &actual);
		assert!(changed.evidence.violation);
		assert_eq!(changed.evidence.preserved_bytes, Some(offset as u64));
		let changed_request = ModelRequest {
			instructions: "contXact".into(),
			..request
		};
		let unknown = observe(&next, &changed_request, &actual);
		assert!(unknown.evidence.violation);
		assert_eq!(unknown.evidence.preserved_bytes, None);
	}

	#[rstest]
	fn an_explicit_route_change_is_distinct_from_losing_the_sticky_session() {
		let request = ModelRequest {
			instructions: "contract".into(),
			..Default::default()
		};
		let mut body = request.input_body();
		body["model"] = json!("pinned-route");
		body["session_id"] = json!("sticky-one");
		let first = observe(&probe("tenant-a", 1, None), &request, &body);
		let next = || probe("tenant-a", 1, Some(first.snapshot.clone()));
		body["session_id"] = json!("sticky-two");
		let lost = observe(&next(), &request, &body);
		assert_eq!(lost.evidence.cause, Cause::UnexpectedRouting);
		assert_eq!(lost.evidence.divergence, Some(Section::Route));
		assert!(!lost.evidence.identical_input);
		assert_eq!(lost.evidence.preserved_bytes, lost.evidence.required_bytes);
		body["model"] = json!("permitted-fallback");
		let changed = observe(&next(), &request, &body);
		assert_eq!(changed.evidence.cause, Cause::RouteChange);
		assert_eq!(changed.evidence.eligible_tokens, None);
		assert_eq!(changed.evidence.previous, Some(Uuid::nil()));
		assert_eq!(
			changed.evidence.required_bytes,
			lost.evidence.required_bytes
		);
		assert!(changed.evidence.required_bytes.unwrap() > 0);
		// A different route cannot license an unrelated mutation in the same
		// Chat renderer. The required span was known before examining the body.
		body["messages"][0]["content"] = json!("unrelated rewrite");
		let corrupted = observe(&next(), &request, &body);
		assert!(corrupted.evidence.violation);
		assert_eq!(corrupted.evidence.cause, Cause::UnexpectedHead);
		assert_eq!(
			corrupted.evidence.required_bytes,
			lost.evidence.required_bytes
		);
		let responses = ModelRequest {
			input_format: InputFormat::Responses,
			..request
		};
		let different_wire = json!({"model":"fallback","input":[{"role":"developer","content":[{"type":"input_text","text":"contract"}]}]});
		let declared = observe(&next(), &responses, &different_wire);
		assert_eq!(declared.evidence.cause, Cause::RouteChange);
		assert_eq!(declared.evidence.required_bytes, Some(0));
		assert!(!declared.evidence.violation);
	}

	#[rstest]
	#[case(InputFormat::Chat, "messages", "system", "content", "image_url")]
	#[case(InputFormat::Responses, "input", "developer", "content", "input_image")]
	#[case(InputFormat::Responses, "input", "developer", "output", "input_image")]
	fn a_later_revocation_cannot_hide_an_earlier_rewrite(
		#[case] format: InputFormat,
		#[case] array: &str,
		#[case] role: &str,
		#[case] field: &str,
		#[case] image: &str,
	) {
		use aidash_domain::{media::MediaKey, provider::ContentPart};
		let a = MediaKey { seq: 2, index: 0 };
		let b = MediaKey { seq: 4, index: 0 };
		let page = || ContentPart::Image {
			media_type: "image/png".into(),
			bytes: vec![0],
		};
		let mut request = ModelRequest {
			input_format: format,
			context: ModelContext::native_data(&json!({})),
			media_anchors: [(a, 0..1), (b, 1..2)].into(),
			content_parts: vec![page(), page()],
			..Default::default()
		};
		let item = |id| {
			let content = json!([{"type":image,"image_url":"data:image/png;base64,AA=="}]);
			if field == "output" {
				json!({"type":"function_call_output","call_id":id,"output":content})
			} else {
				json!({"role":"user","content":content})
			}
		};
		let mut body = json!({"model":"fixture",array:[
			{"role":role,"content":"secret-instructions"},
			{"role":"user","content":"private-history"},
			item("a"),
			{"role":"assistant","content":"note between pages"},
			item("b")
		]});
		let original = observe(&probe("tenant-a", 1, None), &request, &body);
		let mut missing = probe("tenant-a", 1, Some(original.snapshot));
		missing.omissions.unavailable.push(b);
		let before = body[array].as_array().unwrap()[1..4]
			.iter()
			.map(|v| v.to_string().len() as u64)
			.sum::<u64>();
		let second = body[array][4][field].take();
		body[array][4][field] = json!([{"type":"text","text":aidash_domain::projection::native::media_text("omitted")}]);
		request.content_parts[1] = ContentPart::Text("omitted".into());
		body[array][3]["content"] = json!("silently changed");
		let mismatch = observe(&missing, &request, &body);
		assert_eq!(mismatch.evidence.cause, Cause::UnexpectedHistory);
		assert!(mismatch.evidence.violation);
		body[array][3]["content"] = json!("note between pages");
		let denied = observe(&missing, &request, &body);
		assert_eq!(denied.evidence.cause, Cause::Authorization);
		assert_eq!(
			denied.evidence.preserved_bytes,
			Some(denied.snapshot.instructions.bytes + before)
		);
		let restored = probe("tenant-a", 1, Some(denied.snapshot));
		body[array][4][field] = second;
		request.content_parts[1] = page();
		body[array][3]["content"] = json!("changed on restoration");
		assert!(observe(&restored, &request, &body).evidence.violation);

		// The second page inside a single wire item and inventories over
		// the bound cannot prove an independent offset.
		let page_b = body[array][4][field][0].take();
		body[array][2][field].as_array_mut().unwrap().push(page_b);
		body[array].as_array_mut().unwrap().truncate(3);
		let group = observe(&probe("tenant-a", 1, None), &request, &body);
		let mut drop = probe("tenant-a", 1, Some(group.snapshot));
		drop.omissions.unavailable.push(b);
		request.content_parts[1] = ContentPart::Text("omitted".into());
		body[array][2][field][1] =
			json!({"type":"text","text":aidash_domain::projection::native::media_text("omitted")});
		let ambiguous = observe(&drop, &request, &body);
		assert_eq!(ambiguous.evidence.cause, Cause::Authorization);
		assert_eq!(ambiguous.evidence.required_bytes, None);
		assert_eq!(ambiguous.evidence.preserved_bytes, None);
		for seq in 5..=11 {
			let i = request.content_parts.len();
			request.content_parts.push(page());
			request
				.media_anchors
				.insert(MediaKey { seq, index: 0 }, i..i + 1);
			body[array].as_array_mut().unwrap().push(item("extra"));
		}
		let over = observe(&probe("tenant-a", 1, None), &request, &body);
		assert!(over.snapshot.media.is_none());
	}

	#[rstest]
	#[case(InputFormat::Chat, "messages", "system", "image_url")]
	#[case(InputFormat::Responses, "input", "developer", "input_image")]
	fn media_changes_protect_prior_text_and_do_not_exempt_the_next_request(
		#[case] format: InputFormat,
		#[case] array: &str,
		#[case] role: &str,
		#[case] image: &str,
	) {
		use aidash_domain::{media::MediaKey, provider::ContentPart};
		let unavailable = MediaKey { seq: 3, index: 0 };
		let mut request = ModelRequest {
			input_format: format,
			context: ModelContext::native_data(&json!({})),
			media_anchors: [(unavailable, 0..1)].into(),
			content_parts: vec![ContentPart::Image {
				media_type: "image/png".into(),
				bytes: vec![0],
			}],
			..Default::default()
		};
		let mut body = json!({"model":"fixture","tools":[{"name":"read"}],
		array: [
			{"role":role,"content":"secret-instructions"},
			{"role":"user","content":"private-history"},
			{"role":"assistant","content":"page note"},
			{"role":"user","content":[{"type":image,"image_url":"data:image/png;base64,AA=="}]},
			{"role":"assistant","content":"later note"}
		]});
		let original = observe(&probe("tenant-a", 1, None), &request, &body);
		let old = &original.snapshot;
		let stable = old.instructions.bytes + old.tools.bytes + old.initial.bytes;
		let before = body[array].as_array().unwrap()[1..3]
			.iter()
			.map(|v| v.to_string().len() as u64)
			.sum::<u64>();
		let mut drop = probe("tenant-a", 1, Some(old.clone()));
		drop.omissions.unavailable.push(unavailable);
		let dropped_image = body[array][3]["content"].take();
		let page = std::mem::replace(
			&mut request.content_parts[0],
			ContentPart::Text("omitted".into()),
		);
		body[array][3]["content"] = json!([{"type":"text","text":aidash_domain::projection::native::media_text("omitted")}]);
		let mut legacy = old.clone();
		legacy.media = None;
		legacy.before_media = old.media.as_ref().unwrap()[0]
			.as_ref()
			.unwrap()
			.before
			.clone();
		let mut unknown = probe("tenant-a", 1, Some(legacy));
		unknown.omissions.unavailable.push(unavailable);
		let unproven = observe(&unknown, &request, &body);
		assert_eq!(unproven.evidence.required_bytes, None);
		assert_eq!(unproven.evidence.preserved_bytes, None);
		let missing = observe(&drop, &request, &body);
		assert_eq!(missing.evidence.cause, Cause::Authorization);
		assert_eq!(missing.evidence.required_bytes, Some(stable + before));
		assert_eq!(missing.evidence.preserved_bytes, Some(stable + before));
		assert!(!missing.evidence.violation);
		let mut route = probe("tenant-a", 1, Some(old.clone()));
		route.omissions.unsupported.push(unavailable);
		let fallback = observe(&route, &request, &body);
		assert_eq!(fallback.evidence.cause, Cause::CompatibilityFallback);
		assert_eq!(fallback.evidence.required_bytes, Some(stable + before));
		let mut budget = probe("tenant-a", 1, Some(old.clone()));
		budget.media_epoch = 1;
		let overflow = observe(&budget, &request, &body);
		assert_eq!(overflow.evidence.cause, Cause::ImageCompaction);
		assert_eq!(overflow.evidence.preserved_bytes, Some(stable + before));
		// A replacement worker restores the committed diagnostic, including
		// the eviction epoch. Retrying the omission must protect all the bytes
		// again, even the text that followed the evicted page.
		let saved = serde_json::to_vec(&overflow.snapshot).unwrap();
		let mut resumed = probe("tenant-a", 1, Some(serde_json::from_slice(&saved).unwrap()));
		resumed.media_epoch = 1;
		resumed.strict = true;
		let retry = observe(&resumed, &request, &body);
		assert!(retry.evidence.identical_input);
		assert_eq!(retry.evidence.cause, Cause::NewInput);
		assert_eq!(
			retry.evidence.preserved_bytes,
			Some(stable + overflow.snapshot.history.bytes)
		);
		let mut mutated = body.clone();
		mutated[array][4]["content"] = json!("changed after eviction");
		let result = encode_fixture(&resumed, &request, &mutated);
		if cfg!(debug_assertions) {
			assert!(result.unwrap_err().provider_dispatch_blocked());
		} else {
			assert_eq!(result.unwrap(), serde_json::to_vec(&mutated).unwrap());
		}
		let witness = resumed.take().unwrap().evidence;
		assert!(witness.violation);
		assert_eq!(witness.cause, Cause::UnexpectedHistory);

		body[array][2]["content"] = json!("changed before the image");
		for policy in [&drop, &route, &budget] {
			let mismatch = observe(policy, &request, &body);
			assert!(mismatch.evidence.violation);
			assert_eq!(mismatch.evidence.cause, Cause::UnexpectedHistory);
		}
		body[array][2]["content"] = json!("page note");
		let mut unchanged = probe("tenant-a", 1, Some(missing.snapshot.clone()));
		unchanged.omissions.unavailable.push(unavailable);
		let retry = observe(&unchanged, &request, &body);
		assert!(retry.evidence.identical_input);
		assert_eq!(
			retry.evidence.required_bytes,
			Some(stable + missing.snapshot.history.bytes)
		);
		body[array][4]["content"] = json!("changed after the omission");
		assert!(observe(&unchanged, &request, &body).evidence.violation);
		body[array][4]["content"] = json!("later note");
		body[array][3]["content"] = dropped_image;
		request.content_parts[0] = page;
		let restored = observe(
			&probe("tenant-a", 1, Some(missing.snapshot)),
			&request,
			&body,
		);
		assert_eq!(restored.evidence.cause, Cause::Authorization);
		assert!(!restored.evidence.violation);
	}

	#[test]
	fn record_media_observation_preserves_pinned_native_cache_probe_prefix() {
		use aidash_application::execution::{media_observation_budget, record_media_observation};
		use aidash_domain::{
			ToolCallState,
			context::{Context, ContextEvent},
			projection::{
				ProjectionVersion, native,
				rollout::{Features, Pin},
			},
		};
		let mut context = Context {
			native_revision: ProjectionVersion::NativeV5,
			cache_pin: Some(Pin {
				features: Features {
					rendering: true,
					..Default::default()
				},
				task_state: false,
				salt_version: 1,
			}),
			..Default::default()
		};
		let pinned = json!({"task_id": Uuid::nil().to_string(), "goal": "summarize pages"});
		let budget = media_observation_budget(&ToolCallState {
			request_window: 8192,
			..Default::default()
		});
		assert_eq!(budget, 512);
		let mut previous = None;
		for step in 1..=6 {
			record_media_observation(
				&mut context,
				&format!("step-{step} {}", "obs".repeat(200)),
				Some(step),
				budget,
			);
			let request = ModelRequest {
				instructions: "contract".into(),
				context: ModelContext::Native(native::native_context(&context, &pinned)),
				..Default::default()
			};
			let body = request.input_body();
			let mut next = probe("tenant-a", 1, previous.take());
			next.strict = true;
			next.compactions = context.prefix_rewrites();
			let diagnostic = observe(&next, &request, &body);
			assert!(
				!diagnostic.evidence.violation,
				"step {step}: {diagnostic:?}"
			);
			assert_ne!(
				diagnostic.evidence.cause,
				Cause::UnexpectedHistory,
				"step {step}: {diagnostic:?}"
			);
			previous = Some(diagnostic.snapshot);
		}
		let total_bytes: usize = context
			.events()
			.filter(|event| matches!(event, ContextEvent::ModelMediaObservation { .. }))
			.map(|event| event.to_string().len())
			.sum();
		assert!(total_bytes > budget);
		assert_eq!(context.prefix_rewrites(), 0);
	}

	#[rstest]
	fn restore_summarized_advances_authorization_rewrite_boundary() {
		use aidash_domain::{
			context::{
				Context, ContextEvent, HistoryEntry,
				summary::{
					ExecutionSummary, SummaryContent, SummaryDependencies, SummaryProvider,
					SummarySource,
				},
			},
			projection::{ProjectionVersion, native::native_context},
			provider::ToolCall,
			registry::EntityRef,
		};
		let call = |id: &str| ToolCall {
			id: id.into(),
			name: "workspace_read".into(),
			arguments: json!({"id": id}),
		};
		let absorbed = vec![
			HistoryEntry::new(
				1,
				ContextEvent::Assistant {
					provider_activity: vec![],
					epoch: 1,
					text: String::new(),
					calls: vec!["c1".into()],
					reasoning: None,
				},
			),
			HistoryEntry::new(2, ContextEvent::tool(call("c1"), json!({"ok": true}))),
		];
		let summary = ExecutionSummary {
			version: 1,
			content: SummaryContent {
				intent: "Complete task".into(),
				constraints: vec![],
				decisions: vec!["summary prose".into()],
				unresolved: vec![],
				resolved: vec![],
				artifacts: vec![],
				verification: vec![],
			},
			source: SummarySource {
				from_seq: 1,
				through_seq: 2,
				absorbed: vec![[1, 2]],
				entries_digest:
					"sha256:0000000000000000000000000000000000000000000000000000000000000000".into(),
			},
			previous: None,
			dependencies: SummaryDependencies::default(),
			policy_version: "1".into(),
			provider: SummaryProvider {
				model: EntityRef {
					id: "fixture".into(),
					version: "1".into(),
				},
				definition_digest:
					"sha256:1111111111111111111111111111111111111111111111111111111111111111".into(),
			},
			digest: "sha256:2222222222222222222222222222222222222222222222222222222222222222"
				.into(),
		};
		let mut context = Context {
			native_revision: ProjectionVersion::NativeV5,
			execution_summary: Some(Box::new(summary)),
			journal: aidash_domain::context::JournalCursor {
				head: 4,
				imported_through: 0,
				inferred_through: 4,
			},
			..Default::default()
		};
		context.history.push(HistoryEntry::new(
			3,
			ContextEvent::Assistant {
				provider_activity: vec![],
				epoch: 2,
				text: String::new(),
				calls: vec!["c2".into()],
				reasoning: None,
			},
		));
		context.history.push(HistoryEntry::new(
			4,
			ContextEvent::tool(call("c2"), json!({"step": 2})),
		));
		let pinned = json!({"task": {"description": "Complete task"}});
		let request_for = |ctx: &Context| ModelRequest {
			instructions: "contract".into(),
			context: ModelContext::Native(native_context(ctx, &pinned)),
			..Default::default()
		};
		let before_req = request_for(&context);
		let first = observe(
			&probe("tenant-a", 1, None),
			&before_req,
			&before_req.input_body(),
		);

		aidash_application::context::restore_summarized(&mut context, absorbed).unwrap();
		let after_req = request_for(&context);
		let mut next = probe("tenant-a", 1, Some(first.snapshot.clone()));
		next.compactions = context.prefix_rewrites();
		next.authorization_rewrites = context.authorization_rewrites;
		next.strict = true;
		let resumed = observe(&next, &after_req, &after_req.input_body());
		let head = first.snapshot.instructions.bytes + first.snapshot.tools.bytes;
		assert_eq!(resumed.evidence.cause, Cause::Authorization);
		assert!(!resumed.evidence.violation);
		assert_eq!(resumed.evidence.required_bytes, Some(head));
		assert_eq!(resumed.evidence.preserved_bytes, Some(head));

		// Combined with a compaction on the resume step, authorization still wins
		// so dropping execution_summary from `initial` does not cause a violation.
		let mut compacted_resume = probe("tenant-a", 1, Some(first.snapshot.clone()));
		compacted_resume.compactions = next.compactions + 1;
		compacted_resume.authorization_rewrites = context.authorization_rewrites;
		compacted_resume.strict = true;
		let combined = observe(&compacted_resume, &after_req, &after_req.input_body());
		assert_eq!(combined.evidence.cause, Cause::Authorization);
		assert!(!combined.evidence.violation);

		// Head changes are still violations during a text authorization rewrite.
		let mut bad_head = after_req.clone();
		bad_head.instructions = "mutated contract".into();
		let mut head_probe = probe("tenant-a", 1, Some(first.snapshot));
		head_probe.authorization_rewrites = context.authorization_rewrites;
		let bad = observe(&head_probe, &bad_head, &bad_head.input_body());
		assert!(bad.evidence.violation);
		assert_eq!(bad.evidence.cause, Cause::UnexpectedHead);

		// No lingering exemption once authorization_rewrites stops advancing.
		let mut mutated = context.clone();
		mutated.history[0].event = ContextEvent::tool(call("c1"), json!({"ok": false}));
		let mutated_req = request_for(&mutated);
		let mut follow_up = probe("tenant-a", 1, Some(resumed.snapshot));
		follow_up.authorization_rewrites = context.authorization_rewrites;
		let unexpected = observe(&follow_up, &mutated_req, &mutated_req.input_body());
		assert!(unexpected.evidence.violation);
		assert_eq!(unexpected.evidence.cause, Cause::UnexpectedHistory);
	}

	#[rstest]
	fn withhold_reasoning_advances_authorization_rewrite_boundary() {
		use aidash_domain::{
			context::{Context, ContextEvent},
			projection::{ProjectionVersion, native::native_context},
			provider::{
				ToolCall,
				reasoning::{ChatTextField, Reasoning},
			},
		};
		let call = |id: &str| ToolCall {
			id: id.into(),
			name: "workspace_read".into(),
			arguments: json!({"id": id}),
		};
		let mut context = Context {
			native_revision: ProjectionVersion::NativeV5,
			..Default::default()
		};
		context.push(ContextEvent::Assistant {
			provider_activity: vec![],
			epoch: 1,
			text: String::new(),
			calls: vec!["a".into()],
			reasoning: Some(Reasoning::ChatText {
				field: ChatTextField::ReasoningContent,
				text: "before".into(),
			}),
		});
		context.push(ContextEvent::tool(call("a"), json!({"ok": true})));
		context.push(ContextEvent::Assistant {
			provider_activity: vec![],
			epoch: 2,
			text: String::new(),
			calls: vec!["b".into()],
			reasoning: Some(Reasoning::ChatText {
				field: ChatTextField::ReasoningContent,
				text: "quotes secret".into(),
			}),
		});
		context.push(ContextEvent::tool(call("b"), json!({"ok": true})));
		let pinned = json!({"task": {"description": "Complete task"}});
		let request_for = |ctx: &Context| ModelRequest {
			instructions: "contract".into(),
			context: ModelContext::Native(native_context(ctx, &pinned)),
			..Default::default()
		};
		let before_req = request_for(&context);
		let first = observe(
			&probe("tenant-a", 1, None),
			&before_req,
			&before_req.input_body(),
		);

		context.history[1].event = ContextEvent::tool(call("a"), ContextEvent::revoked_result("a"));
		let before_rewrites = context.authorization_rewrites;
		context.withhold_reasoning_after_withheld_results();
		assert_eq!(context.authorization_rewrites, before_rewrites + 1);
		// Calling again without new changes is idempotent.
		context.withhold_reasoning_after_withheld_results();
		assert_eq!(context.authorization_rewrites, before_rewrites + 1);
		let after_req = request_for(&context);
		let mut next = probe("tenant-a", 1, Some(first.snapshot));
		next.compactions = context.prefix_rewrites();
		next.authorization_rewrites = context.authorization_rewrites;
		next.strict = true;
		let redacted = observe(&next, &after_req, &after_req.input_body());
		assert_eq!(redacted.evidence.cause, Cause::Authorization);
		assert!(!redacted.evidence.violation);
	}

	#[rstest]
	fn memory_recall_revocation_advances_authorization_rewrite_boundary() {
		use aidash_domain::{
			context::{Context, ContextEvent},
			projection::{ProjectionVersion, native::native_context},
		};
		let mut context = Context {
			native_revision: ProjectionVersion::NativeV5,
			..Default::default()
		};
		context.push(ContextEvent::MemoryRecall {
			sources: vec![],
			documents: vec![],
			content: Some(json!({
				"status": "ready",
				"facts": [
					{"id": "a", "revision": 1, "text": "fact A", "evidence": []},
					{"id": "b", "revision": 1, "text": "fact B", "evidence": []}
				]
			})),
			legacy_unavailable: Default::default(),
		});
		let pinned = json!({"task": {"description": "Complete task"}});
		let request_for = |ctx: &Context| ModelRequest {
			instructions: "contract".into(),
			context: ModelContext::Native(native_context(ctx, &pinned)),
			..Default::default()
		};
		let before_req = request_for(&context);
		let first = observe(
			&probe("tenant-a", 1, None),
			&before_req,
			&before_req.input_body(),
		);
		let head = first.snapshot.instructions.bytes + first.snapshot.tools.bytes;

		// Unchanged bytes keep Cause::NewInput with zero violation.
		let mut unchanged = probe("tenant-a", 1, Some(first.snapshot.clone()));
		unchanged.strict = true;
		let same = observe(&unchanged, &before_req, &before_req.input_body());
		assert_eq!(same.evidence.cause, Cause::NewInput);
		assert!(!same.evidence.violation);

		// Revoking fact B and advancing authorization_rewrites yields Cause::Authorization.
		if let ContextEvent::MemoryRecall { content, .. } = &mut context.history[0].event {
			*content = Some(json!({
				"status": "ready",
				"facts": [{"id": "a", "revision": 1, "text": "fact A", "evidence": []}]
			}));
		}
		context.record_authorization_rewrite();
		let after_req = request_for(&context);
		let mut revoked_probe = probe("tenant-a", 1, Some(same.snapshot));
		revoked_probe.authorization_rewrites = context.authorization_rewrites;
		revoked_probe.strict = true;
		let revoked = observe(&revoked_probe, &after_req, &after_req.input_body());
		assert_eq!(revoked.evidence.cause, Cause::Authorization);
		assert!(!revoked.evidence.violation);
		assert_eq!(revoked.evidence.required_bytes, Some(head));
		assert_eq!(revoked.evidence.preserved_bytes, Some(head));
	}

	#[rstest]
	#[case::chat(InputFormat::Chat, "messages", "system")]
	#[case::responses(InputFormat::Responses, "input", "developer")]
	fn independent_reading_release_is_a_justified_boundary_without_weakening_either_phase(
		#[case] input_format: InputFormat,
		#[case] array: &str,
		#[case] role: &str,
	) {
		let fixed = "contract and agent".len();
		let isolated_request = ModelRequest {
			input_format,
			instructions: "contract and agent".into(),
			context: ModelContext::native_data(&json!({})),
			..Default::default()
		};
		let mut isolated_body = json!({
			"model": "fixture",
			"session_id": "sticky-run",
			"tools": [{"name": "file_read"}, {"name": "work_return"}],
			array: [
				{"role": role, "content": isolated_request.instructions},
				{"role": "user", "content": "isolated initial"}
			]
		});
		let isolated_probe = |snapshot, strict, journal_tools| {
			let mut p = probe("tenant-a", 1, snapshot);
			p.fixed_instruction_bytes = fixed;
			p.isolated_reading = true;
			p.strict = strict;
			p.journal_tools = journal_tools;
			p
		};
		let first = observe(
			&isolated_probe(None, true, Some(0)),
			&isolated_request,
			&isolated_body,
		);
		assert!(first.snapshot.isolated_reading);
		assert_eq!(first.evidence.cause, Cause::Initial);

		// Within isolated reading, appending is allowed and mutations still fail.
		isolated_body[array]
			.as_array_mut()
			.unwrap()
			.push(json!({"role": "assistant", "content": "read page"}));
		let second = observe(
			&isolated_probe(Some(first.snapshot.clone()), true, Some(0)),
			&isolated_request,
			&isolated_body,
		);
		assert!(second.snapshot.isolated_reading);
		assert!(!second.evidence.violation);
		assert_eq!(second.evidence.cause, Cause::NewInput);

		let mut bad_isolated_tools = isolated_body.clone();
		bad_isolated_tools["tools"][0]["name"] = json!("shell");
		let bad_head = observe(
			&isolated_probe(Some(second.snapshot.clone()), false, Some(0)),
			&isolated_request,
			&bad_isolated_tools,
		);
		assert!(bad_head.evidence.violation);
		assert_eq!(bad_head.evidence.cause, Cause::UnexpectedHead);

		let mut bad_isolated_history = isolated_body.clone();
		bad_isolated_history[array][1]["content"] = json!("tampered isolated initial");
		let bad_history = observe(
			&isolated_probe(Some(second.snapshot.clone()), false, Some(0)),
			&isolated_request,
			&bad_isolated_history,
		);
		assert!(bad_history.evidence.violation);
		assert_eq!(bad_history.evidence.cause, Cause::UnexpectedHistory);

		// Releasing isolated reading permits full head/tools/initial/history rewrite,
		// including when journal tools arrive simultaneously, while keeping prologue
		// and sticky session intact.
		let full_request = ModelRequest {
			input_format,
			instructions: "contract and agent\nindex A\nskill A\nservice guidance".into(),
			context: ModelContext::native_data(&json!({})),
			..Default::default()
		};
		let mut full_body = json!({
			"model": "fixture",
			"session_id": "sticky-run",
			"tools": [
				{"name": "file_read"},
				{"name": "shell"},
				{"name": "work_return"},
				{"name": "journal_read"},
				{"name": "journal_search"}
			],
			array: [
				{"role": role, "content": full_request.instructions},
				{"role": "user", "content": "full initial with sources"}
			]
		});
		let full_probe = |snapshot, strict, journal_tools| {
			let mut p = probe("tenant-a", 1, snapshot);
			p.fixed_instruction_bytes = fixed;
			p.index = "index A".into();
			p.skills = vec!["skill A".into()];
			p.isolated_reading = false;
			p.strict = strict;
			p.journal_tools = journal_tools;
			p
		};
		let released = observe(
			&full_probe(Some(second.snapshot.clone()), true, Some(2)),
			&full_request,
			&full_body,
		);
		assert!(!released.snapshot.isolated_reading);
		assert!(!released.evidence.violation);
		assert_eq!(released.evidence.cause, Cause::CompatibilityFallback);
		assert_eq!(released.evidence.required_bytes, Some(fixed as u64));
		assert_eq!(released.evidence.preserved_bytes, Some(fixed as u64));
		assert_eq!(released.evidence.eligible_tokens, None);

		// Prologue mutation or sticky session loss during release is still caught.
		let mut altered_contract = full_request.clone();
		altered_contract.instructions =
			"contract and OTHER\nindex A\nskill A\nservice guidance".into();
		let mut altered_body = full_body.clone();
		altered_body[array][0]["content"] = json!(altered_contract.instructions);
		let bad_prologue = observe(
			&full_probe(Some(second.snapshot.clone()), false, Some(2)),
			&altered_contract,
			&altered_body,
		);
		assert!(bad_prologue.evidence.violation);
		assert_eq!(bad_prologue.evidence.cause, Cause::UnexpectedHead);

		let mut lost_session_body = full_body.clone();
		lost_session_body["session_id"] = json!("other-session");
		let bad_session = observe(
			&full_probe(Some(second.snapshot), false, Some(2)),
			&full_request,
			&lost_session_body,
		);
		assert_eq!(bad_session.evidence.cause, Cause::UnexpectedRouting);

		// Within post-release execution, appending is allowed and mutations still fail.
		full_body[array]
			.as_array_mut()
			.unwrap()
			.push(json!({"role": "assistant", "content": "post-release step"}));
		let post_append = observe(
			&full_probe(Some(released.snapshot.clone()), true, Some(2)),
			&full_request,
			&full_body,
		);
		assert!(!post_append.evidence.violation);
		assert_eq!(post_append.evidence.cause, Cause::NewInput);

		let mut bad_post_tools = full_body.clone();
		bad_post_tools["tools"][1]["name"] = json!("unexpected_tool");
		let bad_post_head = observe(
			&full_probe(Some(post_append.snapshot.clone()), false, Some(2)),
			&full_request,
			&bad_post_tools,
		);
		assert!(bad_post_head.evidence.violation);
		assert_eq!(bad_post_head.evidence.cause, Cause::UnexpectedHead);

		let mut bad_post_history = full_body.clone();
		bad_post_history[array][1]["content"] = json!("tampered full initial");
		let bad_post_hist = observe(
			&full_probe(Some(post_append.snapshot.clone()), false, Some(2)),
			&full_request,
			&bad_post_history,
		);
		assert!(bad_post_hist.evidence.violation);
		assert_eq!(bad_post_hist.evidence.cause, Cause::UnexpectedHistory);

		// Re-entering isolated reading from a normal Run is NOT a justified rewrite.
		let reentry = observe(
			&isolated_probe(Some(post_append.snapshot), false, Some(0)),
			&isolated_request,
			&isolated_body,
		);
		assert!(reentry.evidence.violation);
		assert_eq!(reentry.evidence.cause, Cause::UnexpectedHead);

		// Legacy snapshots without isolated_reading default to false and remain strict.
		let mut legacy = first.snapshot;
		legacy.isolated_reading = false;
		let legacy_check = observe(
			&full_probe(Some(legacy), false, Some(0)),
			&full_request,
			&full_body,
		);
		assert!(legacy_check.evidence.violation);
		assert_eq!(legacy_check.evidence.cause, Cause::UnexpectedHead);
	}

	#[test]
	fn ttl_markers_strip_cleanly_on_chat_and_responses_prefix_witnesses() {
		use aidash_domain::provider::cache::ResolvedCacheTtl;
		let make_chat = |ttl: Option<ResolvedCacheTtl>| {
			let mut req = ModelRequest {
				instructions: "system".into(),
				cache_breakpoints: true,
				cache_ttl: ttl,
				..Default::default()
			};
			let marker = match ttl {
				Some(ResolvedCacheTtl::OneHour) => json!({"type":"ephemeral","ttl":"1h"}),
				_ => json!({"type":"ephemeral"}),
			};
			let body = json!({
				"messages": [
					{"role":"system","content":[{"type":"text","text":"system","cache_control":marker}]},
					{"role":"user","content":[{"type":"text","text":"history","cache_control":marker}]},
					{"role":"user","content":"tail"}
				]
			});
			req.cache_scope = Some(aidash_domain::projection::CacheScope {
				tenant: "tenant-a".into(),
				key_version: 1,
			});
			observe(&probe("tenant-a", 1, None), &req, &body)
		};
		assert_eq!(
			make_chat(Some(ResolvedCacheTtl::FiveMinutes)).snapshot,
			make_chat(Some(ResolvedCacheTtl::OneHour)).snapshot
		);

		let make_responses = |ttl: Option<ResolvedCacheTtl>| {
			let mut req = ModelRequest {
				instructions: "system".into(),
				input_format: InputFormat::Responses,
				cache_breakpoints: true,
				cache_ttl: ttl,
				..Default::default()
			};
			let marker = match ttl {
				Some(ResolvedCacheTtl::OneHour) => json!({"mode":"explicit","ttl":"1h"}),
				_ => json!({"mode":"explicit"}),
			};
			let body = json!({
				"input": [
					{"role":"developer","content":[{"type":"input_text","text":"system","prompt_cache_breakpoint":marker}]},
					{"role":"user","content":[{"type":"input_text","text":"history","prompt_cache_breakpoint":marker}]},
					{"role":"user","content":[{"type":"input_text","text":"tail"}]}
				]
			});
			req.cache_scope = Some(aidash_domain::projection::CacheScope {
				tenant: "tenant-a".into(),
				key_version: 1,
			});
			observe(&probe("tenant-a", 1, None), &req, &body)
		};
		assert_eq!(
			make_responses(Some(ResolvedCacheTtl::FiveMinutes)).snapshot,
			make_responses(Some(ResolvedCacheTtl::OneHour)).snapshot
		);
	}
}
