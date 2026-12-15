//! Inference inputs, outputs, media validation, and request budgets.
use crate::{Error, Result};
use base64::Engine;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub mod cache;
pub mod estimate;
pub mod reasoning;
pub mod responses;
pub mod usage;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToolSpec {
	pub name: String,
	pub description: String,
	pub parameters: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolCall {
	pub id: String,
	pub name: String,
	#[serde(deserialize_with = "crate::entities::required_json")]
	pub arguments: Value,
}

/// Marks a Tool Call whose arguments held a NUL (U+0000). PostgreSQL `jsonb`
/// cannot store NUL and a process cannot receive it, so the arguments are
/// replaced by `{marker: [offending paths]}` before the response is persisted.
/// The Application layer turns that marker into a correctable Rejected Call
/// (#1373), never a Task failure.
pub const NUL_ARGUMENTS_MARKER: &str = "__aidash_nul_arguments";

/// Replace every NUL (U+0000) in a JSON string value or object key with
/// U+FFFD and report whether one was found. Keys are rebuilt in place so the
/// result stays storable in `jsonb`.
pub fn strip_nul(value: &mut Value) -> bool {
	match value {
		Value::String(text) => strip_nul_text(text),
		Value::Array(items) => items
			.iter_mut()
			.fold(false, |found, item| strip_nul(item) | found),
		Value::Object(map) => {
			if map.keys().any(|key| key.contains('\0')) {
				let previous = std::mem::take(map);
				for (key, mut item) in previous {
					strip_nul(&mut item);
					map.insert(key.replace('\0', "\u{FFFD}"), item);
				}
				true
			} else {
				map.values_mut()
					.fold(false, |found, item| strip_nul(item) | found)
			}
		}
		_ => false,
	}
}

/// Replace NUL in a text field, reporting whether it held one.
pub fn strip_nul_text(text: &mut String) -> bool {
	if !text.contains('\0') {
		return false;
	}
	*text = text.replace('\0', "\u{FFFD}");
	true
}

/// Paths of every string in `value` that holds a NUL, for a correctable
/// tool-argument error. At most the first three are named.
pub fn nul_paths(value: &Value) -> Vec<String> {
	fn join(path: &str, key: &str) -> String {
		if path.is_empty() {
			key.into()
		} else {
			format!("{path}.{key}")
		}
	}
	fn walk(value: &Value, path: &str, found: &mut Vec<String>) {
		match value {
			Value::String(text) if text.contains('\0') => found.push(path.into()),
			Value::Array(items) => {
				for (index, item) in items.iter().enumerate() {
					walk(item, &format!("{path}[{index}]"), found);
				}
			}
			Value::Object(map) => {
				for (key, item) in map {
					let child = join(path, key);
					if key.contains('\0') {
						found.push(child.clone());
					}
					walk(item, &child, found);
				}
			}
			_ => {}
		}
	}
	let mut found = Vec::new();
	walk(value, "", &mut found);
	found.truncate(3);
	found
}

impl ToolCall {
	/// Quarantine a call whose arguments hold a NUL before the response is
	/// persisted. The marker value names the offending fields so the model can
	/// correct the call. Returns whether the call must be refused.
	pub fn quarantine_nul_arguments(&mut self) -> bool {
		let paths = nul_paths(&self.arguments);
		if paths.is_empty() {
			return false;
		}
		strip_nul(&mut self.arguments);
		if let Some(arguments) = self.arguments.as_object_mut() {
			arguments.insert(NUL_ARGUMENTS_MARKER.into(), json!(paths));
		} else {
			self.arguments = json!({NUL_ARGUMENTS_MARKER: paths});
		}
		true
	}

	/// Build a call from the argument text a provider returned (#1193). Blank
	/// text is a call without arguments, since some OpenAI-compatible providers
	/// send `""` for one. Text that is not a JSON object is kept behind
	/// [`UNPARSED_ARGUMENTS_MARKER`], so the Run answers the call as a Rejected
	/// Call instead of failing the model call.
	pub fn from_provider_text(id: String, name: String, text: &str) -> Self {
		let arguments = if text.trim().is_empty() {
			json!({})
		} else {
			match serde_json::from_str::<Value>(text) {
				Ok(arguments @ Value::Object(_)) => arguments,
				Ok(other) => unparsed(
					text,
					format!(
						"invalid arguments: expected a JSON object, got {}",
						json_kind(&other)
					),
				),
				Err(error) => unparsed(
					text,
					format!(
						"invalid arguments: not valid JSON ({error}); send the whole arguments object again"
					),
				),
			}
		};
		Self {
			id,
			name,
			arguments,
		}
	}

	/// The Rejected Call message of a call whose arguments were not a JSON
	/// object, if this is one.
	pub fn unparsed_arguments(&self) -> Option<&str> {
		unparsed_arguments(&self.arguments)
	}

