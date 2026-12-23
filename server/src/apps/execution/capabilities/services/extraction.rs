//! Runner extraction and page images for documents held in the Tenant's blob
//! store (#1168 decisions 6–8). Reference files, Drive files and Reference
//! Documents are all stored there by digest, so one adapter serves them all.
//! The caller authorizes the document before handing it here.
use crate::{
	Error, Result,
	apps::execution::repositories::{
		capability_objects::{NewObject, SealedObject},
		core_records as records,
		stored_files::StoredBlob,
	},
	authorization::access::Access,
	store::Store,
};
use aidash_application::{
	OutsideTx,
	capabilities::extraction::{
		self as use_cases, Collected, Held, OneShot, Original, OriginalSource, OutputSink,
	},
};
use aidash_domain::capabilities::{
	extraction::{OUTPUT_PART_BYTES, PAGE_IMAGE_DPI, PAGE_IMAGE_MEDIA_TYPE, RenderedPage},
	operations::{FileScope, MountedFile},
};
use serde_json::json;
use tokio::io::AsyncReadExt;
use uuid::Uuid;

/// Anonymous disk staging keeps large outputs out of memory and lets
/// publication hold its object and quota locks only after download.
pub(crate) struct StagedText {
	file: tokio::fs::File,
	digest: sha2::Sha256,
	size: u64,
}

impl StagedText {
	pub(crate) fn new() -> Result<Self> {
		Ok(Self {
			file: tokio::fs::File::from_std(tempfile::tempfile()?),
			digest: Default::default(),
			size: 0,
		})
	}
}

fn staging_error(error: std::io::Error) -> aidash_application::Error {
	aidash_application::Error::Internal(error.to_string())
}

#[async_trait::async_trait]
impl OutputSink for StagedText {
	async fn begin(&mut self, size: u64) -> aidash_application::Result<()> {
		self.size = size;
		Ok(())
	}
	async fn write(&mut self, bytes: &[u8]) -> aidash_application::Result<()> {
		use sha2::Digest as _;
		use tokio::io::AsyncWriteExt as _;
		self.file.write_all(bytes).await.map_err(staging_error)?;
		self.digest.update(bytes);
		Ok(())
	}
	async fn finish(&mut self, digest: &str) -> aidash_application::Result<()> {
		use sha2::Digest as _;
		use tokio::io::AsyncWriteExt as _;
		self.file.flush().await.map_err(staging_error)?;
		if format!("{:x}", self.digest.finalize_reset()) != digest
			|| self.file.metadata().await.map_err(staging_error)?.len() != self.size
		{
			return Err(aidash_application::Error::Conflict(
				"EXTRACTION_OUTPUT_CHANGED".into(),
			));
		}
		Ok(())
	}
}

#[async_trait::async_trait]
impl OriginalSource for StagedText {
	async fn read_part(
		&mut self,
		_: &mut OutsideTx,
		offset: u64,
	) -> aidash_application::Result<Vec<u8>> {
		use tokio::io::AsyncSeekExt as _;
		let mut bytes = vec![0; self.size.saturating_sub(offset).min(OUTPUT_PART_BYTES) as usize];
		self.file
			.seek(std::io::SeekFrom::Start(offset))
			.await
			.map_err(staging_error)?;
		self.file
			.read_exact(&mut bytes)
			.await
			.map_err(staging_error)?;
		Ok(bytes)
	}
}

/// One document in the Tenant's blob store, read in parts.
pub(crate) struct BlobSource {
	legacy_content: Option<Vec<u8>>,
	store: Store,
	tenant: String,
	original: Original,
	blob: StoredBlob,
}

