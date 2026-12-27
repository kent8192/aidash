//! ADR 0245. A measurement is reusable only for an unchanged prefix.
use super::media_history::Selection;
use aidash_domain::{
	context::{
		Context,
		recovery::{InputAnchor, InputShape},
	},
	model::ModelConfig,
	provider::{ModelContext, ModelRequest, ModelResponse},
	registry::rules::digest,
};
use serde_json::json;

const MEDIA_WEIGHT: usize = 1024;

pub(super) struct Projection {
	pub shape: InputShape,
	pub trigger: usize,
	anchor: InputAnchor,
}

impl Projection {
	pub fn measure(
		request: &ModelRequest,
		context: &Context,
		model: &ModelConfig,
		selection: &Selection,
		human_through: Option<i64>,
	) -> Self {
		let ModelContext::Native(native) = &request.context else {
			unreachable!("Run requests use native history")
		};
		let content = digest(&json!([
			model.model_id,
			model.provider,
			model.wire_api,
			model.endpoint,
			model.provider_route,
			model.media_routes,
			model.provider_credential,
			model.plan_connection,
			model.reasoning_effort,
			model.reasoning_passback,
			request.response_format,
			request.input_format,
			request.instructions,
			request.tools,
			request.in_history_exposure,
			request.tool_choice_none,
			request.cache_scope,
			request.provider_tools,
			native.revision,
			native.attachments,
			native.run_message_summary
		]));
		// Local generation changes invalidate a measurement even if the provider
		// would receive the same content. They cannot justify a rejected retry.
		let head = digest(&json!([
			content,
			context.exposure.visible_generation(),
			context.compactions,
			context.independent_pages,
			context.reasoning_withheld_from_seq
		]));
		let media: Vec<_> = request
			.media_anchors
			.iter()
			.filter_map(|(key, range)| {
				request.content_parts[range.clone()]
					.iter()
					.any(|part| part.route_format().is_some())
					.then_some(*key)
			})
			.collect();
		let volatile = digest(&json!(native.volatile));
		let harness = digest(&json!(native.harness));
		let prefix = |n| digest(&json!(&native.history[..n]));
		let history = prefix(native.history.len());
		let text_bytes = request.projection_bytes();
		let weight = |bytes: usize, items: usize| {
			bytes
				.div_ceil(4)
				.saturating_add(items.saturating_mul(MEDIA_WEIGHT))
		};
		let previous = context.input_anchor.as_ref().filter(|old| {
			old.head == head
				&& old.entries <= native.history.len()
				&& old.history == prefix(old.entries)
				&& old.media.len() <= media.len()
				&& old.media.iter().all(|key| media.binary_search(key).is_ok())
				&& selection.omitted.is_empty()
		});
		let trigger = match previous {
			Some(old) => {
				// Count each newly replayed message once. No completion or reasoning
				// usage is added separately, including for provider-owned tool turns.
				let mut bytes = native.history[old.entries..]
					.iter()
					.map(|item| json!(item).to_string().len())
					.sum::<usize>();
				if old.volatile != volatile {
					bytes = bytes.saturating_add(native.volatile.len());
				}
				if old.harness != harness {
					bytes = bytes.saturating_add(native.harness.as_ref().map_or(0, String::len));
				}
				(old.tokens as usize).saturating_add(weight(bytes, media.len() - old.media.len()))
			}
			None => weight(text_bytes, media.len()),
		};
		let anchor = InputAnchor {
			tokens: 0,
			head,
			history,
			entries: native.history.len(),
			media: media.clone(),
			volatile,
			harness,
		};
		let shape = InputShape {
			projection: digest(&json!([
				content,
				anchor.history,
				anchor.volatile,
				anchor.harness
			])),
			text_bytes,
			compactions: context.compactions,
			media_bytes: request
				.content_parts
				.iter()
				.filter(|p| p.route_format().is_some())
				.map(|p| usize::try_from(p.payload_bytes()).unwrap_or(usize::MAX))
				.fold(0, usize::saturating_add),
			selected: selection.delivered.len(),
			older: media
				.iter()
				.filter(|key| !selection.pending.contains(key))
				.count(),
			media,
			human_through,
			loaded_capabilities: context.exposure.loaded.len(),
		};
		Self {
			shape,
			trigger,
			anchor,
		}
	}

	pub fn should_compact(&self, threshold: usize) -> bool {
		self.trigger > threshold
	}