	/// The arguments a model request carries for this call. A call whose
	/// arguments did not parse is sent back as `{}`: some providers reject a
	/// history whose arguments are not JSON, and its text is for people only.
	pub fn model_arguments(&self) -> std::borrow::Cow<'_, Value> {
		if self.unparsed_arguments().is_some() {
			std::borrow::Cow::Owned(json!({}))
		} else {
			std::borrow::Cow::Borrowed(&self.arguments)
		}
	}
}

/// Marks a Tool Call whose argument text was not a JSON object (#1193). The
/// value holds the model-facing error and the text as received, which people
/// can read in the call's record and which is never sent back to a model.
pub const UNPARSED_ARGUMENTS_MARKER: &str = "__aidash_unparsed_arguments";

/// The Rejected Call message held by arguments that did not parse, if these
/// are such arguments.
pub fn unparsed_arguments(arguments: &Value) -> Option<&str> {
	arguments
		.get(UNPARSED_ARGUMENTS_MARKER)?
		.get("error")?
		.as_str()
}

fn unparsed(text: &str, error: String) -> Value {
	// The text is stored in `jsonb`, which cannot hold NUL; replacing it here
	// also keeps the NUL quarantine from claiming the call.
	let mut text = text.to_owned();
	strip_nul_text(&mut text);
	json!({UNPARSED_ARGUMENTS_MARKER: {"error": error, "text": text}})
}

fn json_kind(value: &Value) -> &'static str {
	match value {
		Value::Null => "null",
		Value::Bool(_) => "boolean",
		Value::Number(_) => "number",
		Value::String(_) => "string",
		Value::Array(_) => "array",
		Value::Object(_) => "object",
	}
}

/// The provider's model-visible request format, independent of Projection Version.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InputFormat {
	#[default]
	Chat,
	Responses,
}

impl InputFormat {
	pub fn is_chat(&self) -> bool {
		*self == Self::Chat
	}

	/// Plan Connections and OpenRouter routes that declare the Responses API
	/// use its request framing for accounting (ADR 0083, ADR 0103).
	pub fn for_model(model: &crate::model::ModelConfig) -> Self {
		let responses = model.uses_plan_connection()
			|| model.wire_api == Some(crate::model::WireApi::Responses);
		if responses {
			Self::Responses
		} else {
			Self::Chat
		}
	}
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ModelRequest {
	/// Default omission preserves existing request identities. A Responses
	/// request binds its format into admission and cache identity.
	#[serde(default, skip_serializing_if = "InputFormat::is_chat")]
	pub input_format: InputFormat,
	pub instructions: String,
	pub context: ModelContext,
	pub tools: Vec<ToolSpec>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub provider_tools: Vec<crate::tool::provider_tools::PinnedTool>,
	pub max_output_tokens: u32,
	/// Structured-output schema for non-tool requests such as the Summary
	/// Stage. Absent for ordinary inference, whose body stays unchanged.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub response_format: Option<Value>,
	/// Resolved, authorized input for this inference. History holds only references.
	/// The bytes are resolved again under current authority on the next request.
	#[serde(skip)]
	pub content_parts: Vec<ContentPart>,
	/// The positions in content_parts that belong to each projected history item.
	#[serde(skip)]
	pub media_anchors: std::collections::BTreeMap<crate::media::MediaKey, std::ops::Range<usize>>,
	/// Present on Run step requests. The transport derives the Tenant Cache Salt.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub cache_scope: Option<crate::projection::CacheScope>,
	/// Mark the end of `system` and the Stable Prefix (ADR 0019).
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub cache_breakpoints: bool,
	/// The model may not call a tool this turn, though `tools` stays as the
	/// Request Head has it: the wire says `tool_choice: "none"`. An in-history
	/// Run sets it for media intake instead of clearing the tools (ADR 0188).
	/// Omitted when false, so other requests keep their bytes and digests.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub tool_choice_none: bool,
	/// The Run delivers Load/Unload as Exposure Entries (ADR 0188). The wire
	/// then keeps the Request Head fixed: no top-level tools on a Responses
	/// route, a fixed `capability_call` dispatcher on a Chat route. Set by the
	/// Harness from the Run's delivery mode; omitted when false, so other
	/// requests keep their bytes and digests.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub in_history_exposure: bool,
	/// The Run this request belongs to. With a Cache Scope, the transport
	/// adapter derives an opaque sticky-routing id from it (ADR 0115). Never
	/// serialized, so the request metadata and inference digest keep their bytes.
	#[serde(skip)]
	pub routing_run: Option<uuid::Uuid>,
	/// Set for Agents that opted into a Context Policy, whose recovery alone
	/// may reduce context: OpenRouter then receives `transforms: []`. Prune-only
	/// requests keep the provider default; omitted when false, so their
	/// request metadata and inference digests keep their bytes.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub disable_provider_transforms: bool,
	/// The Run step's Estimate Snapshot (ADR 0017). Requests built outside a
	/// Run step keep the conservative byte estimate. Never serialized, so the
	/// request metadata and inference digest keep their bytes.
	#[serde(skip)]
	pub estimate: estimate::EstimateSnapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SamplingContext {
	pub sampling_messages: Vec<crate::agent_plugin::interaction::SamplingMessage>,
}

/// Model-visible context in the shape fixed by the Run's Projection Version.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ModelContext {
	/// Native: attachments, model-native Model Turns and a volatile message.
	Native(crate::projection::native::NativeContext),
	/// Sampling has server messages only and never includes the Run context.
	Sampling(SamplingContext),
}

impl Default for ModelContext {
	fn default() -> Self {
		Self::native_data(&Value::Null)
	}
}

impl From<Value> for ModelContext {
	fn from(value: Value) -> Self {
		Self::native_data(&value)
	}
}

impl ModelContext {
	/// Data of a standalone Native request, carried in its user message.
	pub fn native_data(data: &Value) -> Self {
		let mut data = data.clone();
		data.sort_all_objects();
		Self::Native(crate::projection::native::NativeContext {
			revision: Default::default(),
			run_message_summary: None,
			standalone: true,
			attachments: Vec::new(),
			history: Vec::new(),
			volatile: data.to_string(),
			harness: None,
		})
	}

