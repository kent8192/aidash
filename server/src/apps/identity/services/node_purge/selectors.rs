//! Typed owner predicates. All edges are explicit in classification/node.rs.
use super::*;
use crate::database::classification::node::{Ownership, Root};
use reinhardt::query::{BinOper, IntoIden, SimpleExpr, types::PgBinOper};

pub(super) struct Owners<'a> {
	pub tenant: &'a str,
	pub node: &'a str,
	pub subjects: Vec<String>,
	pub retained_registrations: Vec<String>,
	pub journals: Vec<Uuid>,
	pub home_journals: Vec<Uuid>,
	pub remote_usage: Vec<(Uuid, Uuid)>,
	pub dispatches: Vec<Uuid>,
}

pub(super) fn col(table: &str, name: &str) -> SimpleExpr {
	Expr::col((Alias::new(table), Alias::new(name))).into()
}
pub(super) fn json(expr: SimpleExpr, field: &str) -> SimpleExpr {
	expr.binary(
		BinOper::PgOperator(PgBinOper::JsonGetAsText),
		Expr::value(field).into(),
	)
}
impl Owners<'_> {
	pub fn subject(&self, table: &str, field: &str) -> SimpleExpr {
		strings(col(table, field), &self.subjects)
	}
	pub fn root(&self, table: &str, field: &str, root: Root) -> Result<SimpleExpr> {
		use Root::*;
		let (parent, key) = match root {
			Thread => ("threads", "id"),
			Run => ("task_executions", "id"),
			ModelCall => ("model_calls", "id"),
			Task => ("tasks", "id"),
			Area => ("core_execution_scopes", "id"),
			Request => ("generation_requests", "id"),
			Bank => ("memory_banks", "id"),
			MemoryDocument => ("memory_documents", "id"),
			MemoryDistilledCandidate => ("memory_distilled_candidates", "id"),
			MemoryFactSupersession => ("memory_fact_supersessions", "id"),
			Unit => ("memory_units", "id"),
			Entry => ("semantic_entries", "id"),
			Grant => ("authorization_remote_grants", "id"),
			Admission => ("authorization_remote_admissions", "id"),
			MemoryOperation => ("memory_model_operations", "id"),
			SemanticOperation => ("semantic_remote_operations", "id"),
			RemoteUsage => ("generation_remote_usage", "attempt_id"),
			Observation => ("approval_observations", "id"),
			Message => ("messages", "id"),
			Preview => ("core_previews", "id"),
			LivePreview => ("core_live_previews", "id"),
			Subnode => ("subnodes", "id"),
			ScratchSpace => ("scratch_spaces", "id"),
			Record => ("core_records", "id"),
			Duty => ("duties", "id"),
			Drive => ("drives", "id"),
			DriveJob => ("drive_jobs", "id"),
		};
		Ok(Expr::from(col(table, field))
			.in_subquery(
				Query::select()
					.column(Alias::new(key))
					.from(Alias::new(parent))
					.and_where(self.predicate(parent)?)
					.to_owned(),
			)
			.into())
	}
	pub fn predicate(&self, table: &str) -> Result<SimpleExpr> {
		self.predicate_at(table, table)
	}
	pub fn predicate_at(&self, source: &str, table: &str) -> Result<SimpleExpr> {
		use Ownership::*;
		let predicate = match classification::node::ownership(source)? {
			Shared | Recovery | Audit => return Ok(Expr::value(false).into()),
			Registrations => col(table, "node")
				.eq(Expr::value(self.node))
				.and(strings(col(table, "source_node"), &self.retained_registrations).not()),
			Node(field) => col(table, field).eq(Expr::value(self.node)),
			Subject(field) => self.subject(table, field),
			Link(field, root) => self.root(table, field, root)?,
			Either(first, one, second, other) => self
				.root(table, first, one)?
				.or(self.root(table, second, other)?),
			Approvals => {
				// Capability evidence follows the executing Run, even on a foreign
				// Thread. Generation evidence exists before a Run is created.
				col(table, "approval_type")
					.eq(Expr::value("capability"))
					.and(self.root(table, "run_id", Root::Run)?)
					.or(col(table, "approval_type")
						.eq(Expr::value("generation"))
						.and(self.root(table, "approval", Root::Request)?))
			}
			Areas => {
				// A present Thread always owns its area; subject fallback is only for
				// genuinely absent Threads. home_node/agent_id are never selectors.
				let exists: SimpleExpr = Expr::from(col(table, "thread_id"))
					.in_subquery(
						Query::select()
							.column(Alias::new("id"))
							.from(Alias::new("threads"))
							.and_where(Expr::col("tenant").eq(Expr::value(self.tenant)))
							.to_owned(),
					)
					.into();
				// A receiving Working Area (ADR 0139) is owned by a Home person and keyed by a
				// Thread this Node does not hold, so neither edge above reaches it. It lasts
				// as long as the Node whose Runs use it.
				let received: SimpleExpr = Expr::cust(format!(
					"\"{table}\".\"constraints\" @> '[{{\"kind\":\"remote_home\"}}]'::jsonb"
				))
				.into();
				let used_here: SimpleExpr = Expr::from(col(table, "id"))
					.in_subquery(
						Query::select()
							.column(Alias::new("area_id"))
							.from(Alias::new("core_run_scopes"))
							.and_where(self.root("core_run_scopes", "run_id", Root::Run)?)
							.to_owned(),
					)
					.into();
				self.root(table, "thread_id", Root::Thread)?
					.or(exists.not().and(self.subject(table, "owner")))
					.or(received.and(used_here))
			}
			Records => self
				.root(table, "area_id", Root::Area)?
				.or(col(table, "area_id")
					.is_null()
					.and(col(table, "kind").ne(Expr::value("thread_tombstone")))
					.and(self.subject(table, "owner")))
				.or(col(table, "area_id")
					.is_null()
					.and(col(table, "kind").eq(Expr::value("thread_tombstone")))
					.and(
						Expr::from(json(col(table, "data"), "thread_id")).in_subquery(
							Query::select()
								.expr(Expr::col("id").cast_as(Alias::new("text")))
								.from(Alias::new("threads"))
								.and_where(self.predicate("threads")?)
								.to_owned(),
						),
					)),
			Objects => self
				.root(table, "area_id", Root::Area)?
				.or(Expr::from(col(table, "id")).in_subquery(
					Query::select()
						.column(Alias::new("object_id"))
						.from(Alias::new("channel_attachments"))
						.and_where(self.predicate("channel_attachments")?)
						.and_where(Expr::col("object_id").is_not_null())
						.to_owned(),
				))
				.or(Expr::from(col(table, "id")).in_subquery(
					Query::select()
						.column(Alias::new("wav_object_id"))
						.from(Alias::new("channel_attachments"))
						.and_where(self.predicate("channel_attachments")?)
						.and_where(Expr::col("wav_object_id").is_not_null())
						.to_owned(),
				)),
			CascadeTasks => self.root(table, "thread_id", Root::Thread)?,
			SemanticJournals => ids(col(table, "id"), &self.journals),
			SourceReads => Expr::exists(
				Query::select()
					.expr(Expr::value(1_i32))
					.from(Alias::new("semantic_remote_operations"))
					.and_where(
						col("semantic_remote_operations", "tenant").eq(Expr::value(self.tenant)),
					)
					.and_where(ids(
						col("semantic_remote_operations", "id"),
						&self.home_journals,
					))
					.and_where(
						col("semantic_remote_operations", "grant_id").eq(col(table, "grant_id")),
					)
					.and_where(
						col("semantic_remote_operations", "admission_id")
							.eq(col(table, "admission_id")),
					)
					.to_owned(),
			)
			.into(),
			RemoteUsageRows => {
				let values = self
					.remote_usage
					.iter()
					.map(|(request, attempt)| format!("{request}:{attempt}"))
					.collect::<Vec<_>>();
				strings(
					SimpleExpr::FunctionCall(
						"concat".into_iden(),
						vec![
							col(table, "request_id").cast_as(Alias::new("text")),
							Expr::value(":").into(),
							col(table, "attempt_id").cast_as(Alias::new("text")),
						],
					),
					&values,
				)
			}
			Finalizations => {
				let any = self.root(table, "attempt_id", Root::RemoteUsage)?;
				let other = Expr::exists(
					Query::select()
						.expr(Expr::value(1_i32))
						.from_as(
							Alias::new("generation_remote_usage"),
							Alias::new("other_usage"),
						)
						.and_where(col("other_usage", "tenant").eq(Expr::value(self.tenant)))
						.and_where(col("other_usage", "attempt_id").eq(col(table, "attempt_id")))
						.and_where(not_true(
							self.predicate_at("generation_remote_usage", "other_usage")?,
						))
						.to_owned(),
				);
				any.and(other.not())
			}
			Dispatches => ids(col(table, "attempt_id"), &self.dispatches),
			Event => self
				.root(table, "thread_id", Root::Thread)?
				.or(col(table, "thread_id")
					.is_null()
					.and(col(table, "node").eq(Expr::value(self.node)))),
		};
		Ok(col(table, "tenant")
			.eq(Expr::value(self.tenant))
			.and(predicate))
	}
}

