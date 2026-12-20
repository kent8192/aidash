//! The Server's Playbook Recall adapter (contract section 8). It borrows one
//! native transaction: a Tenant transaction for a Thread or Duty start, or a
//! Deployment transaction for the Recall route. The Recall itself is
//! Deployment-owned; the Tenant is needed only to resolve a Registry reference
//! to the Marketplace version it came from.
use crate::apps::marketplace::repositories::playbook_recalls;
use aidash_application::Error;
use aidash_application::Result;
use aidash_application::ports::marketplace::{
	PlaybookRecall, PlaybookRecallScope, PublishedPlaybook, RecalledDuty,
};
use aidash_domain::{duties::Halt, registry::EntityRef};
use async_trait::async_trait;

pub struct RecallScope<'a> {
	pub tx: &'a mut crate::database::native::Transaction,
	/// `None` in the Deployment Administrator's Recall route, which names a
	/// package version rather than a Registry reference.
	pub tenant: Option<&'a str>,
}

#[async_trait]
impl PlaybookRecallScope for RecallScope<'_> {
	async fn published_playbook(&mut self, key: &str) -> Result<Option<PublishedPlaybook>> {
		playbook_recalls::published_playbook(&mut *self.tx, key)
			.await
			.map_err(Into::into)
	}

	async fn recall_of(&mut self, reference: &EntityRef) -> Result<Option<PlaybookRecall>> {
		let Some(tenant) = self.tenant else {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		};
		// A Recall of any version the Tenant's entry came from counts.
		for (package_id, version) in
			playbook_recalls::versions_of(&mut *self.tx, tenant, reference).await?
		{
			if let Some(recall) =
				playbook_recalls::read(&mut *self.tx, &package_id, &version).await?
			{
				return Ok(Some(recall));
			}
		}
		Ok(None)
	}

	async fn record_recall(
		&mut self,
		recall: &PlaybookRecall,
		recalled_by: &str,
	) -> Result<(PlaybookRecall, bool)> {
		playbook_recalls::record(&mut *self.tx, recall, recalled_by)
			.await
			.map_err(Into::into)
	}

	async fn duties_starting(&mut self, recall: &PlaybookRecall) -> Result<Vec<RecalledDuty>> {
		playbook_recalls::duties_starting(&mut *self.tx, recall)
			.await
			.map_err(Into::into)
	}

	async fn notice_recall(&mut self, duty: &RecalledDuty, recall: &PlaybookRecall) -> Result<()> {
		let Some(mut stopped) = crate::apps::workspaces::repositories::duties::load(
			&mut *self.tx,
			&duty.tenant,
			duty.id,
			true,
		)
		.await?
		else {
			return Ok(());
		};
		if stopped.definition.playbook.as_ref() != Some(&duty.reference) {
			return Ok(());
		}
		let now = chrono::Utc::now();
		stopped.stop_because(
			Halt::PlaybookUnusable,
			Some(recall.refusal(&duty.reference)),
			now,
		);
		stopped.updated_at = now;
		crate::apps::workspaces::repositories::duties::save(&mut *self.tx, &duty.tenant, &stopped)
			.await?;
		Ok(())
	}
}