	pub fn is_standalone(&self) -> bool {
		matches!(
			self,
			Self::Sampling(_)
				| Self::Native(crate::projection::native::NativeContext {
					standalone: true,
					..
				})
		)
	}

	/// Version recorded for Native inference accounting.
	pub fn projection_version(&self) -> crate::projection::ProjectionVersion {
		match self {
			Self::Native(native) => native.revision,
			Self::Sampling(_) => crate::projection::ProjectionVersion::Native,
		}
	}

	/// Whether this context may carry cache breakpoints (ADR 0019).
	fn caches(&self) -> bool {
		!self.is_standalone()
	}
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelResponse {
	/// Observable provider-owned activity, never Research evidence or citations.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub provider_activity: Vec<Value>,
	pub text: String,
	pub tool_calls: Vec<ToolCall>,
	/// The provider's reasoning, exactly as received (#942). Kept in the
	/// pending state so a resumed step records it with its Model Turn; omitted
	/// when absent, so responses without reasoning keep their JSON shape.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub reasoning: Option<reasoning::Reasoning>,
	pub input_tokens: u64,
	pub output_tokens: u64,
	pub usage_complete: bool,
	/// Provider-reported usage for this attempt's Usage Record. It is not part
	/// of the persisted pending state, which older binaries must still read.
	#[serde(skip)]
	pub reported: usage::ReportedUsage,
}

impl ModelResponse {
	/// Make this response storable in PostgreSQL `jsonb` before any write. NUL
	/// in provider text, activity or reasoning becomes U+FFFD, as Inference
	/// Progress already does. A Tool Call whose arguments held a NUL is
	/// quarantined behind [`NUL_ARGUMENTS_MARKER`] so the Application layer
	/// answers it as a Rejected Call instead of failing the Task (#1373).
	/// Returns the number of quarantined calls.
	pub fn sanitize_for_storage(&mut self) -> usize {
		strip_nul_text(&mut self.text);
		for activity in &mut self.provider_activity {
			strip_nul(activity);
		}
		if let Some(reasoning) = &mut self.reasoning {
			match reasoning {
				reasoning::Reasoning::ChatText { text, .. } => {
					strip_nul_text(text);
				}
				reasoning::Reasoning::ChatDetails { details } => {
					for detail in details {
						strip_nul(detail);
					}
				}
				reasoning::Reasoning::Responses { items } => {
					for item in items {
						strip_nul(item);
					}
				}
			}
		}
		let mut quarantined = 0;
		for call in &mut self.tool_calls {
			strip_nul_text(&mut call.id);
			strip_nul_text(&mut call.name);
			quarantined += usize::from(call.quarantine_nul_arguments());
		}
		quarantined
	}
}

#[derive(Debug, Clone)]
pub enum ContentPart {
	Text(String),
	Image {
		media_type: String,
		bytes: Vec<u8>,
	},
	/// An image encoded as it was read (see [`EncodedImageBuilder`]), so the
	/// request holds its base64 text and not the bytes beside it. Its size and
	/// digest are those of the decoded bytes.
	EncodedImage {
		media_type: String,
		base64: String,
		size: usize,
		sha256: String,
	},
	Audio {
		format: String,
		bytes: Vec<u8>,
	},
}

/// Builds a [`ContentPart::EncodedImage`] from an image read in parts: each
/// part goes into the base64 text, the digest and the size as it arrives,
/// and the file signature is checked once its first bytes are in (#1168).
///
/// The request body still carries the whole image. No size of its own bounds
/// it: the provider that refuses it says so as `provider_input_too_large`
/// (#1168 decision 12, ADR 0146).
pub struct EncodedImageBuilder {
	media_type: String,
	encoder: base64::write::EncoderStringWriter<'static, base64::engine::GeneralPurpose, String>,
	digest: sha2::Sha256,
	size: usize,
	/// The first bytes, until the signature can be checked.
	head: Vec<u8>,
	checked: bool,
}

/// Bytes `validate_image` needs to tell every supported signature apart.
const IMAGE_SIGNATURE_BYTES: usize = 12;

impl EncodedImageBuilder {
	pub fn new(media_type: &str) -> Result<Self> {
		use sha2::Digest as _;
		if ContentPart::modality_for_media_type(media_type)? != "image" {
			return Err(Error::Invalid(format!(
				"unsupported model image type: {media_type}"
			)));
		}
		Ok(Self {
			media_type: media_type.into(),
			encoder: base64::write::EncoderStringWriter::new(
				&base64::engine::general_purpose::STANDARD,
			),
			digest: sha2::Sha256::new(),
			size: 0,
			head: Vec::new(),
			checked: false,
		})
	}