	pub fn accepted(
		mut self,
		response: &ModelResponse,
		provider_tools: bool,
	) -> Option<InputAnchor> {
		if provider_tools
			|| !response.provider_activity.is_empty()
			|| !response.reported.server_tool_use.is_empty()
		{
			return None;
		}
		self.anchor.tokens = response.reported.input_tokens?;
		Some(self.anchor)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::{
		media::MediaKey, projection::native::NativeMessage, provider::ContentPart,
	};
	fn model() -> ModelConfig {
		serde_json::from_value(json!({"provider":"openai_compatible","model_id":"fixture","endpoint":"http://localhost/v1","context_window":128000,"modalities":["text","image"],"cost":{}})).unwrap()
	}
	fn append(request: &mut ModelRequest, text: &str) {
		let ModelContext::Native(native) = &mut request.context else {
			unreachable!()
		};
		native.history.push(NativeMessage::Assistant {
			text: Some(text.into()),
			tool_calls: vec![],
			reasoning: None,
		});
	}
	fn measure(request: &ModelRequest, context: &Context, model: &ModelConfig) -> Projection {
		Projection::measure(
			request,
			context,
			model,
			&Selection {
				pending: Default::default(),
				delivered: vec![],
				omitted: vec![],
			},
			None,
		)
	}
	fn add_image(request: &mut ModelRequest, seq: u64) {
		let pos = request.content_parts.len();
		request.content_parts.push(ContentPart::Image {
			media_type: "image/png".into(),
			bytes: vec![0; 100],
		});
		request
			.media_anchors
			.insert(MediaKey { seq, index: 0 }, pos..pos + 1);
	}
	#[test]
	fn anchor_charges_only_newly_replayed_items_and_media() {
		let mut request = ModelRequest::default();
		append(&mut request, &"earlier".repeat(1000));
		if let ModelContext::Native(native) = &mut request.context {
			native.harness = Some("fixed".repeat(1000));
		}
		add_image(&mut request, 1);
		let mut ctx = Context::default();
		let model = model();
		let mut response = ModelResponse::default();
		response.reported.input_tokens = Some(125000);
		response.reported.output_tokens = Some(12500);
		response.reported.reasoning_tokens = Some(10000);
		ctx.input_anchor = measure(&request, &ctx, &model).accepted(&response, false);
		assert_eq!(measure(&request, &ctx, &model).trigger, 125000);
		assert!(!measure(&request, &ctx, &model).should_compact(125000));
		assert!(measure(&request, &ctx, &model).should_compact(124999));
		if let ModelContext::Native(native) = &mut request.context {
			native.volatile = "data".into();
		}
		assert_eq!(measure(&request, &ctx, &model).trigger, 125001);
		append(&mut request, "new output");
		let replayed = measure(&request, &ctx, &model).trigger;
		assert!((125001..125100).contains(&replayed));
		add_image(&mut request, 2);
		assert_eq!(
			measure(&request, &ctx, &model).trigger,
			replayed + MEDIA_WEIGHT
		);
		request.media_anchors.remove(&MediaKey { seq: 1, index: 0 });
		assert_eq!(
			measure(&request, &ctx, &model).trigger,
			measure(&request, &Context::default(), &model).trigger
		);
	}
	#[test]
	fn head_rebase_redaction_compaction_and_route_changes_use_the_fallback() {
		let mut request = ModelRequest::default();
		append(&mut request, "before");
		let mut ctx = Context::default();
		let mut model = model();
		let mut response = ModelResponse::default();
		response.reported.input_tokens = Some(100000);
		assert!(
			measure(&request, &ctx, &model)
				.accepted(&response, true)
				.is_none()
		);
		ctx.input_anchor = measure(&request, &ctx, &model).accepted(&response, false);
		let fallback = |req: &ModelRequest, ctx: &Context, config: &ModelConfig| {
			assert_eq!(
				measure(req, ctx, config).trigger,
				req.projection_bytes().div_ceil(4)
			)
		};
		ctx.exposure.delivery = Some(aidash_domain::exposure::ExposureDelivery::InHistory);
		ctx.exposure.head_generation = 2;
		fallback(&request, &ctx, &model);
		ctx.exposure = Default::default();
		ctx.independent_pages.push((
			aidash_domain::media::MediaSourceRef::Reference {
				path: "file.pdf".into(),
			},
			1,
		));
		fallback(&request, &ctx, &model);
		ctx.independent_pages.clear();
		ctx.compactions += 1;
		fallback(&request, &ctx, &model);
		ctx.compactions = 0;
		model.wire_api = Some(aidash_domain::model::WireApi::Responses);
		fallback(&request, &ctx, &model);
		model.wire_api = None;
		model.endpoint.push_str("/other");
		fallback(&request, &ctx, &model);
		model.endpoint.truncate(model.endpoint.len() - 6);
		request.instructions.push_str("new head");
		fallback(&request, &ctx, &model);
		request.instructions.clear();
		if let ModelContext::Native(native) = &mut request.context {
			native.history.clear();
		}
		append(&mut request, "redacted");
		fallback(&request, &ctx, &model);
	}
}