/// CTIDs are local to one locked transaction; a JSON bind avoids PostgreSQL's
/// parameter-count limit. Neither CTIDs nor this snapshot survive a retry.
pub(super) fn ctids(table: &str, ids: &[String]) -> SimpleExpr {
	Expr::from(col(table, "ctid"))
		.in_subquery(
			Query::select()
				.expr(
					SimpleExpr::FunctionCall(
						"jsonb_array_elements_text".into_iden(),
						vec![Expr::value(serde_json::json!(ids)).into()],
					)
					.cast_as(Alias::new("tid")),
				)
				.to_owned(),
		)
		.into()
}

/// SQL's three-valued predicates must treat NULL as unowned/unconfirmed.
pub(super) fn not_true(expr: SimpleExpr) -> SimpleExpr {
	SimpleExpr::FunctionCall(
		"coalesce".into_iden(),
		vec![expr, Expr::value(false).into()],
	)
	.eq(Expr::value(false))
}

/// One JSON bind avoids the PostgreSQL parameter limit for large owner sets.
pub(super) fn ids(expr: SimpleExpr, values: &[Uuid]) -> SimpleExpr {
	list(expr, serde_json::json!(values), "uuid")
}
pub(super) fn strings(expr: SimpleExpr, values: &[String]) -> SimpleExpr {
	list(expr, serde_json::json!(values), "text")
}
fn list(expr: SimpleExpr, values: serde_json::Value, kind: &str) -> SimpleExpr {
	Expr::from(expr)
		.in_subquery(
			Query::select()
				.expr(
					SimpleExpr::FunctionCall(
						"jsonb_array_elements_text".into_iden(),
						vec![Expr::value(values).into()],
					)
					.cast_as(Alias::new(kind)),
				)
				.to_owned(),
		)
		.into()
}