	pub fn push(&mut self, chunk: &[u8]) -> Result<()> {
		use sha2::Digest as _;
		use std::io::Write as _;
		if !self.checked {
			let wanted = IMAGE_SIGNATURE_BYTES.saturating_sub(self.head.len());
			self.head
				.extend_from_slice(&chunk[..wanted.min(chunk.len())]);
			if self.head.len() >= IMAGE_SIGNATURE_BYTES {
				validate_image(&self.media_type, &self.head)?;
				self.checked = true;
				self.head = Vec::new();
			}
		}
		self.digest.update(chunk);
		self.size = self.size.saturating_add(chunk.len());
		self.encoder
			.write_all(chunk)
			.map_err(|error| Error::Invalid(format!("image encoding failed: {error}")))
	}

	pub fn finish(self) -> Result<ContentPart> {
		use sha2::Digest as _;
		if !self.checked {
			// A file shorter than the longest signature.
			validate_image(&self.media_type, &self.head)?;
		}
		Ok(ContentPart::EncodedImage {
			media_type: self.media_type,
			base64: self.encoder.into_inner(),
			size: self.size,
			sha256: format!("{:x}", self.digest.finalize()),
		})
	}
}

impl ContentPart {
	pub fn format_for_media_type(media_type: &str) -> Result<&'static str> {
		match media_type {
			"image/png" => Ok("image/png"),
			"image/jpeg" => Ok("image/jpeg"),
			"image/gif" => Ok("image/gif"),
			"image/webp" => Ok("image/webp"),
			"audio/wav" | "audio/x-wav" => Ok("wav"),
			"audio/mpeg" => Ok("mp3"),
			"audio/mp4" | "audio/x-m4a" => Ok("m4a"),
			"audio/aac" => Ok("aac"),
			"audio/ogg" => Ok("ogg"),
			"audio/webm" => Ok("webm"),
			"audio/flac" | "audio/x-flac" => Ok("flac"),
			_ => Err(Error::Invalid(format!(
				"unsupported model media type: {media_type}"
			))),
		}
	}

	pub fn modality_for_media_type(media_type: &str) -> Result<&'static str> {
		match media_type {
			"image/png" | "image/jpeg" | "image/gif" | "image/webp" => Ok("image"),
			"audio/wav" | "audio/x-wav" | "audio/mpeg" | "audio/mp4" | "audio/x-m4a"
			| "audio/aac" | "audio/ogg" | "audio/webm" | "audio/flac" | "audio/x-flac" => Ok("audio"),
			_ => Err(Error::Invalid(format!(
				"unsupported model media type: {media_type}"
			))),
		}
	}

	pub fn from_media(media_type: &str, bytes: Vec<u8>) -> Result<Self> {
		let part = match Self::modality_for_media_type(media_type)? {
			"image" => Self::Image {
				media_type: media_type.into(),
				bytes,
			},
			_ => Self::Audio {
				format: Self::format_for_media_type(media_type)?.into(),
				bytes,
			},
		};
		part.validate()?;
		Ok(part)
	}

	pub fn memory_bytes(&self) -> usize {
		match self {
			Self::Text(_) => 0,
			Self::Image { bytes, .. } | Self::Audio { bytes, .. } => bytes.len(),
			Self::EncodedImage { base64, .. } => base64.len(),
		}
	}

	pub fn route_format(&self) -> Option<&str> {
		match self {
			Self::Text(_) => None,
			Self::Image { media_type, .. } | Self::EncodedImage { media_type, .. } => {
				Some(media_type)
			}
			Self::Audio { format, .. } => Some(format),
		}
	}

	pub fn is_image(&self) -> bool {
		matches!(self, Self::Image { .. } | Self::EncodedImage { .. })
	}

