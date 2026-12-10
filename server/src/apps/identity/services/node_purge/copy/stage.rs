//! Offline snapshot transfer. Source rows are streamed into transaction-local
//! staging on the destination. A single restore statement accommodates FK
//! cycles and self-references. Ordinary business triggers must not re-enqueue
//! already recorded events. Foreign keys, RLS and constraints stay active.
use super::{Owners, selection};
use crate::{Error, Result};
use reinhardt::db::{backends::TransactionExecutor, orm::execution::convert_values};
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};

fn identifier(name: &str) -> String {
	format!("\"{}\"", name.replace('"', "\"\""))
}

pub(super) async fn transfer(
	source: &mut dyn TransactionExecutor,
	target: &mut dyn TransactionExecutor,
	owner: &Owners<'_>,
) -> Result<()> {
	let mut inserts = Vec::new();
	let mut restore_triggers = Vec::new();
	let mut sequences = Vec::new();
	for descriptor in crate::bootstrap::build::current().tables() {
		let table = descriptor.name;
		let Some(predicate) = selection(table, owner)? else {
			continue;
		};
		let name = identifier(table);
		let stage = identifier(&format!("stage_{table}"));
		let (sql, values) = Query::select()
			.expr_as(
				Expr::cust(format!("to_jsonb({name})::text")),
				Alias::new("payload"),
			)
			.from(Alias::new(table))
			.and_where(predicate)
			.build(PostgresQueryBuilder);
		source
			.execute(
				&format!("DECLARE cell_copy NO SCROLL CURSOR FOR {sql}"),
				convert_values(values),
			)
			.await?;
		let mut nonempty = false;
		loop {
			let page = source
				.fetch_all("FETCH FORWARD 64 FROM cell_copy", vec![])
				.await?;
			if page.is_empty() {
				break;
			}
			if !nonempty {
				target
					.execute(
						&format!(
							"CREATE TEMP TABLE {stage} (payload text NOT NULL) ON COMMIT DROP"
						),
						vec![],
					)
					.await?;
				nonempty = true;
			}
			let mut append = Query::insert();
			append
				.into_table(Alias::new(format!("stage_{table}")))
				.columns([Alias::new("payload")]);
			for row in page {
				let payload = row
					.get::<String>("payload")
					.map_err(reinhardt::core::exception::Error::from)?;
				append.values_panic([payload]);
			}
			let (sql, values) = append.build(PostgresQueryBuilder);
			target.execute(&sql, convert_values(values)).await?;
		}
		source.execute("CLOSE cell_copy", vec![]).await?;
		if !nonempty {
			continue;
		}
		// Operator-only restore DDL. Lock before inspecting trigger modes, so
		// restoring the exact original modes is race-free and transactional.
		target
			.execute(
				&format!("LOCK TABLE public.{name} IN ACCESS EXCLUSIVE MODE"),
				vec![],
			)
			.await?;
		let catalog = format!(
			"SELECT tgname::text AS trigger FROM pg_trigger WHERE tgrelid='public.{name}'::regclass AND NOT tgisinternal AND tgenabled='O' AND tgname <> 'atomic_write_guard'"
		);
		for row in target.fetch_all(&catalog, vec![]).await? {
			let trigger = identifier(
				&row.get::<String>("trigger")
					.map_err(reinhardt::core::exception::Error::from)?,
			);
			target
				.execute(
					&format!("ALTER TABLE public.{name} DISABLE TRIGGER {trigger}"),
					vec![],
				)
				.await?;
			restore_triggers.push(format!(
				"ALTER TABLE public.{name} ENABLE TRIGGER {trigger}"
			));
		}
		let catalog = format!(
			"SELECT attname::text AS col, pg_get_serial_sequence('public.{name}', attname) AS seq FROM pg_attribute WHERE attrelid='public.{name}'::regclass AND attnum>0 AND NOT attisdropped AND attgenerated='' ORDER BY attnum"
		);
		let mut cols = Vec::new();
		for row in target.fetch_all(&catalog, vec![]).await? {
			let col = identifier(
				&row.get::<String>("col")
					.map_err(reinhardt::core::exception::Error::from)?,
			);
			if let Some(seq) =
				reinhardt::db::orm::QueryRow::from_backend_row(row).get::<String>("seq")
			{
				sequences.push((name.clone(), col.clone(), seq));
			}
			cols.push(col);
		}
		// A data-modifying CTE and jsonb_populate_record preserve native
		// PostgreSQL types. Reinhardt has no bulk restore operation.
		inserts.push(format!("{stage} AS (INSERT INTO public.{name} ({cols}) OVERRIDING SYSTEM VALUE SELECT {selected} FROM pg_temp.{stage} s CROSS JOIN LATERAL jsonb_populate_record(NULL::public.{name}, s.payload::jsonb) r)",cols=cols.join(","),selected=cols.iter().map(|c| format!("r.{c}")).collect::<Vec<_>>().join(",")));
	}
	if inserts.is_empty() {
		return Err(Error::NotFound("source Node".into()));
	}
	target
		.execute(&format!("WITH {} SELECT 1", inserts.join(", ")), vec![])
		.await?;
	target
		.execute("SET CONSTRAINTS ALL IMMEDIATE", vec![])
		.await?;
	for ddl in restore_triggers {
		target.execute(&ddl, vec![]).await?;
	}
	for (table, col, seq) in sequences {
		// pg_get_serial_sequence returns a server-quoted relation. Never lower
		// either sequence high-water mark, even if old rows have been purged.
		let last = format!("SELECT last_value::bigint AS value FROM {seq}");
		let source_high = source
			.fetch_one(&last, vec![])
			.await?
			.get::<i64>("value")
			.map_err(reinhardt::core::exception::Error::from)?;
		let sql = format!(
			"SELECT greatest((SELECT last_value FROM {seq}), max({col}))::bigint AS value FROM public.{table}"
		);
		let target_high = target
			.fetch_one(&sql, vec![])
			.await?
			.get::<i64>("value")
			.map_err(reinhardt::core::exception::Error::from)?;
		let next = source_high
			.max(target_high)
			.checked_add(1)
			.ok_or_else(|| Error::Conflict("Cell sequence exhausted".into()))?;
		target
			.execute(&format!("ALTER SEQUENCE {seq} RESTART WITH {next}"), vec![])
			.await?;
	}
	Ok(())
}
