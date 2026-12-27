//! Outside Versions belong to the executing Task and survive worker restarts.

use super::{capability_objects::NewObject, store::Store};
use crate::{Error, Result, database::native};
use aidash_application::{capabilities::pod::files as pod_files, tenancy::TenancyScope};
use aidash_domain::{Run, deliverable::OutsideVersion, settlement::AttemptId};
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::Value;
use std::collections::BTreeMap;
use uuid::Uuid;

const MAX_OUTSIDE_VERSIONS: usize = 64;
// Local notes retain their original representation. A receiver has no Home
// lineage graph, so persist the original producer with every invocation.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum Note {
	Received {
		producer: AttemptId,
		version: OutsideVersion,
	},
	Plain(OutsideVersion),
}

impl Note {
	fn version(&self) -> &OutsideVersion {
		match self {
			Self::Received { version, .. } | Self::Plain(version) => version,
		}
	}
}

type Notes = BTreeMap<String, Note>;

pub(super) fn receiver_outputs(
	row: &native::Row,
	attempt: AttemptId,
) -> Result<Option<Vec<OutsideVersion>>> {
	let mut outputs = None;
	for note in read_notes(row)?.into_values() {
		if let Note::Received { producer, version } = note {
			let versions = outputs.get_or_insert_with(Vec::new);
			if producer == attempt {
				versions.push(version);
			}
		}
	}
	Ok(outputs)
}

fn read_notes(row: &native::Row) -> Result<Notes> {
	Ok(row
		.try_get::<Option<Value>>("outside_versions")?
		.map(serde_json::from_value)
		.transpose()?
		.unwrap_or_default())
}

/// Records `input` for the Run, once per `key`.
pub(crate) async fn record(
	store: &Store,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: &Run,
	key: &str,
	input: &OutsideVersion,
) -> Result<()> {
	input.validate()?;
	let mut rows_query = Query::select();
	rows_query
		.columns(["id", "tenant", "outside_versions"].map(Alias::new))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("task_id").eq(Expr::value(run.task_id)))
		.and_where(Expr::col("home_node").eq(Expr::value(run.home_node.clone())))
		.order_by(Alias::new("id"), Order::Asc);
	let rows = crate::database::lock_order::query_all(
		&mut *tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run.task_id)],
		crate::database::lock_order::LockMode::Update,
		None,
		rows_query,
		None,
		Some("id"),
	)
	.await?;
	let mut total = 0;
	let mut current = None;
	let mut prior = None;
	for row in rows {
		let notes = read_notes(&row)?;
		total += notes.len();
		for note in notes.values() {
			if let Note::Received { producer, version } = note
				&& version == input
			{
				prior = Some(*producer);
			}
		}
		if row.try_get::<Uuid>("id")? == run.id {
			if let Some(previous) = notes.get(key) {
				return if previous.version() == input {
					Ok(())
				} else {
					Err(Error::Conflict("Outside Version key reused".into()))
				};
			}
			current = Some((row.try_get::<String>("tenant")?, notes));
		}
	}
	if total >= MAX_OUTSIDE_VERSIONS {
		return Err(Error::Invalid(
			"A Task can record at most 64 Outside Versions".into(),
		));
	}
	let (tenant, mut notes) = current.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	// Bind the note to its producing attempt in the same transaction.
	// A receiver cannot author the lineage of a different Home.
	let note = if run.is_local(store.deployment.as_str()) {
		use crate::apps::workspaces::repositories::lineage::outputs;
		outputs::record_in(
			&mut *tx,
			&tenant,
			run.task_id,
			Some(run.id),
			&[outputs::Output::outside(input)],
		)
		.await?;
		Note::Plain(input.clone())
	} else {
		Note::Received {
			producer: prior
				.unwrap_or_else(|| AttemptId::for_run(run.id, run.context.completion_attempt)),
			version: input.clone(),
		}
	};
	notes.insert(key.to_owned(), note);
	let value = serde_json::to_value(notes)?;
	crate::database::lock_order::execute_update_for_mode(
		&mut *tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run.id)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		false,
		|update| {
			update
				.value_expr(Alias::new("outside_versions"), Expr::value(value))
				.and_where(Expr::col("task_id").eq(Expr::value(run.task_id)))
				.and_where(Expr::col("home_node").eq(Expr::value(run.home_node.clone())))
				.and_where(Expr::col("id").eq(Expr::value(run.id)));
		},
	)
	.await?;
	Ok(())
}

