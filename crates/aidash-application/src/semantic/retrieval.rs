//! Deliver semantic candidates only after both initial and current source authority.
use crate::{
	Error, Result,
	ports::{
		VectorIndex,
		semantic::{
			PlannedImage,
			retrieval::{SemanticRetrievalPhases, SemanticRetrievalSession, with_retrieval_phase},
		},
	},
};
pub use aidash_domain::semantic::retrieval::result_tokens;
use aidash_domain::{
	registry::AgentConfig,
	semantic::{
		Failure, Source, VectorFilter,
		degraded::OutageCause,
		indexing::{IndexingSpec, content_digest},
		mutations::{Entry, Index},
		results::{Match, SearchResult},
		retrieval::{Search, provenance},
	},
	unconfirmed::{Kind, Tally},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

pub struct PreparedSearch {
	pub index: Index,
	pub spec: IndexingSpec,
	pub allowed: BTreeMap<Uuid, (Entry, Candidate)>,
	pub result: SearchResult,
	limit: usize,
	max_tokens: usize,
	/// Some entries were not READY yet; `allowed` holds only the READY ones.
	/// Set only when the caller accepts a partial read (ADR 0129).
	incomplete: bool,
}
#[derive(Debug, Clone, PartialEq)]
pub enum Candidate {
	Text(String),
	/// What a match may show of an image, and the digest its point records.
	Image {
		pointer: Value,
		digest: String,
	},
}
impl Candidate {
	fn digest(&self) -> String {
		match self {
			Self::Text(text) => content_digest(text),
			Self::Image { digest, .. } => digest.clone(),
		}
	}
}
/// The refusal of a Thread Attachment image query the Run has not selected
/// for itself. It says what to do and nothing about the attachment.
pub const ATTACHMENT_NOT_SEEN: &str = "ATTACHMENT_NOT_SEEN: this Run has not selected that Thread Attachment; open it with thread_read (workspace_read in an Agent from before #1008) representation=model_input before using it as an image query";
pub fn attachment_not_seen() -> Error {
	Error::Invalid(ATTACHMENT_NOT_SEEN.into())
}
/// The surrounding message text an attachment match carries, in characters.
pub const ATTACHMENT_MESSAGE_TEXT_CHARS: usize = 1000;
/// Discard any adapter-supplied fields outside the pointer contract, and
/// derive the digest the image's point must record.
fn image_pointer(source: &Source, pointer: Value) -> Option<(Value, String)> {
	let name = pointer["name"].as_str()?;
	let media_type = pointer["media_type"].as_str()?;
	let size = pointer["size"].as_u64()?;
	let digest = pointer["digest"].as_str()?;
	if !media_type.starts_with("image/") || digest.is_empty() {
		return None;
	}
	match source {
		// A match names the message and attachment, carries the message text
		// and Image Description, and never the bytes (#622 decision 5).
		Source::AttachmentImage {
			message_id,
			attachment_id,
		} => {
			if pointer["message_id"] != message_id.to_string()
				|| pointer["attachment_id"] != attachment_id.to_string()
			{
				return None;
			}
			let description = match &pointer["description"] {
				Value::Null => None,
				Value::String(text) => Some(text.as_str()),
				_ => return None,
			};
			let message_text: String = pointer["message_text"]
				.as_str()?
				.chars()
				.take(ATTACHMENT_MESSAGE_TEXT_CHARS)
				.collect();
			let mut shown = json!({"message_id":message_id,"attachment_id":attachment_id,"name":name,
				"media_type":media_type,"size":size,"digest":digest,"message_text":message_text});
			if let Some(text) = description {
				shown["description"] = json!(text);
			}
			Some((
				shown,
				aidash_domain::semantic::indexing::image_digest(digest, description),
			))
		}
		_ => None,
	}
}
impl PreparedSearch {
	pub fn candidate_digest(&self) -> String {
		aidash_domain::registry::rules::digest(&json!(self.allowed.iter().map(|(point,(entry,content))|
            json!({"point":point,"entry":entry.id,"revision":entry.revision,"digest":content.digest(),"agent":entry.agent}))
            .collect::<Vec<_>>()))
	}
	pub async fn check_points(
		&self,
		outside: &mut crate::OutsideTx,
		vector: &dyn VectorIndex,
	) -> Result<()> {
		if !self.points_present(outside, vector).await? {
			// Indexed points the entries still require are missing from the
			// vector backend: the index needs repair, which waiting will not
			// bring (ADR 0059). A backend that does not answer is `Unavailable`.
			return Err(Error::RemoteSemantic(Failure::IndexRepair));
		}
		Ok(())
	}
	/// Whether the vector backend holds every point the allowed entries need.
	/// A backend that cannot answer is `Unavailable`.
	async fn points_present(
		&self,
		outside: &mut crate::OutsideTx,
		vector: &dyn VectorIndex,
	) -> Result<bool> {
		if self.allowed.is_empty() {
			return Ok(true);
		}
		let Self {
			allowed,
			spec,
			index,
			..
		} = self;
		vector
			.present(
				outside,
				&spec.vector,
				&index.collection,
				&index.tenant,
				&allowed.keys().copied().collect::<Vec<_>>(),
			)
			.await
			.map_err(vector_outage)
	}
}
/// An unreachable or failing vector backend is a transient outage that a Run
/// retries (#233); a rejected query or invariant violation is not. A `Port`
/// error is untyped, so only the adapter can identify a temporary database
/// failure and preserve it for the Run's database recovery path.
fn vector_outage(error: Error) -> Error {
	match error {
		Error::TemporaryDatabase(_) => error,
		Error::RemoteSemantic(Failure::Unavailable)
		| Error::Upstream(_)
		| Error::Internal(_)
		| Error::Unavailable(_) => Error::RemoteSemantic(Failure::Unavailable),
		_ => Error::SemanticUnavailable,
	}
}
pub async fn prepare(
	scope: &mut dyn SemanticRetrievalSession,
	thread: Uuid,
	input: &Search,
	agent_controls: Option<&AgentConfig>,
) -> Result<PreparedSearch> {
	prepare_reads(scope, thread, input, agent_controls, false).await
}

/// [`prepare`], optionally keeping the READY part of an incomplete index for a
/// Run step's optional context, which may degrade (ADR 0129).
async fn prepare_reads(
	scope: &mut dyn SemanticRetrievalSession,
	thread: Uuid,
	input: &Search,
	agent_controls: Option<&AgentConfig>,
	partial: bool,
) -> Result<PreparedSearch> {
	scope.thread(thread, "semantic.search").await?;
	let index = scope.index(thread).await?;
	let spec = index.configuration()?;
	if !spec.enabled {
		return Err(Error::Conflict("semantic index is disabled".into()));
	}
	input.validate(&spec)?;
	// Agent context follows the index's ordinary disclosure switch.
	// Native memory is retrieved separately under its bank policy.
	let rows = if agent_controls.is_some() && !spec.auto_context {
		Vec::new()
	} else {
		scope.candidates(thread).await?
	};
	if rows
		.iter()
		.filter(|entry| {
			!matches!(
				entry.source.get("kind").and_then(|kind| kind.as_str()),
				Some("working_image" | "attachment_image")
			)
		})
		.count()
		> spec.max_sources
	{
		return Err(Error::Conflict("semantic source quota exceeded".into()));
	}
	let mut allowed = BTreeMap::new();
	let mut incomplete = false;
	let mut unconfirmed = Tally::new();
	for entry in rows {
		if aidash_domain::semantic::retired_working_image(&entry.source) {
			continue;
		}
		scope.begin_row();
		let source: Source = serde_json::from_value(entry.source.clone())?;
		let optional = source.is_image()
			|| (matches!(source, Source::Unit { .. })
				&& entry.metadata["thread_index_embedding"].as_bool() == Some(true));
		if optional && (entry.state != "READY" || entry.index_revision != index.revision) {
			continue;
		}
		if agent_controls.is_some_and(|agent| match &source {
			Source::Unit { .. } => true,
			Source::Memory { .. } => bound_provider(agent) || !agent.semantic_memory,
			Source::Message { .. } | Source::AttachmentImage { .. } => !agent.thread_context,
		}) {
			continue;
		}
		if entry.agent.is_some() && entry.agent != input.agent {
			continue;
		}
		if !input
			.metadata
			.as_object()
			.expect("validated object")
			.iter()
			.all(|(k, v)| entry.metadata.get(k) == Some(v))
		{
			continue;
		}
		if !scope.permits(&entry, "semantic.read").await? {
			let silence = scope.take_row_silence();
			unconfirmed.settle(silence, Kind::SemanticEntry, thread, false);
			continue;
		}
		let content = if source.is_image() {
			let Some((pointer, digest)) = scope
				.image_pointer(thread, &source)
				.await?
				.and_then(|value| image_pointer(&source, value))
			else {
				let silence = scope.take_row_silence();
				unconfirmed.settle(silence, Kind::SemanticEntry, thread, false);
				continue;
			};
			Candidate::Image { pointer, digest }
		} else {
			let Some(text) = scope.source(thread, &source).await? else {
				let silence = scope.take_row_silence();
				unconfirmed.settle(silence, Kind::SemanticEntry, thread, false);
				continue;
			};
			Candidate::Text(text)
		};
		// Source content must still match the bytes used for this point; linked
		// artifacts/messages can change outside this module's revision counter.
		let digest = scope.digest(entry.point_id).await?;
		if entry.state != "READY"
			|| entry.index_revision != index.revision
			|| digest != content.digest()
		{
			if !optional {
				incomplete = true;
			}
			continue;
		}
		allowed.insert(entry.point_id, (entry, content));
	}
	if incomplete && !(partial && agent_controls.is_some()) {
		// A Run waits for the complete index in an Outage Wait. Only a Run
		// step's optional context reads the READY part, and says so (ADR 0129).
		if agent_controls.is_some() {
			return Err(Error::RemoteSemantic(Failure::Unavailable));
		}
		return Err(Error::Conflict(
			"semantic index is incomplete; inspect entries and retry after indexing".into(),
		));
	}
	let mut result = SearchResult {
		thread_id: thread,
		index_revision: index.revision,
		model: spec.embedding.model.clone(),
		model_version: spec.embedding.model_version.clone(),
		matches: vec![],
		estimated_tokens: 0,
		truncated: false,
		unconfirmed: unconfirmed.into_entries(),
	};
	result.estimated_tokens = result_tokens(&result)?;
	if result.estimated_tokens > input.max_tokens {
		return Err(Error::Invalid(
			"semantic token budget cannot hold provenance".into(),
		));
	}
	Ok(PreparedSearch {
		index,
		spec,
		allowed,
		result,
		limit: input.limit,
		max_tokens: input.max_tokens,
		incomplete,
	})
}
pub async fn finish(
	outside: &mut crate::OutsideTx,
	backend: &dyn VectorIndex,
	scope: &mut dyn SemanticRetrievalSession,
	prepared: PreparedSearch,
	vector: &[f32],
	strict: bool,
) -> Result<SearchResult> {
	let points = query_points(outside, backend, &prepared, vector, strict).await?;
	finish_with_points(scope, prepared, points, strict).await
}

async fn query_points(
	outside: &mut crate::OutsideTx,
	backend: &dyn VectorIndex,
	prepared: &PreparedSearch,
	vector: &[f32],
	strict: bool,
) -> Result<Vec<aidash_domain::semantic::Point>> {
	let points = backend
		.query(
			outside,
			&prepared.spec.vector,
			&prepared.index.collection,
			vector,
			VectorFilter {
				allowed: &prepared.allowed.keys().copied().collect::<Vec<_>>(),
				thread: prepared.index.thread_id,
				tenant: &prepared.index.tenant,
			},
			prepared.limit,
		)
		.await
		.map_err(|error| {
			if strict && matches!(error, Error::RemoteSemantic(_)) {
				error
			} else {
				vector_outage(error)
			}
		})?;
	if strict && !prepared.allowed.is_empty() && points.is_empty() {
		return Err(Error::SemanticUnavailable);
	}
	Ok(points)
}

async fn finish_with_points(
	scope: &mut dyn SemanticRetrievalSession,
	prepared: PreparedSearch,
	points: Vec<aidash_domain::semantic::Point>,
	strict: bool,
) -> Result<SearchResult> {
	let PreparedSearch {
		index,
		spec: _,
		allowed,
		mut result,
		limit: _,
		max_tokens,
		incomplete: _,
	} = prepared;
	let thread = index.thread_id;
	let mut seen = std::collections::BTreeSet::new();
	for point in points {
		let Some((entry, content)) = allowed.get(&point.id) else {
			if strict {
				return Err(Error::RemoteSemantic(Failure::ProviderContract));
			}
			continue;
		};
		if !seen.insert(point.id)
			|| point.payload["entry_id"] != entry.id.to_string()
			|| point.payload["revision"] != entry.revision
			|| point.payload["index_revision"] != index.revision
			|| point.payload["tenant"] != index.tenant
			|| point.payload["thread_id"] != thread.to_string()
		{
			if strict {
				return Err(Error::RemoteSemantic(Failure::ProviderContract));
			}
			continue;
		}
		// Check again at delivery while the authority and source row leases are
		// still held. Backend payload never supplies content or permission.
		let source: Source = serde_json::from_value(entry.source.clone())?;
		scope.begin_row();
		let current = if scope.permits(entry, "semantic.read").await? {
			match content {
				Candidate::Text(text) => {
					scope.source(thread, &source).await?.as_ref() == Some(text)
				}
				Candidate::Image { pointer, digest } => scope
					.image_pointer(thread, &source)
					.await?
					.and_then(|value| image_pointer(&source, value))
					.is_some_and(|(current, current_digest)| {
						current == *pointer && current_digest == *digest
					}),
			}
		} else {
			false
		};
		if !current {
			if strict {
				return Err(Error::RemoteSemantic(Failure::Invalidated));
			}
			// A source that a Node has stopped confirming since `prepare` is left
			// out of this answer and counted with it (#770).
			if let Some(node) = scope.take_row_silence() {
				let mut tally = Tally::from_entries(std::mem::take(&mut result.unconfirmed));
				tally.record(&node, Kind::SemanticEntry, thread);
				result.unconfirmed = tally.into_entries();
				refit(&mut result, max_tokens)?;
			}
			continue;
		}
		let matched = Match {
			entry_id: entry.id,
			revision: entry.revision,
			source: provenance(&entry.source),
			agent: entry.agent.clone(),
			metadata: match content {
				Candidate::Text(_) => entry.metadata.clone(),
				Candidate::Image { pointer, .. } => pointer.clone(),
			},
			text: match content {
				Candidate::Text(text) => text.clone(),
				Candidate::Image { .. } => String::new(),
			},
			score: point.score,
		};
		result.matches.push(matched);
		let tokens = result_tokens(&result)?;
		if tokens > max_tokens {
			result.matches.pop();
			result.truncated = true;
		} else {
			result.estimated_tokens = tokens;
		}
	}
	Ok(result)
}
/// Keep a result within its budget after a count added at delivery grew it:
/// the latest matches give way first, and a budget that cannot hold the
/// counts alone fails as it would have in `prepare` (#770).
fn refit(result: &mut SearchResult, max_tokens: usize) -> Result<()> {
	loop {
		let tokens = result_tokens(result)?;
		if tokens <= max_tokens {
			result.estimated_tokens = tokens;
			return Ok(());
		}
		if result.matches.pop().is_none() {
			return Err(Error::Invalid(
				"semantic token budget cannot hold provenance".into(),
			));
		}
		result.truncated = true;
	}
}
pub async fn search(
	outside: &mut crate::OutsideTx,
	phases: &mut impl SemanticRetrievalPhases,
	vector: &dyn VectorIndex,
	thread: Uuid,
	input: &Search,
	run: Option<Uuid>,
	controls: Option<&AgentConfig>,
) -> Result<SearchResult> {
	match search_or_outage(outside, phases, vector, thread, input, run, controls, false).await? {
		Retrieval::Found(result) => Ok(result),
		Retrieval::Incomplete(_) => Err(Error::RemoteSemantic(Failure::Unavailable)),
		Retrieval::Outage(cause) => Err(unavailable(cause)),
	}
}

fn unavailable(cause: OutageCause) -> Error {
	Error::RemoteSemantic(match cause {
		OutageCause::DataProtection => Failure::DataProtection,
		OutageCause::EmbeddingProvider
		| OutageCause::VectorBackend
		| OutageCause::IndexIncomplete => Failure::Unavailable,
	})
}

/// What a search found: everything it asked for, only the READY part of an
/// incomplete index, or an outage that waiting can fix.
enum Retrieval {
	Found(SearchResult),
	Incomplete(SearchResult),
	Outage(OutageCause),
}

enum SearchPhase {
	Done(Retrieval),
	CheckPoints(Box<PreparedSearch>),
}

/// A query's image must still be the `selected` one, and its Run must still
/// be allowed to read it.
async fn recheck_image(
	scope: &mut dyn SemanticRetrievalSession,
	thread: Uuid,
	attachment: &aidash_domain::semantic::retrieval::AttachmentImageQuery,
	max_bytes: usize,
	selected: &PlannedImage,
) -> Result<()> {
	if !scope.attachment_seen(attachment).await? {
		return Err(attachment_not_seen());
	}
	let current = scope
		.query_attachment(thread, attachment, max_bytes)
		.await?;
	if current != *selected {
		return Err(Error::Conflict(
			"image query changed during retrieval".into(),
		));
	}
	Ok(())
}

/// Search, returning an outage that waiting can fix as its cause instead of an
/// error (ADR 0059). Runs Read -> Vector/Embedding I/O (`&mut OutsideTx`) ->
/// Verify outside both database transactions (ADR 0234).
#[allow(clippy::too_many_arguments)]
async fn search_or_outage(
	outside: &mut crate::OutsideTx,
	phases: &mut impl SemanticRetrievalPhases,
	vector: &dyn VectorIndex,
	thread: Uuid,
	input: &Search,
	run: Option<Uuid>,
	controls: Option<&AgentConfig>,
	partial: bool,
) -> Result<Retrieval> {
	let outage = |error: &Error| matches!(error, Error::RemoteSemantic(Failure::Unavailable));
	let changed_error = |controls: Option<&AgentConfig>| {
		if controls.is_some() {
			Error::RemoteSemantic(Failure::Unavailable)
		} else {
			Error::Conflict("semantic index changed during the query embedding; retry".into())
		}
	};
	// Phase 1a: read authorized candidates and name the optional query image.
	let (phase, query_image) = with_retrieval_phase(phases, outside, move |scope, _within| {
		Box::pin(async move {
			if let Some(attachment) = &input.attachment {
				if run != Some(attachment.run_id) {
					return Err(Error::Forbidden);
				}
				// Before any candidate is read.
				if !scope.attachment_seen(attachment).await? {
					return Err(attachment_not_seen());
				}
			}
			let prepared = prepare_reads(scope, thread, input, controls, partial).await?;
			let found = if prepared.incomplete {
				Retrieval::Incomplete
			} else {
				Retrieval::Found
			};
			let query_image = if let Some(attachment) = &input.attachment {
				let planned = scope
					.query_attachment(thread, attachment, prepared.spec.max_image_bytes)
					.await?;
				Some((planned, prepared.spec.embedding.clone()))
			} else {
				None
			};
			let phase = if prepared.allowed.is_empty() {
				SearchPhase::Done(found(prepared.result))
			} else {
				SearchPhase::CheckPoints(Box::new(prepared))
			};
			Ok((phase, query_image))
		})
	})
	.await?;
	// Outside any DB transaction: read the image.
	let selected_image = match query_image {
		Some((planned, embedding)) => {
			let image = planned.with_bytes(phases.read_image(outside, &planned).await?);
			image.input().validate(&embedding)?;
			Some((planned, image))
		}
		None => None,
	};
	let prepared = match phase {
		SearchPhase::Done(retrieval) => return Ok(retrieval),
		SearchPhase::CheckPoints(prepared) => prepared,
	};
	// Outside any DB transaction: check vector store points before reserving an embedding.
	match prepared.points_present(outside, vector).await {
		Ok(true) => {}
		Ok(false) => return Err(Error::RemoteSemantic(Failure::IndexRepair)),
		Err(error) if outage(&error) => return Ok(Retrieval::Outage(OutageCause::VectorBackend)),
		Err(error) => return Err(error),
	}
	let before_revision = prepared.index.revision;
	let before_embedding = prepared.spec.embedding.clone();
	let selected_image = selected_image.as_ref();
	// Phase 1b: verify the generation and the image are unchanged and reserve the query embedding.
	// The image leaves the Node next, so the Run must still be allowed to read it.
	let pending = match with_retrieval_phase(phases, outside, {
		let before_embedding = &before_embedding;
		move |scope, _within| {
			Box::pin(async move {
				let prepared = prepare_reads(scope, thread, input, controls, partial).await?;
				if prepared.index.revision != before_revision
					|| prepared.spec.embedding != *before_embedding
				{
					return Err(changed_error(controls));
				}
				let pending = if let (Some(attachment), Some((selected, image))) =
					(&input.attachment, selected_image)
				{
					recheck_image(
						scope,
						thread,
						attachment,
						prepared.spec.max_image_bytes,
						selected,
					)
					.await?;
					scope
						.prepare_embed_image(thread, &prepared.spec.embedding, image, run)
						.await
				} else {
					scope
						.prepare_embed(thread, &prepared.spec.embedding, &input.query, run)
						.await
				};
				match pending {
					Ok(pending) => Ok(Ok(pending)),
					Err(error) if outage(&error) => {
						Ok(Err(Retrieval::Outage(OutageCause::EmbeddingProvider)))
					}
					Err(Error::RemoteSemantic(Failure::DataProtection)) => {
						Ok(Err(Retrieval::Outage(OutageCause::DataProtection)))
					}
					Err(error) => Err(error),
				}
			})
		}
	})
	.await?
	{
		Ok(pending) => pending,
		Err(retrieval) => return Ok(retrieval),
	};
	// Phase 2: query embedding runs outside both transactions (ADR 0234).
	let embedding = match pending.embed(outside).await {
		Err(error) if outage(&error) => {
			return Ok(Retrieval::Outage(OutageCause::EmbeddingProvider));
		}
		Err(Error::RemoteSemantic(Failure::DataProtection)) => {
			return Ok(Retrieval::Outage(OutageCause::DataProtection));
		}
		embedding => embedding?,
	};
	// Phase 2b: refresh authorized candidates before querying the vector backend outside TX.
	let current = with_retrieval_phase(phases, outside, {
		let before_embedding = &before_embedding;
		move |scope, _within| {
			Box::pin(async move {
				let prepared = prepare_reads(scope, thread, input, controls, partial).await?;
				if prepared.index.revision != before_revision
					|| prepared.spec.embedding != *before_embedding
				{
					return Err(changed_error(controls));
				}
				Ok(prepared)
			})
		}
	})
	.await?;
	if current.allowed.is_empty() {
		return Ok(if current.incomplete {
			Retrieval::Incomplete(current.result)
		} else {
			Retrieval::Found(current.result)
		});
	}
	let points = match query_points(outside, vector, &current, &embedding, false).await {
		Ok(points) => points,
		Err(error) if outage(&error) => return Ok(Retrieval::Outage(OutageCause::VectorBackend)),
		Err(error) => return Err(error),
	};
	// Phase 3: reopen a fresh scope to verify the index generation, sources and deliver.
	with_retrieval_phase(phases, outside, {
		let before_embedding = &before_embedding;
		move |scope, _within| {
			Box::pin(async move {
				let prepared = prepare_reads(scope, thread, input, controls, partial).await?;
				if prepared.index.revision != before_revision
					|| prepared.spec.embedding != *before_embedding
				{
					return Err(changed_error(controls));
				}
				let found = if prepared.incomplete {
					Retrieval::Incomplete
				} else {
					Retrieval::Found
				};
				if prepared.allowed.is_empty() {
					return Ok(found(prepared.result));
				}
				let max_image_bytes = prepared.spec.max_image_bytes;
				let result = finish_with_points(scope, prepared, points, false).await?;
				if let (Some(attachment), Some((selected, _))) = (&input.attachment, selected_image)
				{
					recheck_image(scope, thread, attachment, max_image_bytes, selected).await?;
				}
				Ok(found(result))
			})
		}
	})
	.await
}

/// The thread slot of an Agent's semantic context.
#[derive(Debug)]
pub enum ThreadContext {
	Retrieved(Option<SearchResult>),
	/// The index is not complete yet: only its READY part was searched. The
	/// caller waits for the complete index unless the slot may degrade, in
	/// which case this part is its Degraded context (ADR 0129).
	Partial(SearchResult),
	/// Retrieval failed with an outage that waiting can fix. The caller waits
	/// unless the slot may degrade (ADR 0059, ADR 0129).
	Unavailable(OutageCause),
}
impl ThreadContext {
	/// The result, or the `Unavailable` error a Run retries and then pauses
	/// on. A Data Protection refusal stops the Run instead, since waiting
	/// never fixes it (#963).
	pub fn required(self) -> Result<Option<SearchResult>> {
		match self {
			Self::Retrieved(result) => Ok(result),
			Self::Partial(_) => Err(Error::RemoteSemantic(Failure::Unavailable)),
			Self::Unavailable(cause) => Err(unavailable(cause)),
		}
	}
}

pub async fn context(
	outside: &mut crate::OutsideTx,
	phases: &mut impl SemanticRetrievalPhases,
	vector: &dyn VectorIndex,
	run: &aidash_domain::Run,
	query: &str,
	budget: usize,
	agent: &AgentConfig,
) -> Result<Option<SearchResult>> {
	thread_context(outside, phases, vector, run, query, budget, agent, false)
		.await?
		.required()
}

/// `partial`: return the READY part of an incomplete index as
/// [`ThreadContext::Partial`] for a step that may degrade (ADR 0129). A step
/// that may not fails before embedding, so waiting costs no provider call.
#[allow(clippy::too_many_arguments)]
pub async fn thread_context(
	outside: &mut crate::OutsideTx,
	phases: &mut impl SemanticRetrievalPhases,
	vector: &dyn VectorIndex,
	run: &aidash_domain::Run,
	query: &str,
	budget: usize,
	agent: &AgentConfig,
	partial: bool,
) -> Result<ThreadContext> {
	// A native provider opts into its own Bank retrieval. Ordinary thread
	// indexing remains available only through an explicit thread Source.
	if (!agent.semantic_memory || bound_provider(agent)) && !agent.thread_context {
		return Ok(ThreadContext::Retrieved(None));
	}
	let thread_id = run.thread_id;
	let mut query_owned = query.to_owned();
	let configured = with_retrieval_phase(phases, outside, move |phase, _within| {
		Box::pin(async move {
			let Some(configured) = phase.configured(thread_id).await? else {
				return Ok(None);
			};
			let spec = configured.configuration()?;
			if !spec.enabled || !spec.auto_context {
				return Ok(None);
			}
			let minimum = SearchResult {
				thread_id,
				index_revision: configured.revision,
				model: spec.embedding.model.clone(),
				model_version: spec.embedding.model_version.clone(),
				matches: vec![],
				estimated_tokens: 0,
				truncated: false,
				unconfirmed: vec![],
			};
			if budget.min(spec.max_result_tokens) < result_tokens(&minimum)? {
				return Ok(None);
			}
			Ok(Some(spec))
		})
	})
	.await?;
	let Some(spec) = configured else {
		return Ok(ThreadContext::Retrieved(None));
	};
	if query_owned.len() > spec.max_input_bytes {
		let mut end = spec.max_input_bytes;
		while !query_owned.is_char_boundary(end) {
			end -= 1;
		}
		query_owned.truncate(end);
	}
	let result = search_or_outage(
		outside,
		phases,
		vector,
		run.thread_id,
		&Search {
			query: query_owned,
			attachment: None,
			agent: Some(aidash_domain::agent_subject(
				&run.home_node,
				&run.agent_id,
				&run.agent_version,
			)),
			metadata: json!({}),
			limit: spec.max_results,
			max_tokens: budget.min(spec.max_result_tokens),
		},
		Some(run.id),
		Some(agent),
		partial,
	)
	.await?;
	Ok(match result {
		Retrieval::Found(result) => ThreadContext::Retrieved(Some(result)),
		Retrieval::Incomplete(result) => ThreadContext::Partial(result),
		Retrieval::Outage(cause) => ThreadContext::Unavailable(cause),
	})
}

#[cfg(test)]
mod tests;

/// Reusing observed text still requires its current entry, source and index authority.
pub async fn recheck(
	scope: &mut dyn SemanticRetrievalSession,
	result: &SearchResult,
) -> Result<()> {
	scope.thread(result.thread_id, "semantic.search").await?;
	let index = scope.index(result.thread_id).await?;
	if index.revision != result.index_revision {
		return Err(Error::Conflict("observed semantic index changed".into()));
	}
	let entries = scope.candidates(result.thread_id).await?;
	for matched in &result.matches {
		let entry = entries
			.iter()
			.find(|entry| {
				entry.id == matched.entry_id
					&& entry.revision == matched.revision
					&& provenance(&entry.source) == matched.source
			})
			.ok_or(Error::Forbidden)?;
		if !scope.permits(entry, "semantic.read").await? {
			return Err(Error::Forbidden);
		}
		let source: Source = serde_json::from_value(entry.source.clone())?;
		let current = if source.is_image() {
			matched.text.is_empty()
				&& scope
					.image_pointer(result.thread_id, &source)
					.await?
					.and_then(|value| image_pointer(&source, value))
					.is_some_and(|(pointer, _)| pointer == matched.metadata)
		} else {
			scope.source(result.thread_id, &source).await?.as_deref() == Some(matched.text.as_str())
		};
		if !current {
			return Err(Error::Forbidden);
		}
	}
	Ok(())
}

/// Whether the Agent binds its own memory provider. Built-in Memory recalls
/// once at Run start (#852), so it does not replace a native semantic memory
/// Source in per-step retrieval.
fn bound_provider(agent: &AgentConfig) -> bool {
	agent.memory.as_ref().is_some_and(|memory| {
		memory.id != aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
	})
}