impl BlobSource {
	pub(crate) fn legacy_content(&mut self, bytes: Vec<u8>) -> Result<()> {
		if bytes.len() as u64 != self.original.size
			|| aidash_domain::semantic::indexing::content_digest_bytes(&bytes)
				!= self.original.digest
		{
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		self.legacy_content = Some(bytes);
		Ok(())
	}
	pub(crate) fn new(store: &Store, tenant: &str, digest: &str, size: u64) -> Self {
		Self {
			legacy_content: None,
			store: store.clone(),
			tenant: tenant.to_owned(),
			original: Original {
				size,
				digest: digest.to_owned(),
			},
			blob: StoredBlob::new(tenant, digest, size),
		}
	}
}

#[async_trait::async_trait]
impl OriginalSource for BlobSource {
	async fn read_part(
		&mut self,
		outside: &mut OutsideTx,
		offset: u64,
	) -> aidash_application::Result<Vec<u8>> {
		let end = offset
			.saturating_add(OUTPUT_PART_BYTES)
			.min(self.original.size);
		if end <= offset {
			return Ok(Vec::new());
		}
		if let Some(bytes) = &self.legacy_content {
			return Ok(bytes[offset as usize..end as usize].to_vec());
		}
		self.blob
			.read(&self.store, outside, offset..end)
			.await?
			.ok_or_else(|| aidash_application::Error::NotFound("document unavailable".into()))
	}
}

/// The Runner, verified against this Deployment's execution profile. Like
/// Reference extraction, nothing reaches it while admission is off.
async fn runner(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
) -> Result<aidash_integrations::runner::RunnerHttp> {
	if !store.capabilities.0.admission {
		return Err(Error::Conflict("CAPABILITIES_DISABLED".into()));
	}
	super::operations::verified_health(store, outside, false).await?;
	crate::bootstrap::operation_runner(store)
}

/// Whether an admitted Runner can take extraction now. Callers check this once
/// before a batch, so a Runner that is down defers the batch instead of
/// leaving its documents unindexed.
pub(crate) async fn ready(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
) -> Result<()> {
	runner(store, outside).await.map(|_| ())
}

/// Count and extract a document on the Runner and leave its text there to be
/// streamed in parts (#1168 decisions 6, 7). The document is staged in parts
/// and never held whole. Call [`release`] once done.
pub(crate) async fn extract_held(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	source: &mut BlobSource,
) -> Result<Held> {
	let transport = runner(store, outside).await?;
	let shot = OneShot {
		transport: &transport,
		tenant,
	};
	let original = source.original.clone();
	use_cases::extract_held(outside, &shot, source, &original)
		.await
		.map_err(Into::into)
}

/// Count and extract a document on the Runner and collect its text (#1168
/// decision 7). Reference Documents use this: their text is stored whole
/// beside the Agent version's record, so the caller holds it once anyway. A
/// text past `limit` bytes is refused with `TEXT_TOO_LARGE` while it is still
/// on the Runner, before any of it is fetched; a document that cannot be read
/// is refused with `EXTRACTION_FAILED`.
pub(crate) async fn extract_text(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	source: &mut BlobSource,
	limit: u64,
) -> Result<(use_cases::Extracted, Collected)> {
	let transport = runner(store, outside).await?;
	let shot = OneShot {
		transport: &transport,
		tenant,
	};
	let original = source.original.clone();
	let held = use_cases::extract_held(outside, &shot, source, &original).await?;
	if held.text_bytes().is_some_and(|bytes| bytes > limit) {
		use_cases::release(outside, &shot, &held).await;
		return Err(Error::Invalid("TEXT_TOO_LARGE".into()));
	}
	let mut text = Collected::default();
	let streamed = use_cases::stream_text(outside, &shot, &held, &mut text).await;
	use_cases::release(outside, &shot, &held).await;
	streamed?;
	if held.extracted.summary.state == "extraction_failed" {
		return Err(Error::Conflict("EXTRACTION_FAILED".into()));
	}
	Ok((held.extracted, text))
}

/// Stream a held extraction's text into `sink`.
pub(crate) async fn stream_text(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	held: &Held,
	sink: &mut dyn OutputSink,
) -> Result<()> {
	let transport = crate::bootstrap::operation_runner(store)?;
	let shot = OneShot {
		transport: &transport,
		tenant,
	};
	use_cases::stream_text(outside, &shot, held, sink)
		.await
		.map_err(Into::into)
}

/// Remove a held extraction from the Runner.
pub(crate) async fn release(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	held: &Held,
) {
	if let Ok(transport) = crate::bootstrap::operation_runner(store) {
		let shot = OneShot {
			transport: &transport,
			tenant,
		};
		use_cases::release(outside, &shot, held).await;
	}
}

/// The cache of one document's page images in the reading Tenant: a record
/// keyed by the document's digest, holding one stored object per page and
/// resolution (#1168 decision 8).
fn cache_id(tenant: &str, digest: &str) -> Uuid {
	Uuid::new_v5(
		&Uuid::NAMESPACE_OID,
		format!("page_images\0{tenant}\0{digest}").as_bytes(),
	)
}

async fn cache_lock(tx: &mut crate::database::native::Transaction, lock: String) -> Result<()> {
	use reinhardt::query::{Expr, IntoIden as _, SimpleExpr};
	crate::database::lock_order::advisory_xact(
		tx.as_mut(),
		crate::database::lock_order::LockResource::AdvisoryExtraction,
		crate::database::lock_order::LockKey::Text(lock.clone()),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![Expr::value(lock).into(), Expr::value(0_i64).into()],
		)],
	)
	.await
}