pub(super) fn ordered_versions(row: &native::Row) -> Result<Vec<OutsideVersion>> {
	let mut notes: Vec<_> = read_notes(row)?.into_iter().collect();
	// Invocation keys begin with run ID, response epoch and call cursor.
	notes.sort_by_key(|(key, _)| {
		let mut parts = key.split(':').skip(1);
		(
			parts.next().and_then(|epoch| epoch.parse::<i64>().ok()),
			parts.next().and_then(|cursor| cursor.parse::<u64>().ok()),
		)
	});
	Ok(notes
		.into_iter()
		.map(|(_, note)| match note {
			Note::Received { version, .. } | Note::Plain(version) => version,
		})
		.collect())
}

impl Store {
	pub(crate) async fn record_outside_version(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run: &Run,
		key: &str,
		input: &OutsideVersion,
	) -> Result<()> {
		self.pool
			.scoped_with(outside, scope, async |tx| {
				record(self, &mut **tx, run, key, input).await
			})
			.await
	}

	pub(crate) async fn outside_versions(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run: &Run,
	) -> Result<Vec<OutsideVersion>> {
		let rows = native::query(
			&Query::select()
				.column(Alias::new("outside_versions"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("task_id").eq(Expr::value(run.task_id)))
				.and_where(Expr::col("home_node").eq(Expr::value(run.home_node.clone())))
				.order_by(Alias::new("created_at"), Order::Asc)
				.order_by(Alias::new("id"), Order::Asc)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(self.pool.in_scope_with(outside, scope))
		.await?;
		let mut versions = Vec::new();
		for row in rows {
			versions.extend(ordered_versions(&row)?);
		}
		Ok(versions)
	}
}

pub(crate) use crate::apps::drives::repository::Deliverables as DriveVersions;

pub(crate) struct Attachment {
	pub path: String,
	pub id: Uuid,
	pub filename: String,
	pub media_type: String,
	pub size: u64,
	pub digest: String,
	/// The Space Base that has the same file, when the Task did not change it.
	pub unchanged_in: Option<crate::apps::workspaces::repositories::lineage::outputs::SpaceBaseAt>,
	pub object: super::capability_objects::SealedObject,
}

pub(crate) async fn stage_attachments(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	pod: &aidash_application::ports::capabilities::pod_operations::PodContext,
	task: Uuid,
	message: Uuid,
	paths: &[String],
) -> Result<Vec<Attachment>> {
	let _slot = store
		.scratch_upload_slots
		.acquire()
		.await
		.map_err(|error| Error::Internal(error.to_string()))?;
	let limits = store
		.pool
		.scoped_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
			super::capacity_limits::effective(&mut **tx, tenant, &store.capacity).await
		})
		.await?;
	limits.check_completion_attachments(paths.len(), 0)?;
	let mut staged = Vec::with_capacity(paths.len());
	let mut total = 0_u64;
	for path in paths {
		aidash_domain::registry::rules::validate_path(path)?;
		let file = attachment_file(outside, pod, path).await?;
		total = total.saturating_add(file.size);
		limits.check_completion_attachments(paths.len(), total)?;
		let id = Uuid::new_v5(&message, path.as_bytes());
		let mut upload = store
			.capabilities
			.stage_object(
				outside,
				&store.pool,
				tenant,
				NewObject {
					area: None,
					kind: "thread_attachment",
					size: file.size,
					grandfather_existing: false,
				},
			)
			.await?;
		let mut offset = 0;
		let mut media_type = "application/octet-stream";
		while offset < file.size {
			let bytes =
				pod_files::read_part_bounded(outside, pod, &file, offset, 64 * 1024).await?;
			if offset == 0 {
				media_type = aidash_domain::provider::detect_image(&bytes).unwrap_or_else(|| {
					if path
						.rsplit_once('.')
						.is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("json"))
					{
						"application/json"
					} else {
						"application/octet-stream"
					}
				});
			}
			upload.write_block(&bytes).await?;
			offset += bytes.len() as u64;
		}
		staged.push(Attachment {
			path: path.clone(),
			id,
			filename: path.rsplit('/').next().unwrap_or(path).to_owned(),
			media_type: media_type.to_owned(),
			size: file.size,
			digest: file.sha256.clone(),
			unchanged_in: None,
			object: upload.seal(outside, Some(&file.sha256)).await?,
		});
	}
	let unchanged = super::task_pods::unchanged(
		outside,
		store,
		tenant,
		task,
		staged
			.iter()
			.map(|file| (file.path.as_str(), file.digest.as_str()))
			.collect(),
	)
	.await?;
	for file in &mut staged {
		file.unchanged_in = unchanged.base_of(&file.path);
	}
	Ok(staged)
}

pub(crate) use pod_files::snapshot_file as attachment_file;
