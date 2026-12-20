use std::collections::BTreeSet;

use aidash_application::{
	Error, Result,
	execution::media,
	ports::cache::MediaOmissions,
	ports::execution::{ExecutionAuthority, MediaRequest},
};
use aidash_domain::{
	context::{Context, ContextEvent},
	media::{
		MediaKey, MediaOmission, MediaReference, MediaReplay, ModelMedia, PageImageSelection,
		eviction_start,
	},
	model::ModelConfig,
	provider::{ContentPart, ModelRequest},
};

use super::ResolvedMedia;

pub(super) fn reference(selection: ModelMedia, parts: &[ContentPart]) -> MediaReference {
	let name = match &selection {
		ModelMedia::PageImage(page) => format!("Page {} of {}", page.page, page.source_path),
		_ => parts
			.iter()
			.rev()
			.find_map(|part| {
				let ContentPart::Text(label) = part else {
					return None;
				};
				Some(
					label
						.split_once(": ")
						.map_or(label.as_str(), |(_, name)| name)
						.to_owned(),
				)
			})
			.unwrap_or_else(|| "Selected media".into()),
	};
	MediaReference {
		selection,
		name,
		audio: matches!(parts.last(), Some(ContentPart::Audio { .. })),
	}
}

pub(super) fn bind_new(
	context: &mut Context,
	selections: &[ModelMedia],
	media: &mut ResolvedMedia,
	request: &mut ModelRequest,
) -> BTreeSet<MediaKey> {
	let tool_anchors = context
		.history
		.iter()
		.enumerate()
		.rev()
		.filter(|(_, entry)| matches!(entry.event, ContextEvent::Tool { .. }))
		.filter_map(|(index, entry)| Some((index, entry.media().next()?)))
		.collect::<Vec<_>>();
	let mut pending = BTreeSet::new();
	// A reread produces a new anchor even when it selects the same immutable bytes.
	let keys = selections
		.iter()
		.rev()
		.map(|selection| {
			let (index, anchor) = tool_anchors.iter().find(|(_, anchor)| {
				!pending.contains(&anchor.key) && anchor.reference.selection.same_source(selection)
			})?;
			// A later read may have switched earlier audio to WAV. Keep the
			// admitted rendition in the projection at this particular read.
			if !media.defer_selected
				&& anchor.reference.selection != *selection
				&& let ContextEvent::Tool {
					media: Some(reference),
					..
				} = &mut context.history[*index].event
			{
				reference.selection.clone_from(selection);
			}
			pending.insert(anchor.key);
			Some(anchor.key)
		})
		.collect::<Vec<_>>();

	let mut parts = std::mem::take(&mut media.parts);
	let human_parts = parts.split_off(media.selected_part_count);
	if !parts.is_empty() {
		let mut parts = parts.into_iter().peekable();
		for key in keys.into_iter().rev() {
			let Some(label) = parts.next() else { break };
			let mut group = vec![label];
			if parts
				.peek()
				.is_some_and(|part| part.route_format().is_some())
			{
				group.extend(parts.next());
			}
			if group.len() == 1
				&& let Some((_, anchor)) = tool_anchors
					.iter()
					.find(|(_, anchor)| Some(anchor.key) == key)
			{
				group = vec![anchor.reference.omission(MediaOmission::Unavailable)];
			}
			place(request, key, group);
		}
		request.content_parts.extend(parts);
	}

	let message_anchors = context
		.history
		.iter()
		.filter(|entry| matches!(entry.event, ContextEvent::Evidence { .. }))
		.flat_map(|entry| entry.media())
		.collect::<Vec<_>>();
	let mut human_parts = human_parts.into_iter();
	for (_, reference) in &media.human_references {
		let key = message_anchors
			.iter()
			.find(|anchor| anchor.reference == *reference && !pending.contains(&anchor.key))
			.map(|anchor| anchor.key);
		if let Some(key) = key {
			pending.insert(key);
		}
		place(request, key, human_parts.by_ref().take(2));
	}
	request.content_parts.extend(human_parts);
	pending
}

fn place(
	request: &mut ModelRequest,
	key: Option<MediaKey>,
	parts: impl IntoIterator<Item = ContentPart>,
) {
	let start = request.content_parts.len();
	request.content_parts.extend(parts);
	if let Some(key) = key {
		request
			.media_anchors
			.insert(key, start..request.content_parts.len());
	}
}

pub(super) struct Replay {
	pub state: MediaReplay,
	pub omissions: MediaOmissions,
}