/// Only equal targets wait for each other to draw. A nonlocking probe
/// decides whether to render early. Never publish from this snapshot.
async fn claim_page(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	id: Uuid,
	key: &str,
) -> Result<bool> {
	use reinhardt::query::{
		Expr, ExprTrait as _, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
		SimpleExpr,
	};
	cache_lock(tx, format!("page-images:{id}:{key}")).await?;
	let image = SimpleExpr::FunctionCall(
		"jsonb_extract_path".into_iden(),
		vec![
			Expr::col("data").into(),
			Expr::value("images").into(),
			Expr::value(key).into(),
		],
	);
	let found = crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("core_records")
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("kind").eq("page_images"))
			.and_where(image.is_not_null())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	Ok(found.is_some())
}

async fn draw_page(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	source: &mut BlobSource,
	target: &use_cases::rules::PageTarget,
) -> Result<(use_cases::rules::RenderSummary, Collected)> {
	let transport = runner(store, outside).await?;
	let shot = OneShot {
		transport: &transport,
		tenant,
	};
	let original = source.original.clone();
	let mut sink = Collected::default();
	let summary =
		use_cases::render_once(outside, &shot, source, &original, target, &mut sink).await?;
	Ok((summary, sink))
}

/// The second admission resolves the source again before consuming this
/// answer. A different Tenant, file or requested page cannot reuse it.
pub(crate) struct DrawPage {
	source: BlobSource,
	target: use_cases::rules::PageTarget,
	key: String,
	/// The image drawn before, which serves if its bytes are still stored.
	cached: Option<StoredBlob>,
}

pub(crate) struct DrawnPage {
	tenant: String,
	digest: String,
	key: String,
	page: Drawing,
}

enum Drawing {
	/// The image cached before is still stored.
	Cached,
	New {
		summary: use_cases::rules::RenderSummary,
		/// The image and its size; none for a list of sheets or text.
		image: Option<(SealedObject, u64)>,
	},
}

