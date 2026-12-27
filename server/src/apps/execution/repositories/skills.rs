//! Native skill storage retains row locks, immutable objects and the current Run scope.
use super::{
	capability_records::{domain, native},
	files::Scope,
};
use crate::apps::execution::capabilities::{
	serializers::contracts::FileEntry,
	services::{records, sessions},
};

use aidash_application::{Error, Result, ports::capabilities::skills::SkillScope};
use aidash_domain::{
	RunMetadata,
	capabilities::{operations::MountedFile, records::Record},
};
use async_trait::async_trait;

use serde_json::Value;
use uuid::Uuid;
fn missing() -> Error {
	Error::Internal("skill repository scope invariant".into())
}
#[async_trait]
impl SkillScope for Scope<'_> {
	async fn read_skill_file(&mut self, file: &MountedFile) -> Result<Vec<u8>> {
		self.store
			.ok_or_else(missing)?
			.capabilities
			.read(self.access, &FileEntry::from(file.clone()))
			.await
			.map_err(Into::into)
	}
	async fn put_skill(&mut self, area: Uuid, bytes: &[u8]) -> Result<(Uuid, String)> {
		self.store
			.ok_or_else(missing)?
			.capabilities
			.put(self.access, Some(area), "skill", bytes)
			.await
			.map_err(Into::into)
	}
	async fn skill_record(&mut self, run: Uuid) -> Result<Record> {
		records::get(self.access, run, "skills")
			.await
			.map(domain)
			.map_err(Into::into)
	}
	async fn insert_skills(&mut self, run: Uuid, area: Uuid, data: Value) -> Result<()> {
		records::insert(self.access, run, Some(area), "skills", "pinned", data, None)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
	async fn update_skills(&mut self, record: &mut Record) -> Result<()> {
		let mut row = native(record);
		let result = records::update(self.access, &mut row).await;
		*record = domain(row);
		result.map_err(Into::into)
	}
	async fn context_authority(&mut self, run: &RunMetadata) -> Result<()> {
		let current = self.run.ok_or_else(missing)?;
		if current.id != run.id {
			return Err(missing());
		};
		sessions::context_authority(self.access, current)
			.await
			.map_err(Into::into)
	}
}
