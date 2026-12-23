//! Local, durable move receipts. No Cell-bound login can grant itself ownership.
//! A committed source fence precedes the final snapshot. The destination stays
//! fenced across the Directory commit, including a crash on either side of it.
use super::*;
use crate::database::native;
use reinhardt::query::OnConflict;

const COPIES: &str = "cell_node_copies";
pub(super) struct Move<'a> {
	pub tenant: &'a str,
	pub node: &'a str,
	pub source: &'a str,
	pub target: &'a str,
	pub generation: i64,
}

impl Move<'_> {
	fn key(&self) -> String {
		format!(
			"{:x}",
			Sha256::digest(format!(
				"{}\0{}\0{}\0{}\0{}",
				self.tenant, self.node, self.source, self.target, self.generation
			))
		)
	}
	fn claim(&self) -> SimpleExpr {
		Expr::col("tenant")
			.eq(self.tenant)
			.and(Expr::col("name").eq(self.node))
	}

	pub(super) async fn placement(&self, tx: &mut dyn TransactionExecutor) -> Result<bool> {
		let registered = Query::select()
			.column(Alias::new("name"))
			.from(Alias::new("cell_directory_cells"))
			.and_where(Expr::col("name").eq(self.target))
			.to_owned();
		let claim = Query::select()
			.columns(["cell", "cell_generation"].map(Alias::new))
			.from(Alias::new("node_names"))
			.and_where(self.claim())
			.and_where(Expr::exists(registered))
			.to_owned();
		let row = crate::database::lock_order::query_optional(
			&mut *tx,
			crate::database::lock_order::LockResource::NodeNames,
			vec![crate::database::lock_order::LockKey::Text(
				self.node.to_owned(),
			)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			None,
			claim,
			None,
		)
		.await?
		.ok_or_else(|| Error::Conflict("unknown Node or unregistered target Cell".into()))?;
		let cell: String = row.try_get("cell")?;
		if cell != self.source && cell != self.target {
			return Err(Error::Conflict("Node placement changed".into()));
		}
		let switched = cell == self.target;
		if row.try_get::<i64>("cell_generation")? != self.generation + i64::from(switched) {
			return Err(Error::Conflict("Node placement generation changed".into()));
		}
		Ok(switched)
	}

	pub(super) async fn switch(&self, tx: &mut dyn TransactionExecutor) -> Result<()> {
		let sql = Query::update()
			.table(Alias::new("node_names"))
			.value(Alias::new("cell"), self.target.to_owned())
			.value("cell_generation", self.generation + 1)
			.and_where(Expr::col("cell_generation").eq(self.generation))
			.and_where(self.claim())
			.and_where(Expr::col("cell").eq(self.source))
			.to_string(PostgresQueryBuilder);
		if native::query(&sql).execute(tx).await?.rows_affected() != 1 {
			return Err(Error::Conflict("Node placement changed".into()));
		}
		Ok(())
	}

	pub(super) async fn phase(
		&self,
		tx: &mut dyn TransactionExecutor,
		replaceable: Option<&str>,
	) -> Result<Option<String>> {
		let sql = Query::select()
			.columns(["move_key", "phase"].map(Alias::new))
			.from(Alias::new(COPIES))
			.and_where(Expr::col("tenant").eq(self.tenant))
			.and_where(Expr::col("node").eq(self.node))
			.to_owned();
		let Some(row) = crate::database::lock_order::query_optional(
			tx,
			crate::database::lock_order::LockResource::CellNodeCopies,
			vec![crate::database::lock_order::LockKey::Text(
				self.node.to_owned(),
			)],
			crate::database::lock_order::LockMode::Update,
			None,
			sql,
			None,
		)
		.await?
		else {
			return Ok(None);
		};
		let phase = row.try_get::<String>("phase")?;
		if row.try_get::<String>("move_key")? != self.key() && Some(phase.as_str()) != replaceable {
			return Err(Error::Conflict(
				"a different Node move owns this fence".into(),
			));
		}
		Ok(Some(phase))
	}

	pub(super) async fn save(&self, tx: &mut dyn TransactionExecutor, phase: &str) -> Result<()> {
		let (sql, values) = Query::insert()
			.into_table(Alias::new(COPIES))
			.columns(["tenant", "node", "move_key", "phase"].map(Alias::new))
			.values_panic([
				self.tenant.to_owned(),
				self.node.to_owned(),
				self.key(),
				phase.to_owned(),
			])
			.on_conflict(OnConflict::column(Alias::new("node")).update_columns(
				["move_key", "phase", "home_seen_at", "shared_revision"].map(Alias::new),
			))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Ok(())
	}
}

/// PostgreSQL has no typed trigger DDL in Reinhardt. Compile OLD and NEW
/// ownership with the same Query expressions as the copy. The function runs
/// under a fixed search path and Tenant RLS, with no grants on the receipt
/// table for workers. Both sides of a reassignment must pass the fence.
pub(super) async fn install(tx: &mut dyn TransactionExecutor, owners: &Owners<'_>) -> Result<()> {
	let fresh = Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new(COPIES))
		.and_where(Expr::col("tenant").eq(owners.tenant))
		.and_where(Expr::col("node").eq(owners.node))
		.and_where(Expr::col("phase").eq("active"))
		.and_where(Expr::cust(
			"home_seen_at > clock_timestamp() - interval '5 seconds'",
		))
		.to_string(PostgresQueryBuilder);
	for table in crate::bootstrap::build::current().tables().map(|t| t.name) {
		if selection(table, owners)?.is_none() {
			continue;
		}
		let check = |alias: &str| -> Result<String> {
			let predicate = if table == "nodes" {
				Expr::col((Alias::new(alias), Alias::new("tenant")))
					.eq(owners.tenant)
					.and(Expr::col((Alias::new(alias), Alias::new("name"))).eq(owners.node))
			} else {
				owners.predicate_at(table, alias)?
			};
			Ok(Query::select()
				.expr(predicate)
				.to_string(PostgresQueryBuilder))
		};
		let id = format!(
			"{:x}",
			Sha256::digest(format!("{}\0{}\0{table}", owners.tenant, owners.node))
		);
		let name = format!("cell_fence_{}", &id[..40]);
		let old = check("old")?;
		let new = check("new")?;
		let body = format!("BEGIN
            IF TG_OP <> 'INSERT' AND ({old}) THEN
                IF NOT EXISTS ({fresh}) THEN RAISE EXCEPTION 'Node is fenced or Tenant home is silent' USING ERRCODE='55000'; END IF;
            END IF;
            IF TG_OP <> 'DELETE' AND ({new}) THEN
                IF NOT EXISTS ({fresh}) THEN RAISE EXCEPTION 'Node is fenced or Tenant home is silent' USING ERRCODE='55000'; END IF;
            END IF;
            IF TG_OP='DELETE' THEN RETURN OLD; END IF;
            RETURN NEW;
        END");
		let quoted = body.replace('\'', "''");
		tx.execute(&format!("CREATE OR REPLACE FUNCTION public.{name}() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS '{quoted}'"),vec![]).await?;
		tx.execute(&format!("CREATE OR REPLACE TRIGGER {name} BEFORE INSERT OR UPDATE OR DELETE ON public.{} FOR EACH ROW EXECUTE FUNCTION public.{name}()",stage::identifier(table)),vec![]).await?;
	}
	Ok(())
}