impl DrawPage {
	pub(crate) async fn execute(
		mut self,
		store: &Store,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Box<DrawnPage>> {
		let tenant = self.source.tenant.clone();
		if let Some(cached) = &mut self.cached
			&& cached.exists(store, outside).await?
		{
			return Ok(Box::new(DrawnPage {
				tenant,
				digest: self.source.original.digest,
				key: self.key,
				page: Drawing::Cached,
			}));
		}
		let (summary, sink) =
			draw_page(store, outside, &tenant, &mut self.source, &self.target).await?;
		let image = if self.target.visual.list_sheets || self.target.text_only {
			None
		} else {
			let digest = sink
				.digest
				.as_deref()
				.ok_or_else(|| Error::Conflict("PAGE_IMAGE_FAILED".into()))?;
			let size = sink.bytes.len() as u64;
			let object = store
				.capabilities
				.stage_bytes(
					outside,
					&store.pool,
					&tenant,
					NewObject {
						area: None,
						kind: "page_image",
						size,
						grandfather_existing: false,
					},
					&sink.bytes,
					Some(digest),
				)
				.await?;
			Some((object, size))
		};
		Ok(Box::new(DrawnPage {
			tenant,
			digest: self.source.original.digest,
			key: self.key,
			page: Drawing::New { summary, image },
		}))
	}
}

pub(crate) enum Page {
	Draw(Box<DrawPage>),
	Ready(use_cases::rules::PageView),
}

/// Draw one page on the Runner, or reuse the image drawn before, and keep it as
/// an object the reading Tenant owns: it counts against the Tenant's storage
/// like any capability object, and the object reclamation removes it once it
/// has gone unused for the Deployment's recovery window.
pub(crate) async fn render_page(
	store: &Store,
	access: &mut Access,
	source: BlobSource,
	drawn: Option<Box<DrawnPage>>,
	target: &aidash_domain::capabilities::extraction::PageTarget,
) -> Result<Page> {
	let tenant = access.identity.tenant.clone();
	let source_digest = source.original.digest.clone();
	let id = cache_id(&tenant, &source_digest);
	let page = target.page;
	let key = if target.visual == Default::default() && !target.text_only {
		format!("{page}@{PAGE_IMAGE_DPI}")
	} else {
		aidash_domain::registry::rules::digest(&json!([target, PAGE_IMAGE_DPI]))
	};
	if let Some(answer) = &drawn
		&& (answer.tenant != tenant || answer.digest != source_digest || answer.key != key)
	{
		return Err(Error::Conflict("FILE_CHANGED".into()));
	}
	let hit = claim_page(access.tx.native_mut(), &tenant, id, &key).await?;
	if !hit && drawn.is_none() {
		return Ok(Page::Draw(Box::new(DrawPage {
			source,
			target: target.clone(),
			key,
			cached: None,
		})));
	}
	// Serialize only the document read/modify/write. A sibling may have
	// inserted the first record or published more pages during our render.
	cache_lock(access.tx.native_mut(), format!("page-images:{id}")).await?;
	let expires_at = chrono::Utc::now()
		+ chrono::Duration::seconds(store.capabilities.0.recovery_seconds as i64);
	let cached = match records::get(access, id, "page_images").await {
		Ok(record) => Some(record),
		Err(Error::NotFound(_)) => None,
		Err(error) => return Err(error),
	};
	let image = cached
		.as_ref()
		.and_then(|record| record.data["images"].get(&key))
		.map(|image| serde_json::from_value::<MountedFile>(image.clone()))
		.transpose()?;
	let Some(answer) = drawn else {
		return Ok(Page::Draw(Box::new(DrawPage {
			cached: image.map(|image| StoredBlob::new(&tenant, &image.digest, image.size)),
			source,
			target: target.clone(),
			key,
		})));
	};
	let (summary, drawn) = match answer.page {
		Drawing::New { summary, image } => (summary, image),
		Drawing::Cached => {
			let (Some(mut record), Some(image)) = (cached, image) else {
				// It was reclaimed since it was found.
				return Ok(Page::Draw(Box::new(DrawPage {
					source,
					target: target.clone(),
					key,
					cached: None,
				})));
			};
			record.expires_at = Some(expires_at);
			records::update(access, &mut record).await?;
			return Ok(Page::Ready(
				aidash_domain::capabilities::extraction::PageView::Image(RenderedPage {
					digest: image.digest,
					size: image.size,
					page_count: image.provenance["page_count"]
						.as_u64()
						.or_else(|| record.data["page_count"].as_u64())
						.map(|pages| pages as u32),
				}),
			));
		}
	};
	if target.visual.list_sheets {
		return Ok(Page::Ready(
			aidash_domain::capabilities::extraction::PageView::Sheets(summary.sheets),
		));
	}
	if target.text_only {
		return Ok(Page::Ready(
			aidash_domain::capabilities::extraction::PageView::Text {
				content: summary.text.unwrap_or_default(),
				truncated: summary.truncated,
				page_count: summary.page_count,
			},
		));
	}
	let (object, size) = drawn.ok_or_else(|| Error::Conflict("PAGE_IMAGE_FAILED".into()))?;
	let (file_id, digest) = object.publish(access).await?;
	let image = MountedFile {
		file_id,
		path: format!("page-{page}.png"),
		digest: digest.clone(),
		size,
		media_type: PAGE_IMAGE_MEDIA_TYPE.into(),
		scope: FileScope::References,
		provenance: json!({"kind":"page_image","source":source_digest,"page":page,"visual":target.visual,"page_count":summary.page_count,"dpi":PAGE_IMAGE_DPI}),
	};
	match cached {
		Some(mut record) => {
			if !record.data["images"].is_object() {
				record.data["images"] = json!({});
			}
			record.data["images"][&key] = json!(image);
			record.data["page_count"] = json!(summary.page_count);
			record.data["objects_released"] = json!(false);
			record.state = "ready".into();
			record.expires_at = Some(expires_at);
			records::update(access, &mut record).await?;
		}
		None => {
			records::insert(
				access,
				id,
				None,
				"page_images",
				"ready",
				json!({"source":source_digest,"images":{key:image},"page_count":summary.page_count}),
				Some(expires_at),
			)
			.await?;
		}
	}
	Ok(Page::Ready(
		aidash_domain::capabilities::extraction::PageView::Image(RenderedPage {
			digest,
			size,
			page_count: summary.page_count,
		}),
	))
}

/// The PNG of a page a `file_read` drew, checked against its digest.
pub(crate) async fn page_image(store: &Store, tenant: &str, digest: &str) -> Result<Vec<u8>> {
	let blobs = store.capabilities.blob_store().await?;
	let mut reader = blobs
		.get(
			tenant,
			digest
				.parse()
				.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?,
			None,
		)
		.await?
		.ok_or_else(|| Error::NotFound("page image unavailable; draw the page again".into()))?;
	let mut bytes = Vec::new();
	reader.read_to_end(&mut bytes).await?;
	use sha2::Digest as _;
	if format!("{:x}", sha2::Sha256::digest(&bytes)) != digest {
		return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
	}
	Ok(bytes)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use std::time::Duration;
	use tokio::time::timeout;

	#[rstest::rstest]
	#[tokio::test]
	async fn page_cache_parallelism(#[future] database: DatabaseFixture) {
		let db = database.await;
		let scope = db.tenant("acme").await;
		let pool = db.pool().await;
		let id = cache_id("acme", "document");
		let mut first = pool.begin(&scope).await.unwrap();
		let mut second = pool.begin(&scope).await.unwrap();
		let mut duplicate = pool.begin(&scope).await.unwrap();
		assert!(!claim_page(&mut first, "acme", id, "1@150").await.unwrap());

		// Leave page 1 drawing. A different miss must reach the Runner.
		assert!(
			!timeout(
				Duration::from_secs(3),
				claim_page(&mut second, "acme", id, "2@150")
			)
			.await
			.expect("a different page waited for page 1")
			.unwrap()
		);
		let same = claim_page(&mut duplicate, "acme", id, "1@150");
		tokio::pin!(same);
		assert!(
			timeout(Duration::from_millis(200), &mut same)
				.await
				.is_err()
		);
		// Publish the first render before releasing its target lock. The
		// waiting reader must see the hit, not launch a second render.
		use reinhardt::query::{Alias, PostgresQueryBuilder, Query, QueryStatementBuilder as _};
		cache_lock(&mut first, format!("page-images:{id}"))
			.await
			.unwrap();
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("core_records"))
				.columns(["id", "tenant", "owner", "kind", "state", "data"].map(Alias::new))
				.values(vec![
					id.into(),
					"acme".into(),
					"reader".into(),
					"page_images".into(),
					"ready".into(),
					json!({"images":{"1@150":{"page":1}}}).into(),
				])
				.unwrap()
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *first)
		.await
		.unwrap();
		first.commit().await.unwrap();
		assert!(
			timeout(Duration::from_secs(3), same)
				.await
				.unwrap()
				.unwrap()
		);
		assert!(!claim_page(&mut second, "acme", id, "3@150").await.unwrap());
	}
}
