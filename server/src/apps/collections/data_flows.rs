//! What a Script tool's Run may write, judged by what the server recorded of its
//! reads (#1657 d7, #1868 d16, d17, d19). The rules are in
//! `aidash_domain::app_api::flows`; this loads what they need in the transaction
//! that writes the output.
use super::aidash_audit::{AppSource, app_reads_visible};
use super::service::open_app_access;
use crate::apps::registry::repositories::{data_flows as approvals, script_tools};
use crate::apps::registry::services::script_calls::script_config;
use crate::authorization::{access::Access, identity::SubjectIdentity};
use crate::store::Store;
use crate::{Error, Result};
use aidash_domain::app_api::flows::{
	self, ApprovedFlow, COMPLETE_READ, Coverage, FlowDestination, FlowRead, FlowSource,
};
use aidash_domain::app_api::{AidashDataKind, AppCallerKind, AppCallerScope, DeclaredEffect};
use aidash_domain::nodes::NodeName;
use aidash_domain::registry::EntityRef;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// The flows approved now for the call behind `scope`. None for a caller whose
/// Run or Pod runs anything but its registered tool: an Agent beside the script,
/// an app's server or inline code could read what the script read.
pub(crate) async fn of_caller(
	access: &mut Access,
	scope: &AppCallerScope,
) -> Result<Vec<ApprovedFlow>> {
	let (AppCallerKind::ScriptRun, Some(invocation), Some(node)) =
		(scope.caller_kind, scope.invocation_id, &scope.node)
	else {
		return Ok(Vec::new());
	};
	let tenant = access.identity.tenant.clone();
	let Some(call) = script_tools::get_invocation(&mut **access.tx, &tenant, invocation).await?
	else {
		return Ok(Vec::new());
	};
	if !script_tools::runs_alone(&call) {
		return Ok(Vec::new());
	}
	let tool = EntityRef {
		id: call.tool_id,
		version: call.tool_version,
	};
	let entry = crate::apps::registry::models::Definition::read_in_unlocked(
		&mut **access.tx,
		&tool.id,
		&tool.version,
	)
	.await?
	.ok_or_else(|| Error::NotFound(format!("{}@{}", tool.id, tool.version)))?;
	let declared = script_config(&entry)?.data_flows;
	let flows =
		approvals::approved_flows(&mut **access.tx, &tenant, node, &tool, &declared).await?;
	match call.duty_id {
		Some(duty) if !flows.is_empty() => {
			crate::apps::tenant_apps::reach::within_placement(access, duty, flows).await
		}
		_ => Ok(flows),
	}
}

/// [`open_app_access`] for a request that writes `to`. `None` is an output that
/// no approval can name, which stays free of data from outside the Run's Node.
pub(crate) async fn open_app_output(
	store: &Store,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	to: Option<FlowDestination>,
) -> Result<Access> {
	let mut access = open_app_access(store, identity, scope).await?;
	match require_output(&mut access, scope, to).await {
		Ok(()) => Ok(access),
		Err(error) => access.finish(Err(error)).await,
	}
}

/// Refuses an output that would carry data where no approved flow lets it go.
pub(crate) async fn require_output(
	access: &mut Access,
	scope: &AppCallerScope,
	to: Option<FlowDestination>,
) -> Result<()> {
	let (AppCallerKind::ScriptRun, Some(run), Some(own)) =
		(scope.caller_kind, scope.run_id, &scope.node)
	else {
		return Ok(());
	};
	let tenant = access.identity.tenant.clone();
	let seen = reads_of(&mut **access.tx, &tenant, own, run).await?;
	let Some(to) = to else {
		return flows::require_own_node(own, &seen.reads);
	};
	let approved = of_caller(access, scope).await?;
	let crossed = flows::require_own_node(own, &seen.reads).is_err();
	let coverage =
		if seen.whole || (crossed && approved.iter().any(|flow| flow.needs_everything(&to))) {
			Coverage::Complete {
				read: COMPLETE_READ,
				population: super::aidash_data::local_nodes(access).await?,
			}
		} else {
			Coverage::Visible
		};
	let permit = flows::permit(own, &seen.reads, to, &coverage, &approved)?;
	if !permit.crosses_nodes() && !seen.whole {
		return Ok(());
	}
	// Rights may have changed since the data was read.
	if !app_reads_visible(access, run).await? {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ReadRecheckFailed,
		));
	}
	if seen.whole {
		super::aidash_data::require_every_task(access).await?;
	}
	Ok(())
}

/// Whether `run` read data from outside `own`. Its result, error and log then
/// have nowhere to go.
pub(crate) async fn crossed(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	own: &NodeName,
	run: Uuid,
) -> Result<bool> {
	let seen = reads_of(tx, tenant, own, run).await?;
	Ok(flows::require_own_node(own, &seen.reads).is_err())
}

/// The recorded reads of a Run.
struct Seen {
	reads: Vec<FlowRead>,
	/// The Run asked for the data of the whole Tenant.
	whole: bool,
}

