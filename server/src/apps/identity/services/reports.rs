//! Viewer-scoped reporting projection service implementing the
//! `ReportProjectionReader` application port (ADR 0253 Section 5.6, #1868, #1902).

use crate::{
	Error, Result,
	apps::workspaces::repositories::reports as reports_repo,
	authorization::{
		access::Access,
		identity::{Actor, SubjectIdentity},
	},
	federation::Federation,
};
use aidash_application::ports::reporting::ReportProjectionReader;
use aidash_domain::{
	nodes::NodeName,
	settlement::{ForbiddenReason, ReportSnapshot},
};
use async_trait::async_trait;
use reinhardt::injectable;

#[derive(Clone)]
pub struct ReportsService {
	runtime: Federation,
}

#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> ReportsService {
	ReportsService { runtime }
}

impl ReportsService {
	pub(crate) fn for_actor(&self, actor: Actor) -> Result<ScopedReportReader> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		};
		Ok(ScopedReportReader {
			runtime: self.runtime.clone(),
			identity,
		})
	}

	pub(crate) async fn node_report(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		node: String,
	) -> Result<ReportSnapshot> {
		let node = NodeName::parse(&node)?;
		let reader = self.for_actor(actor)?;
		reader
			.node_report(outside, &node)
			.await
			.map_err(Error::from)
	}
}

pub(crate) struct ScopedReportReader {
	runtime: Federation,
	identity: SubjectIdentity,
}

#[async_trait]
impl ReportProjectionReader for ScopedReportReader {
	async fn node_report(
		&self,
		outside: &mut aidash_application::OutsideTx,
		node: &NodeName,
	) -> aidash_application::Result<ReportSnapshot> {
		let mut access = crate::database::native::Open::with(outside, async |opening| {
			Access::open(&opening, &self.runtime.store, &self.identity).await
		})
		.await?;
		access.lists = true;
		let result = reports_repo::node_report(&mut access, node.clone()).await;
		access.finish(result).await.map_err(Into::into)
	}
}