	fn openrouter(&self) -> Value {
		match self {
			Self::Text(text) => json!({"type":"text","text":text}),
			Self::Image { media_type, bytes } => {
				json!({"type":"image_url","image_url":{"url":format!("data:{media_type};base64,{}",base64::engine::general_purpose::STANDARD.encode(bytes))}})
			}
			Self::EncodedImage {
				media_type, base64, ..
			} => {
				json!({"type":"image_url","image_url":{"url":format!("data:{media_type};base64,{base64}")}})
			}
			Self::Audio { format, bytes } => {
				json!({"type":"input_audio","input_audio":{"data":base64::engine::general_purpose::STANDARD.encode(bytes),"format":format}})
			}
		}
	}

	/// Transport framing of this part with any encoded media payload left
	/// empty, so estimates keep the array shape without counting base64 bytes.
	fn estimate_frame(&self) -> Value {
		match self {
			Self::Text(_) => self.openrouter(),
			Self::Image { media_type, .. } | Self::EncodedImage { media_type, .. } => {
				json!({"type":"image_url","image_url":{"url":format!("data:{media_type};base64,")}})
			}
			Self::Audio { format, .. } => {
				json!({"type":"input_audio","input_audio":{"data":"","format":format}})
			}
		}
	}

	fn validate(&self) -> Result<()> {
		match self {
			Self::Text(_) => Ok(()),
			Self::Image { media_type, bytes } => validate_image(media_type, bytes),
			// Its signature was checked as it was read.
			Self::EncodedImage { .. } => Ok(()),
			Self::Audio { format, bytes } => {
				let valid = match format.as_str() {
					"wav" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE"),
					"mp3" => {
						bytes.starts_with(b"ID3")
							|| bytes.get(..4).is_some_and(|header| {
								header[0] == 0xff
							&& header[1] & 0xe0 == 0xe0 // 11-bit sync word
							&& (header[1] >> 3) & 0x03 != 0x01 // reserved version
							&& (header[1] >> 1) & 0x03 == 0x01 // Layer III
							&& header[2] >> 4 != 0x0f // reserved bitrate
							&& (header[2] >> 2) & 0x03 != 0x03 // reserved sample rate
							})
					}
					"m4a" => bytes.get(4..8) == Some(b"ftyp"),
					"aac" => bytes
						.get(..2)
						.is_some_and(|header| header[0] == 0xff && header[1] & 0xf6 == 0xf0),
					"ogg" => bytes.starts_with(b"OggS"),
					"webm" => bytes.starts_with(b"\x1a\x45\xdf\xa3"),
					"flac" => bytes.starts_with(b"fLaC"),
					_ => false,
				};
				if !valid {
					return Err(Error::Invalid(
						"audio format does not match a supported file signature".into(),
					));
				}
				Ok(())
			}
		}
	}
}

/// Validate a declared image MIME type against the supported file signatures.
pub fn validate_image(media_type: &str, bytes: &[u8]) -> Result<()> {
	let valid = match media_type {
		"image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
		"image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
		"image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
		"image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
		_ => false,
	};
	if valid {
		Ok(())
	} else {
		Err(Error::Invalid(
			"image MIME does not match a supported file signature".into(),
		))
	}
}

/// Recognize only the same image signatures accepted for model inputs.
pub fn detect_image(bytes: &[u8]) -> Option<&'static str> {
	["image/png", "image/jpeg", "image/gif", "image/webp"]
		.into_iter()
		.find(|media_type| validate_image(media_type, bytes).is_ok())
}

/// Prefer recognized raster image signatures, then use the file extension
/// for generated documents, assets, video and audio.
pub fn generated_file_media_type(path: &str, prefix: &[u8]) -> Option<&'static str> {
	detect_image(prefix).or_else(|| {
		let name = path.rsplit('/').next()?;
		let (stem, extension) = name.rsplit_once('.')?;
		if stem.is_empty() {
			return None;
		}
		match extension.to_ascii_lowercase().as_str() {
			"html" | "htm" => Some("text/html"),
			"xhtml" => Some("application/xhtml+xml"),
			"svg" => Some("image/svg+xml"),
			"css" => Some("text/css"),
			"js" | "mjs" => Some("text/javascript"),
			"json" => Some("application/json"),
			"md" | "markdown" => Some("text/markdown"),
			"csv" => Some("text/csv"),
			"pdf" => Some("application/pdf"),
			"mp4" | "m4v" => Some("video/mp4"),
			"webm" => Some("video/webm"),
			"ogv" => Some("video/ogg"),
			"mov" => Some("video/quicktime"),
			"wav" => Some("audio/wav"),
			"mp3" => Some("audio/mpeg"),
			"m4a" => Some("audio/mp4"),
			"aac" => Some("audio/aac"),
			"ogg" | "oga" | "opus" => Some("audio/ogg"),
			"flac" => Some("audio/flac"),
			_ => None,
		}
	})
}

/// Conservative provider-side image token estimate shared by inference and embeddings.
pub fn image_token_allowance(byte_len: usize) -> Option<usize> {
	4096usize.checked_add(byte_len.div_ceil(256))
}

