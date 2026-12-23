//! Bytes of stored files, read with no transaction open (ADR 0234, ADR 0255 §1).
use crate::{Error as NativeError, Result as NativeResult, database::native, store::Store};
use aidash_application::{
	Error, OutsideTx, Result,
	ports::{
		blob_store::{FencedBlobs as _, StorageGeneration},
		capabilities::files::StoredFiles,
	},
	tenancy::TenancyScope,
};
use aidash_domain::capabilities::operations::MountedFile;
use async_trait::async_trait;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use std::{collections::HashMap, ops::Range};
use uuid::Uuid;

mod reader;

/// One immutable object of a Tenant's blob store. The caller authorized it;
/// only where its bytes are is looked up here.
#[derive(Clone, Debug)]
pub(crate) struct StoredBlob {
	tenant: String,
	digest: String,
	size: u64,
	/// The `core_objects` row the bytes must still belong to, if the caller
	/// planned to read one.
	object: Option<Uuid>,
	/// The generation the bytes were found at.
	found: Option<StorageGeneration>,
}

impl StoredBlob {
	pub(crate) fn new(tenant: &str, digest: &str, size: u64) -> Self {
		Self {
			tenant: tenant.to_owned(),
			digest: digest.to_owned(),
			size,
			object: None,
			found: None,
		}
	}

	/// The bytes of the `core_objects` row `id`.
	pub(crate) fn object(tenant: &str, id: Uuid, digest: &str, size: u64) -> Self {
		Self {
			object: Some(id),
			..Self::new(tenant, digest, size)
		}
	}

	pub(crate) fn size(&self) -> u64 {
		self.size
	}

	/// The generation the catalogue names, or `None` when the digest is not
	/// there any more.
	async fn locate(
		&self,
		store: &Store,
		outside: &mut OutsideTx,
	) -> NativeResult<Option<StorageGeneration>> {
		let size = i64::try_from(self.size)
			.map_err(|_| NativeError::Conflict("OBJECT_INTEGRITY".into()))?;
		let blob = |column: &str| Expr::col((Alias::new("core_blobs"), Alias::new(column)));
		let object = |column: &str| (Alias::new("core_objects"), Alias::new(column));
		let mut query = Query::select()
			.column((Alias::new("core_blobs"), Alias::new("storage_generation")))
			.from(Alias::new("core_blobs"))
			.and_where(blob("tenant").eq(Expr::value(&self.tenant)))
			.and_where(blob("digest").eq(Expr::value(&self.digest)))
			.and_where(blob("size").eq(Expr::value(size)))
			.to_owned();
		if let Some(id) = self.object {
			query
				.inner_join(
					Alias::new("core_objects"),
					blob("tenant")
						.equals(object("tenant"))
						.and(blob("digest").equals(object("digest"))),
				)
				.and_where(Expr::col(object("id")).eq(Expr::value(id)))
				.and_where(Expr::col(object("size")).eq(Expr::value(size)));
		}
		let scope = TenancyScope::tenant(&self.tenant)?;
		let generation: Option<i64> = native::query_scalar(&query.to_string(PostgresQueryBuilder))
			.scalar_optional(store.pool.in_scope_with(outside, &scope))
			.await?;
		Ok(generation.map(StorageGeneration::from_column).transpose()?)
	}

	/// Read `range`, which lies inside the object. `None` when its bytes are
	/// not in the store. They may have moved to another generation since they
	/// were found (ADR 0255 §1a), so a missing object is looked up once more.
	pub(crate) async fn read(
		&mut self,
		store: &Store,
		outside: &mut OutsideTx,
		range: Range<u64>,
	) -> Result<Option<Vec<u8>>> {
		let digest = self
			.digest
			.parse()
			.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
		let blobs = store.capabilities.blob_store().await?;
		let mut again = true;
		loop {
			let known = self.found.is_some();
			let generation = match self.found {
				Some(generation) => generation,
				None => match self.locate(store, outside).await? {
					Some(generation) => generation,
					None => return Ok(None),
				},
			};
			let mut bytes = Vec::new();
			let read = if range.is_empty() {
				blobs
					.exists_generation(outside, &self.tenant, digest, generation)
					.await?
					.then_some(0)
			} else {
				blobs
					.read_generation(
						outside,
						&self.tenant,
						digest,
						generation,
						Some(range.clone()),
						&mut bytes,
					)
					.await?
			};
			match read {
				Some(read) if read == range.end - range.start => {
					self.found = Some(generation);
					return Ok(Some(bytes));
				}
				Some(_) => return Err(Error::Conflict("OBJECT_INTEGRITY".into())),
				None if known || again => {
					self.found = None;
					again = known;
				}
				None => return Ok(None),
			}
		}
	}

	/// Read up to `limit` bytes from `offset`; fewer only at the end. A read of
	/// no bytes at the end of a file that has some does not reach the store.
	pub(crate) async fn read_from(
		&mut self,
		store: &Store,
		outside: &mut OutsideTx,
		offset: u64,
		limit: u64,
	) -> Result<Option<Vec<u8>>> {
		if offset > self.size {
			return Err(Error::Invalid("INVALID_READ_RANGE".into()));
		}
		let end = offset.saturating_add(limit).min(self.size);
		if end == offset && self.size > 0 {
			return Ok(Some(Vec::new()));
		}
		self.read(store, outside, offset..end).await
	}

	/// Whether the bytes are in the store.
	pub(crate) async fn exists(&mut self, store: &Store, outside: &mut OutsideTx) -> Result<bool> {
		Ok(self.read(store, outside, 0..0).await?.is_some())
	}
}

/// Reads files a call planned to read under its authority.
pub(crate) struct StoredReader<'a> {
	store: &'a Store,
	outside: &'a mut OutsideTx,
	tenant: String,
	files: HashMap<Uuid, StoredBlob>,
}

impl<'a> StoredReader<'a> {
	pub(crate) fn new(store: &'a Store, outside: &'a mut OutsideTx, tenant: &str) -> Self {
		Self {
			store,
			outside,
			tenant: tenant.to_owned(),
			files: HashMap::new(),
		}
	}
}

#[async_trait]
impl StoredFiles for StoredReader<'_> {
	async fn read_range(&mut self, file: &MountedFile, offset: u64, limit: u64) -> Result<Vec<u8>> {
		self.files
			.entry(file.file_id)
			.or_insert_with(|| {
				StoredBlob::object(&self.tenant, file.file_id, &file.digest, file.size)
			})
			.read_from(self.store, self.outside, offset, limit)
			.await?
			.ok_or_else(|| Error::NotFound("file unavailable".into()))
	}
}