async fn reads_of(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	own: &NodeName,
	run: Uuid,
) -> Result<Seen> {
	let (sql, values) = Query::select()
		.columns(["node", "kind", "source"].map(Alias::new))
		.from(Alias::new("app_run_reads"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.build(PostgresQueryBuilder);
	let mut rows = Vec::new();
	for row in tx
		.fetch_all(&sql, convert_values(values))
		.await
		.map_err(|error| Error::from(reinhardt::core::exception::Error::from(error)))?
	{
		let data = reinhardt::db::orm::QueryRow::from_backend_row(row).data;
		let text = |name: &str| data.get(name).and_then(serde_json::Value::as_str);
		let (Some(kind), Some(source)) = (text("kind"), text("source")) else {
			return Err(Error::Internal("a recorded read names no source".into()));
		};
		rows.push((
			text("node").map(NodeName::parse).transpose()?,
			kind.to_owned(),
			serde_json::from_str(source)?,
		));
	}
	collect(own, rows)
}

fn collect(own: &NodeName, rows: Vec<(Option<NodeName>, String, AppSource)>) -> Result<Seen> {
	let mut whole = false;
	let mut found: BTreeMap<(FlowSource, DeclaredEffect), Reading> = BTreeMap::new();
	for (node, kind, source) in rows {
		let effect = if kind == DeclaredEffect::RecordsRead.to_string() {
			DeclaredEffect::RecordsRead
		} else {
			DeclaredEffect::Aidash(AidashDataKind::parse(&kind)?)
		};
		let from = match (node, &source) {
			(Some(node), _) => FlowSource::Node(node),
			// What the person sees of themselves belongs to no other Node.
			(None, AppSource::Viewer(_)) => FlowSource::Node(own.clone()),
			(None, _) => FlowSource::Tenant,
		};
		let reading = found.entry((from, effect)).or_default();
		match source {
			AppSource::TaskPage {
				list,
				from,
				to,
				total,
			} => {
				whole = true;
				let pages = reading
					.pages
					.entry(list)
					.or_insert((total, BTreeSet::new()));
				pages.1.insert((from, to));
			}
			// Each item of a page is recorded beside it.
			AppSource::Thread(_) => {}
			_ => reading.partial = true,
		}
	}
	Ok(Seen {
		reads: found
			.into_iter()
			.map(|((source, read), reading)| FlowRead {
				complete: reading.is_complete(),
				source,
				read,
			})
			.collect(),
		whole,
	})
}

#[derive(Default)]
struct Reading {
	/// Something was read without asking for all of it.
	partial: bool,
	/// By list: how many items it has, and the ranges that were read.
	pages: BTreeMap<String, (usize, BTreeSet<(usize, usize)>)>,
}

impl Reading {
	/// Whether one unchanged list was read from its first item to its last.
	fn is_complete(&self) -> bool {
		!self.partial
			&& self.pages.values().any(|(total, ranges)| {
				let end = ranges.iter().fold(
					0,
					|end, (from, to)| {
						if *from <= end { end.max(*to) } else { end }
					},
				);
				end >= *total
			})
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	fn own() -> NodeName {
		NodeName::derived("own")
	}
	fn other() -> NodeName {
		NodeName::derived("other")
	}
	fn page(node: NodeName, list: &str, range: (usize, usize), total: usize) -> Row {
		let source = AppSource::TaskPage {
			list: list.into(),
			from: range.0,
			to: range.1,
			total,
		};
		(Some(node), "tasks".into(), source)
	}
	type Row = (Option<NodeName>, String, AppSource);

	#[rstest]
	#[case::one_page(vec![page(own(), "l", (0, 3), 3)], true)]
	#[case::nothing_there(vec![page(own(), "l", (0, 0), 0)], true)]
	#[case::two_pages(vec![page(own(), "l", (2, 3), 3), page(own(), "l", (0, 2), 3)], true)]
	#[case::only_the_last(vec![page(own(), "l", (2, 3), 3)], false)]
	#[case::a_gap(vec![page(own(), "l", (0, 1), 3), page(own(), "l", (2, 3), 3)], false)]
	#[case::the_list_changed(
		vec![page(own(), "l", (0, 2), 3), page(own(), "changed", (2, 3), 3)],
		false
	)]
	#[case::read_again_after_a_change(
		vec![page(own(), "l", (0, 2), 3), page(own(), "changed", (0, 4), 4)],
		true
	)]
	#[case::also_read_without_asking_for_all(
		vec![page(own(), "l", (0, 3), 3), (Some(own()), "tasks".into(), AppSource::Node)],
		false
	)]
	fn a_list_is_complete_once_every_item_was_read(#[case] rows: Vec<Row>, #[case] complete: bool) {
		let seen = collect(&own(), rows).unwrap();
		assert!(seen.whole);
		assert_eq!(seen.reads.len(), 1);
		assert_eq!(seen.reads[0].complete, complete);
	}

	#[test]
	fn each_read_keeps_the_place_it_came_from() {
		let id = Uuid::nil();
		let rows = vec![
			(Some(other()), "records:read".into(), AppSource::Node),
			(None, "settings".into(), AppSource::Viewer("ada".into())),
			(None, "spend".into(), AppSource::Budget(id)),
			(Some(own()), "spend".into(), AppSource::Budget(id)),
		];
		let seen = collect(&own(), rows).unwrap();
		assert!(!seen.whole);
		let spend = DeclaredEffect::Aidash(AidashDataKind::Spend);
		let mut found: Vec<_> = seen.reads.into_iter().map(|r| (r.source, r.read)).collect();
		found.sort();
		let mut expected = vec![
			(FlowSource::Node(other()), DeclaredEffect::RecordsRead),
			(
				FlowSource::Node(own()),
				DeclaredEffect::Aidash(AidashDataKind::Settings),
			),
			(FlowSource::Tenant, spend.clone()),
			(FlowSource::Node(own()), spend),
		];
		expected.sort();
		assert_eq!(found, expected);
		let unknown = vec![(Some(own()), "weather".into(), AppSource::Node)];
		assert!(collect(&own(), unknown).is_err());
	}
}