pub(super) async fn replay(
	context: &Context,
	guard: Option<&dyn ExecutionAuthority>,
	model: &ModelConfig,
	pending: &BTreeSet<MediaKey>,
	headroom: usize,
	request: &mut ModelRequest,
) -> Result<Replay> {
	let mut omissions = MediaOmissions::default();
	let mut replay = context.media_replay.clone();
	let mut residents = context
		.history
		.iter()
		.flat_map(|entry| entry.media_with_message_seq())
		.filter(|(anchor, _)| !pending.contains(&anchor.key) && replay.retains(anchor.key))
		.collect::<Vec<_>>();
	residents.sort_unstable_by_key(|(anchor, _)| std::cmp::Reverse(anchor.key));
	let mut limits = media::limits(model, headroom);
	let new = media::cost(request.input_format, &request.content_parts)?;
	limits.images = limits.images.saturating_sub(new.images);
	limits.bytes = limits.bytes.saturating_sub(new.bytes);
	// The pilot budget applies only to retained history. New selections
	// have already been admitted against the route and the full window.
	let mut image_history =
		context
			.cache_features()
			.images
			.map(|cap| aidash_domain::media::MediaLimits {
				tokens: model
					.context_window
					.saturating_sub(request.max_output_tokens as usize)
					.min(headroom) / 10,
				images: cap.count(),
				bytes: usize::MAX,
			});
	let mut resolved: Vec<(MediaKey, Vec<ContentPart>)> = Vec::new();
	for (index, (anchor, sequence)) in residents.iter().enumerate() {
		let reference = &anchor.reference;
		let unsupported = reference.audio && !request.input_format.is_chat()
			|| !model
				.modalities
				.iter()
				.any(|kind| kind == reference.modality());
		let parts = if unsupported {
			omissions.unsupported.push(anchor.key);
			vec![reference.omission(MediaOmission::Unsupported)]
		} else {
			let admitted = request
				.content_parts
				.iter()
				.chain(resolved.iter().flat_map(|(_, parts)| parts))
				.filter_map(ContentPart::route_format)
				.collect::<Vec<_>>();
			let resolution = async {
				let guard = guard.ok_or(Error::Forbidden(
					aidash_domain::settlement::ForbiddenReason::Unspecified,
				))?;
				let parts = guard
					.model_media(MediaRequest::Replay(&reference.selection))
					.await?;
				if let Some(wav) = media::replay_wav(model, &reference.selection, &parts, &admitted)
				{
					drop(parts);
					return guard.model_media(MediaRequest::Replay(&wav)).await;
				}
				Ok(parts)
			}
			.await;
			match resolution {
				Ok(mut parts) if parts.iter().any(|part| part.route_format().is_some()) => {
					if model.has_current_media_route(
						admitted
							.into_iter()
							.chain(parts.iter().filter_map(ContentPart::route_format)),
					) {
						if let Some(seq) = sequence {
							parts[0] = media::run_message_label(*seq, &reference.name);
						}
						parts
					} else {
						omissions.unsupported.push(anchor.key);
						vec![reference.omission(MediaOmission::Unsupported)]
					}
				}
				Err(Error::Invalid(reason)) if reason.starts_with("MEDIA_MEMORY:") => {
					replay.omit_through(
						residents[eviction_start(residents.len(), index)].0.key,
						pending,
					);
					break;
				}
				Err(Error::Invalid(reason)) if reason.starts_with("this model cannot read") => {
					omissions.unsupported.push(anchor.key);
					vec![reference.omission(MediaOmission::Unsupported)]
				}
				Ok(_)
				| Err(
					Error::NotFound(_)
					| Error::Forbidden(_)
					| Error::Unauthorized
					| Error::AuthorityRefused(_),
				) => {
					omissions.unavailable.push(anchor.key);
					vec![reference.omission(MediaOmission::Unavailable)]
				}
				Err(error) => return Err(error),
			}
		};
		let cost = media::cost(request.input_format, &parts)?;
		if cost.images > 0
			&& image_history
				.as_mut()
				.is_some_and(|budget| !budget.admit(cost))
		{
			// Amortize a genuine overflow the same way as the route limit.
			// Never evict extra audio to make room in an image-only budget.
			// Old pins still replace only the images beyond their limit.
			let mut start = eviction_start(residents.len(), index);
			// One eviction buys no room for the next page. When the token
			// budget fits three prior images, leave two and free a second
			// slot. Smaller histories still keep every image that fits.
			if residents.len() >= 4 {
				start = start.min(residents.len() - 2);
			}
			let batch = context.cache_features().batch_image_eviction
				&& residents[start..index]
					.iter()
					.all(|(item, _)| !item.reference.audio);
			let through = if batch {
				residents[start].0.key
			} else {
				anchor.key
			};
			replay.omit_through(through, pending);
			break;
		}
		if cost.bytes > 0 && !limits.admit(cost) {
			replay.omit_through(
				residents[eviction_start(residents.len(), index)].0.key,
				pending,
			);
			break;
		}
		resolved.push((anchor.key, parts));
	}
	for (key, parts) in resolved {
		if replay.retains(key) {
			place(request, Some(key), parts);
		}
	}
	Ok(Replay {
		state: replay,
		omissions,
	})
}

pub(super) fn accepted_page_images(request: &ModelRequest) -> Vec<PageImageSelection> {
	aidash_domain::context::page_images::delivered_page_images(request)
}