/// A five-minute provider cache breakpoint, the provider default (ADR 0019).
pub fn cache_control() -> Value {
	json!({"type":"ephemeral"})
}

impl ModelRequest {
	fn media_tokens(parts: &[ContentPart]) -> usize {
		parts.iter().fold(0_usize, |total, part| {
			total.saturating_add(match part {
				ContentPart::Text(_) => 0,
				ContentPart::Image { bytes, .. } => {
					image_token_allowance(bytes.len()).unwrap_or(usize::MAX)
				}
				ContentPart::EncodedImage { size, .. } => {
					image_token_allowance(*size).unwrap_or(usize::MAX)
				}
				ContentPart::Audio { bytes, .. } => {
					1024_usize.saturating_add(bytes.len().div_ceil(16))
				}
			})
		})
	}

	/// Space added to a media-free Native request by these parts,
	/// including text labels, media part framing, and the conservative
	/// provider-side media token allowance.
	pub fn content_parts_reservation(
		parts: &[ContentPart],
		input_format: InputFormat,
	) -> Result<usize> {
		if parts.is_empty() {
			return Ok(0);
		}
		if input_format == InputFormat::Responses {
			let request = Self {
				input_format,
				context: ModelContext::Native(crate::projection::native::native_context(
					&crate::context::Context::default(),
					&Value::Null,
				)),
				..Self::default()
			};
			let before = request.estimate_body(&[])?;
			let after = request.estimate_body(parts)?;
			return Ok(after
				.to_string()
				.len()
				.saturating_sub(before.to_string().len())
				.saturating_add(Self::media_tokens(parts)));
		}
		let mut reserved = 64_usize.saturating_add(Self::media_tokens(parts));
		// Array/text framing replaces a plain context string; media parts keep
		// their framing but not their encoded payload bytes. Native sends text
		// labels inside a data envelope, escaped once more.
		for part in parts {
			let frame = crate::projection::native::media_part(part.estimate_frame());
			reserved = reserved.saturating_add(frame.to_string().len().saturating_add(1));
		}
		Ok(reserved)
	}

	/// Canonical Chat payload, shared by Chat transport and accounting.
	/// Responses accounting measures [`responses::estimate_input_body`], which
	/// covers both Responses transports.
	/// Context is encoded as message text, including its JSON escaping. A salted
	/// request's Tenant Cache Salt is prepended by the transport adapter only.
	pub fn input_body(&self) -> Value {
		let mut body = self.body(
			self.content_parts.iter().map(ContentPart::openrouter),
			self.cache_breakpoints,
			false,
		);
		for message in body["messages"].as_array_mut().into_iter().flatten() {
			if let Some(object) = message.as_object_mut() {
				object.remove("_provider_activity");
				object.remove(crate::projection::native::EXPOSURE_KEY);
				// Responses reasoning items never go to a Chat route.
				object.remove(reasoning::RESPONSES_ITEMS_KEY);
			}
		}
		body["messages"]
			.as_array_mut()
			.expect("messages")
			.retain(|message| {
				message["content"] != Value::Null || message.get("tool_calls").is_some()
			});
		body
	}

	fn estimate_body(&self, parts: &[ContentPart]) -> Result<Value> {
		let mut body = match self.input_format {
			InputFormat::Chat => {
				let mut body =
					self.body(parts.iter().map(ContentPart::estimate_frame), true, false);
				for message in body["messages"].as_array_mut().into_iter().flatten() {
					if let Some(object) = message.as_object_mut() {
						object.remove(crate::projection::native::EXPOSURE_KEY);
					}
				}
				body
			}
			InputFormat::Responses => {
				responses::estimate_input_body(self, parts.iter().map(ContentPart::estimate_frame))?
			}
		};
		// The durable id is resolved only at send time; reserve its maximum wire size now.
		for tool in body
			.get_mut("tools")
			.and_then(Value::as_array_mut)
			.into_iter()
			.flatten()
		{
			if tool["type"] == "openrouter:shell"
				&& tool["parameters"]["environment"]
					.get("container_id")
					.is_none()
			{
				tool["parameters"]["environment"]["container_id"] = json!("x".repeat(40));
			}
		}
		Ok(body)
	}

	fn body(
		&self,
		parts: impl Iterator<Item = Value>,
		breakpoints: bool,
		inline_tool_media: bool,
	) -> Value {
		let breakpoints = breakpoints && self.context.caches();
		let system = if breakpoints {
			json!([{"type":"text","text":self.instructions,"cache_control":cache_control()}])
		} else {
			json!(self.instructions)
		};
		let mut messages = vec![json!({"role":"system","content":system})];
		match &self.context {
			ModelContext::Native(native) => {
				messages.extend(native.chat_messages(
					parts,
					&self.media_anchors,
					breakpoints,
					inline_tool_media,
				));
			}
			ModelContext::Sampling(sample) => {
				messages.extend(
					sample
						.sampling_messages
						.iter()
						.map(|message| json!({"role":message.role,"content":message.text})),
				);
			}
		}
		let mut body = json!({ "messages": messages });
		// A Chat route cannot add a definition mid-conversation, so an in-history
		// Run always sends the dispatcher beside its head tools (ADR 0188).
		let dispatcher = self
			.in_history_exposure
			.then(crate::exposure::capability_call_spec);
		if !self.tools.is_empty() || dispatcher.is_some() {
			body["tools"] = Value::Array(self.tools.iter().chain(dispatcher.as_ref()).map(|t| json!({"type":"function","function":{"name":t.name,"description":t.description,"parameters":t.parameters}})).collect());
		}
		if self.tool_choice_none && body.get("tools").is_some() {
			body["tool_choice"] = json!("none");
		}
		if let Some(format) = &self.response_format {
			body["response_format"] = format.clone();
		}
		crate::tool::provider_tools::append(&mut body, &self.provider_tools);
		body
	}

	/// The Request Estimate under this request's Estimate Snapshot. It is
	/// never above the byte estimate and never the provider's own count.
	/// Completion tokens and framing are reserved in the same unit at every gate.
	pub fn estimated_total_tokens(&self) -> usize {
		self.estimate.tokens(&self.byte_estimate())
	}

	pub fn estimated_total_tokens_with_parts(&self, parts: &[ContentPart]) -> usize {
		self.estimate.tokens(&self.byte_estimate_with_parts(parts))
	}

	/// The labeled Request Estimate recorded with the Inference Attempt.
	pub fn request_estimate(&self) -> usage::RequestEstimate {
		self.estimate.request_estimate(&self.byte_estimate())
	}

	/// Measure this same request with a separate, frozen snapshot without
	/// changing execution estimates, prompts, fitting or compaction decisions.
	pub fn request_estimate_with_snapshot(
		&self,
		snapshot: &estimate::EstimateSnapshot,
	) -> Option<usage::RequestEstimate> {
		snapshot.usable().then(|| {
			snapshot
				.request_estimate(&self.byte_estimate_for_snapshot(&self.content_parts, snapshot))
		})
	}

	/// Conservative UTF-8 byte estimate, split by unit.
	pub fn byte_estimate(&self) -> estimate::ByteEstimate {
		self.byte_estimate_with_parts(&self.content_parts)
	}

	pub fn byte_estimate_with_parts(&self, parts: &[ContentPart]) -> estimate::ByteEstimate {
		self.byte_estimate_for_snapshot(parts, &self.estimate)
	}

	fn byte_estimate_for_snapshot(
		&self,
		parts: &[ContentPart],
		snapshot: &estimate::EstimateSnapshot,
	) -> estimate::ByteEstimate {
		// Infallible fitting rejects malformed input even under calibration.
		// Admission and validation return the original serialization error.
		self.checked_byte_estimate(parts, snapshot)
			.unwrap_or(estimate::ByteEstimate {
				media: usize::MAX,
				..Default::default()
			})
	}

	fn checked_byte_estimate(
		&self,
		parts: &[ContentPart],
		snapshot: &estimate::EstimateSnapshot,
	) -> Result<estimate::ByteEstimate> {
		// Base64 is a transport encoding, not text for the model tokenizer.
		// Keep the transmitted array framing, excluding only encoded media
		// payload bytes, and reserve a bounded media estimate.
		// Chat estimates always count cache breakpoint framing, so whether a
		// step carries breakpoints never changes a fitting decision (ADR 0019).
		let body = self.estimate_body(parts)?;
		let salt = if self.cache_scope.is_some() {
			crate::projection::CACHE_SALT_LINE_RESERVE
		} else {
			0
		};
		// A tokenized snapshot counts the same body, so the count covers
		// exactly the text the byte basis measures (ADR 0017).
		let tokenized = snapshot
			.encoding()
			.and_then(|encoding| encoding.count_body(&body))
			.map(|tokens| tokens.saturating_add(salt));
		Ok(estimate::ByteEstimate {
			basis: body.to_string().len().saturating_add(salt),
			media: Self::media_tokens(parts),
			output: self.max_output_tokens as usize,
			framing: estimate::FRAMING_RESERVE,
			tokenized,
		})
	}

	pub fn validate(&self) -> Result<()> {
		let mut seen = std::collections::BTreeSet::new();
		for tool in &self.provider_tools {
			tool.validate()?;
			if !seen.insert(&tool.tool_type) {
				return Err(Error::Invalid("duplicate Provider tool".into()));
			}
		}
		if self.input_format == InputFormat::Responses {
			self.estimate_body(&self.content_parts)?;
		}
		if self.cache_breakpoints && !self.context.caches() {
			return Err(Error::Invalid(
				"cache breakpoints require a Run step request".into(),
			));
		}
		if let ModelContext::Native(native) = &self.context {
			crate::projection::native::check_model_turns(&native.history)?;
		}
		// Run admission enforces the model's declared limits and the worker budget.
		for part in &self.content_parts {
			part.validate()?;
		}
		Ok(())
	}
}

impl ModelRequest {
	pub fn ensure_fits(&self, window: usize) -> Result<()> {
		self.ensure_fits_with_parts(window, &self.content_parts)
	}
	/// Fit the provider's maximum output to the space left after the estimated input.
	/// Sampling also supplies the MCP server's requested maximum.
	pub fn fit_output(&mut self, window: usize, cap: usize) -> Result<usize> {
		self.max_output_tokens = 0;
		// Surface an oversized or malformed input with the estimator's own error.
		self.ensure_fits(window)?;
		let room = window.saturating_sub(self.estimated_total_tokens());
		let output = cap.min(room).min(u32::MAX as usize);
		if output == 0 {
			return Err(Error::Invalid(
				"model input leaves no room for a response in the context window".into(),
			));
		}
		self.max_output_tokens = output as u32;
		self.ensure_fits(window)?;
		Ok(output)
	}
	pub fn ensure_fits_with_parts(&self, window: usize, parts: &[ContentPart]) -> Result<()> {
		let bytes = self.checked_byte_estimate(parts, &self.estimate)?;
		Self::check_estimate(window, self.max_output_tokens, self.estimate.tokens(&bytes))
	}
	fn check_estimate(window: usize, max_output_tokens: u32, estimated: usize) -> Result<()> {
		if estimated > window {
			return Err(Error::Invalid(format!(
				"model request exceeds context window: estimated total {estimated}, window {window}, output reserve {}, framing reserve {}",
				max_output_tokens,
				estimate::FRAMING_RESERVE
			)));
		}
		Ok(())
	}
}

impl ModelRequest {
	/// Identity of the fixed head of a salted request's Stable Prefix: its
	/// Projection Version, Tenant, Cache Salt Key version, `system` and tool
	/// definitions. It changes exactly when a provider can no longer reuse a
	/// cached prefix from its start, such as a Load or Unload, a resident
	/// Skill body or new instructions (ADR 0016). The Tenant is part of the
	/// digested input because each Tenant's salt starts its own prefix. The
	/// identity holds neither the salt, the Tenant nor any prompt text.
	/// `None` for an unsalted request.
	pub fn cache_identity(&self) -> Option<String> {
		let scope = self.cache_scope.as_ref()?;
		let mut identity = json!({
			"projection_version": self.context.projection_version(),
			"tenant": scope.tenant,
			"key_version": scope.key_version,
			"instructions": self.instructions,
			"tools": self.tools,
		});
		if !self.provider_tools.is_empty() {
			identity["provider_tools"] = json!(self.provider_tools);
		}
		if !self.input_format.is_chat() {
			identity["input_format"] = json!(self.input_format);
		}
		// The head of an in-history Run is laid out differently on the wire.
		if self.in_history_exposure {
			identity["in_history_exposure"] = json!(true);
		}
		Some(crate::registry::rules::digest(&identity))
	}

	/// Canonical model-visible input before transport-specific controls.
	pub fn model_input_body(&self) -> Result<Value> {
		match self.input_format {
			InputFormat::Chat => Ok(self.input_body()),
			InputFormat::Responses => responses::encoded_input_body(self),
		}
	}

	/// Bind the exact request metadata and ordered media hashes without persisting media bytes.
	pub fn inference_digest(&self) -> String {
		use sha2::{Digest, Sha256};
		let media = self
			.content_parts
			.iter()
			.map(|part| match part {
				ContentPart::Text(text) => {
					json!({"text":format!("{:x}",Sha256::digest(text.as_bytes()))})
				}
				ContentPart::Image { media_type, bytes } => {
					json!({"media_type":media_type,"digest":format!("{:x}",Sha256::digest(bytes))})
				}
				// The same digest the bytes would have, so a cached request
				// keys alike either way.
				ContentPart::EncodedImage {
					media_type, sha256, ..
				} => json!({"media_type":media_type,"digest":sha256}),
				ContentPart::Audio { format, bytes } => {
					json!({"format":format,"digest":format!("{:x}",Sha256::digest(bytes))})
				}
			})
			.collect::<Vec<_>>();
		let mut identity = json!({"request":self,"media":media});
		if !self.media_anchors.is_empty() {
			identity["media_anchors"] = json!(self.media_anchors.iter().collect::<Vec<_>>());
		}
		crate::registry::rules::digest(&identity)
	}
}

pub mod progress;

#[cfg(test)]
mod admission_tests;
#[cfg(test)]
mod cache_breakpoint_tests;
#[cfg(test)]
mod encoded_image_tests;
#[cfg(test)]
mod fit_output_tests;
#[cfg(test)]
mod in_history_tests;
#[cfg(test)]
mod nul_tests;
#[cfg(test)]
mod unparsed_arguments_tests;
