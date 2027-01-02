//! Workspace image approvals, all-engine image pinning, withdrawal settlement, and
//! automatic successor resumption (ADR 0295 IM4-IM46, IN15-IN19).

use super::*;
use aidash_domain::audit::{AuditAction, AuditActor, AuditEvent};
use aidash_domain::custom_image::{
	Architecture, ImageApproval, ImageChoice, ImageStanding, ImageUse, PinnedImage, ReplacedImage,
	TenantImage, Withdrawal, WithdrawalKind, standing,
};
use aidash_domain::dependency_policy::Decision;
use aidash_domain::notice::{Notice, NoticeKind};
use aidash_domain::run_environment::ImageIdentity;
use aidash_domain::task::specialist::BaseImage;
use aidash_domain::{EnvironmentEvent, NoticePriority, RunPhase, WaitReason};
use serde::{Deserialize, Serialize};
use serde_json::{Map, json};
use std::collections::BTreeSet;
use uuid::Uuid;

pub const PINNED_IMAGE_KEY: &str = "execution_pinned_image";
pub const LEGACY_IMAGE_KEY: &str = "execution_image";
pub const WAIT_IMAGE_REVOKED_PREFIX: &str = "image_revoked:";
pub const WAIT_IMAGE_MALWARE_PREFIX: &str = "image_malware:";
pub const WAIT_IMAGE_CHECK_PREFIX: &str = "image_check:";

/// Selectable image entry exposed to Workspace members for Agent/Task creation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectableImage {
	pub kind: String,
	pub choice: ImageChoice,
	pub id: Option<Uuid>,
	pub name: String,
	pub digest: String,
	pub architectures: Vec<Architecture>,
	pub has_python: bool,
	pub finding_count: usize,
}

fn wait_revoked(run: RunId) -> String {
	format!("{WAIT_IMAGE_REVOKED_PREFIX}{run}")
}

fn wait_malware(run: RunId) -> String {
	format!("{WAIT_IMAGE_MALWARE_PREFIX}{run}")
}

fn wait_check(run: RunId) -> String {
	format!("{WAIT_IMAGE_CHECK_PREFIX}{run}")
}

fn extract_digest(reference: &str) -> String {
	reference
		.split_once("@sha256:")
		.map(|(_, hex)| format!("sha256:{hex}"))
		.unwrap_or_else(|| reference.to_owned())
}

impl TaskState {
	pub fn pinned_image(&self, run: RunId) -> Result<Option<PinnedImage>> {
		self.kept(run, PINNED_IMAGE_KEY)
	}

	pub fn keep_pinned_image(&mut self, run: RunId, pinned: &PinnedImage) -> Result<()> {
		self.keep(run, PINNED_IMAGE_KEY, pinned)?;
		self.keep(run, LEGACY_IMAGE_KEY, &pinned.reference)?;
		if let Some(row) = self.runs.get_mut(&run) {
			row.image_digest = Some(pinned.digest.clone());
		}
		Ok(())
	}

	pub fn is_image_revoked_wait(&self, run: RunId) -> bool {
		self.wait_keys
			.get(&run)
			.is_some_and(|k| k == &wait_revoked(run))
	}

	pub fn is_image_malware_wait(&self, run: RunId) -> bool {
		self.wait_keys
			.get(&run)
			.is_some_and(|k| k == &wait_malware(run))
	}

	pub fn is_image_check_wait(&self, run: RunId) -> bool {
		self.wait_keys
			.get(&run)
			.is_some_and(|k| k == &wait_check(run))
	}
}

impl WorkspaceState {
	/// Approve an exact custom image digest for this Workspace (`IM22`-`IM28`).
	/// Requires both Workspace access and Tenant administration, honors `separate_image_approver`,
	/// and requires acknowledging every active High/Unknown finding ID when decision is `ApprovalRequired`.
	pub fn approve_image(
		&mut self,
		person: IdentityId,
		image_id: Uuid,
		digest: &str,
		acknowledge: BTreeSet<String>,
		actor: AuditActor,
		now: DateTime<Utc>,
	) -> Result<ImageApproval> {
		self.access(person)?;
		self.tenant_access(person)?
			.require_administrator(self.tenant.id)?;
		if !self.registry.dependencies.deployment.custom_images {
			return Err(Error::Invalid(
				"Custom images are disabled by Deployment policy".into(),
			));
		}
		if let Err(reason) = &self.registry.image_settings.enabled {
			return Err(Error::Unavailable(format!(
				"Custom images are disabled here: {reason}"
			)));
		}
		let image = self
			.registry
			.images
			.get(&image_id)
			.ok_or_else(|| Error::NotFound("Image".into()))?;
		if image.removed_at.is_some() {
			return Err(Error::Conflict("Removed image cannot be approved".into()));
		}
		if self.tenant.separate_image_approver && image.registered_by == person {
			return Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed));
		}
		let current_digest = image
			.digest
			.as_deref()
			.ok_or_else(|| Error::Conflict("Image import has not resolved a digest yet".into()))?;
		if current_digest != digest {
			return Err(Error::Conflict(format!(
				"Digest mismatch: image is pinned to {current_digest}, request named {digest}"
			)));
		}
		let deployment_withdrawal = self.withdrawal_for_image(image);
		if let Some(w) = deployment_withdrawal.as_ref().or(image.withdrawal.as_ref()) {
			return Err(Error::Conflict(format!(
				"Image digest is withdrawn ({}): {}",
				w.kind, w.reason
			)));
		}
		let decision = image.decision.as_ref().ok_or_else(|| {
			Error::Conflict("Image inspection must complete before approval".into())
		})?;
		if now >= decision.valid_until {
			return Err(Error::Conflict(
				"Image inspection evidence is stale; refresh before approval".into(),
			));
		}
		match decision.decision {
			Decision::RejectMalware => {
				return Err(Error::Conflict(
					"Malware detected: image cannot be approved".into(),
				));
			}
			Decision::Block => {
				return Err(Error::Conflict(
					"Image is blocked by dependency policy and cannot be approved".into(),
				));
			}
			Decision::ApprovalRequired => {
				let missing: Vec<_> = decision
					.high_ids
					.difference(&acknowledge)
					.cloned()
					.collect();
				if !missing.is_empty() {
					return Err(Error::Conflict(format!(
						"Approving this image requires acknowledging all High findings: {}",
						missing.join(", ")
					)));
				}
			}
			Decision::Allow => {}
		}

		let approval = ImageApproval {
			workspace_id: self.workspace.id,
			tenant_id: self.tenant.id,
			image_id,
			digest: current_digest.to_owned(),
			approved_by: person,
			acknowledged: acknowledge.clone(),
			approved_at: now,
			withdrawn_at: None,
		};
		let event = AuditEvent::record(
			self.tenant.id,
			Some(self.workspace.id),
			actor,
			AuditAction::ImageApproved,
			json!({ "kind": "image", "id": image_id, "name": image.name, "digest": current_digest }),
			Map::from_iter([("acknowledged".into(), json!(acknowledge))]),
			now,
		)?;
		self.image_approvals.insert(image_id, approval.clone());
		self.audit.push(event);
		Ok(approval)
	}

	/// Withdraw an existing Workspace image approval. Blocks new Runs only; existing pinned Runs continue.
	pub fn withdraw_image_approval(
		&mut self,
		person: IdentityId,
		image_id: Uuid,
		actor: AuditActor,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.access(person)?;
		self.tenant_access(person)?
			.require_administrator(self.tenant.id)?;
		let approval = self
			.image_approvals
			.get_mut(&image_id)
			.ok_or_else(|| Error::NotFound("Image approval".into()))?;
		if approval.withdrawn_at.is_some() {
			return Ok(());
		}
		approval.withdrawn_at = Some(now);
		let digest = approval.digest.clone();
		let event = AuditEvent::record(
			self.tenant.id,
			Some(self.workspace.id),
			actor,
			AuditAction::ImageApprovalWithdrawn,
			json!({ "kind": "image", "id": image_id, "digest": digest }),
			Map::new(),
			now,
		)?;
		self.audit.push(event);
		Ok(())
	}

	fn withdrawal_for_digest(&self, digest: &str) -> Option<&Withdrawal> {
		self.registry.withdrawn_digests.get(digest)
	}

	fn withdrawal_for_image(&self, image: &TenantImage) -> Option<Withdrawal> {
		let mut found = image.withdrawal.clone();
		for digest in image
			.digest
			.iter()
			.chain(image.stored_reference.as_deref().map(extract_digest).iter())
		{
			if let Some(dep) = self.withdrawal_for_digest(digest) {
				found = match found {
					Some(cur)
						if cur.kind == WithdrawalKind::Malware
							|| (dep.kind != WithdrawalKind::Malware
								&& cur.kind == WithdrawalKind::Emergency) =>
					{
						Some(cur)
					}
					_ => Some(dep.clone()),
				};
			}
		}
		found
	}

	fn withdrawal_for_pinned(&self, pinned: &PinnedImage) -> Option<Withdrawal> {
		let mut found = self.withdrawal_for_digest(&pinned.digest).cloned();
		let stored_digest = extract_digest(&pinned.reference);
		if let Some(dep) = self.withdrawal_for_digest(&stored_digest) {
			found = Some(match found {
				Some(cur) if cur.kind == WithdrawalKind::Malware => cur,
				_ => dep.clone(),
			});
		}
		if let Some(image_id) = pinned.image_id
			&& let Some(image) = self.registry.images.get(&image_id)
			&& let Some(w) = self.withdrawal_for_image(image)
		{
			found = Some(match found {
				Some(cur) if cur.kind == WithdrawalKind::Malware => cur,
				_ => w,
			});
		}
		found
	}

	/// Effective image choice for a Task + Agent pair, falling back to `base`.
	pub fn image_choice(task: &TaskState, agent: Option<&ImageChoice>) -> ImageChoice {
		task.available
			.base_image
			.clone()
			.or_else(|| agent.cloned())
			.unwrap_or_default()
	}

	/// Resolve an `ImageChoice` to a usable, digest-pinned [`PinnedImage`] for a new Run.
	pub fn resolve_image(&self, choice: &ImageChoice, now: DateTime<Utc>) -> Result<PinnedImage> {
		match choice {
			ImageChoice::Official(variant) => {
				let reference = self
					.registry
					.image_settings
					.official_reference(*variant)
					.ok_or_else(|| {
						Error::Invalid(format!("The {variant:?} image is not configured"))
					})?;
				let digest = extract_digest(reference);
				if let Some(w) = self.withdrawal_for_digest(&digest) {
					return Err(Error::Refused(format!(
						"image_withdrawn:{}: {}",
						w.kind, w.reason
					)));
				}
				Ok(PinnedImage {
					choice: choice.clone(),
					image_id: None,
					reference: reference.to_owned(),
					digest,
					architectures: vec![Architecture::Amd64, Architecture::Arm64],
					has_python: true,
					pinned_at: now,
					replaced: None,
					stopped_at: None,
				})
			}
			ImageChoice::Custom(name) => {
				if !self.registry.dependencies.deployment.custom_images {
					return Err(Error::Invalid(
						"Custom images are disabled by Deployment policy".into(),
					));
				}
				if let Err(reason) = &self.registry.image_settings.enabled {
					return Err(Error::Unavailable(format!(
						"Custom images are disabled here: {reason}"
					)));
				}
				// Find newest usable version of `name` approved for this Workspace.
				let mut candidates: Vec<&TenantImage> = self
					.registry
					.images
					.values()
					.filter(|img| img.name == *name && img.removed_at.is_none())
					.collect();
				candidates.sort_by_key(|img| std::cmp::Reverse((img.created_at, img.id)));
				if candidates.is_empty() {
					return Err(Error::NotFound(format!("Custom image custom/{name}")));
				}
				let mut last_problem =
					format!("Custom image custom/{name} is not approved for this Workspace");
				for img in candidates {
					let approval = self.image_approvals.get(&img.id);
					let dep_withdrawal = self.withdrawal_for_image(img);
					let is_dormant =
						img.is_dormant(now, self.registry.image_settings.dormant_days, false);
					match standing(
						img,
						approval,
						dep_withdrawal.as_ref(),
						is_dormant,
						ImageUse::NewRun,
						now,
					) {
						ImageStanding::Usable => {
							let Some(digest) = img.digest.clone() else {
								continue;
							};
							let Some(reference) = img.stored_reference.clone() else {
								continue;
							};
							return Ok(PinnedImage {
								choice: choice.clone(),
								image_id: Some(img.id),
								reference,
								digest,
								architectures: img.architectures(),
								has_python: img.has_python(),
								pinned_at: now,
								replaced: None,
								stopped_at: None,
							});
						}
						ImageStanding::NeedsEvaluation => {
							last_problem = format!(
								"Custom image custom/{name} requires fresh inspection before use"
							);
						}
						ImageStanding::NeedsAcknowledgement { high_ids } => {
							last_problem = format!(
								"Custom image custom/{name} has unacknowledged High findings: {}",
								high_ids.into_iter().collect::<Vec<_>>().join(", ")
							);
						}
						ImageStanding::Blocked { reason } => {
							last_problem = format!("Custom image custom/{name}: {reason}");
						}
						ImageStanding::Withdrawn { withdrawal } => {
							last_problem = format!(
								"Custom image custom/{name} is withdrawn ({}): {}",
								withdrawal.kind, withdrawal.reason
							);
						}
					}
				}
				Err(Error::Invalid(last_problem))
			}
		}
	}

	/// List official variants and Workspace-approved usable custom images (`UI40`).
	pub fn selectable_images(&self, now: DateTime<Utc>) -> Vec<SelectableImage> {
		let mut out = Vec::new();
		for variant in [
			BaseImage::Base,
			BaseImage::Office,
			BaseImage::Browser,
			BaseImage::DataScience,
		] {
			if let Some(reference) = self.registry.image_settings.official_reference(variant) {
				let digest = extract_digest(reference);
				if self.withdrawal_for_digest(&digest).is_some() {
					continue;
				}
				out.push(SelectableImage {
					kind: "official".into(),
					choice: ImageChoice::Official(variant),
					id: None,
					name: match variant {
						BaseImage::Base => "Base".into(),
						BaseImage::Office => "Office".into(),
						BaseImage::Browser => "Browser".into(),
						BaseImage::DataScience => "Data Science".into(),
					},
					digest,
					architectures: vec![Architecture::Amd64, Architecture::Arm64],
					has_python: true,
					finding_count: 0,
				});
			}
		}
		if self.registry.dependencies.deployment.custom_images
			&& self.registry.image_settings.enabled.is_ok()
		{
			let mut newest_by_name: BTreeMap<String, &TenantImage> = BTreeMap::new();
			for img in self.registry.images.values() {
				if img.removed_at.is_some() {
					continue;
				}
				let approval = self.image_approvals.get(&img.id);
				let dep_withdrawal = self.withdrawal_for_image(img);
				if standing(
					img,
					approval,
					dep_withdrawal.as_ref(),
					false,
					ImageUse::NewRun,
					now,
				) != ImageStanding::Usable
				{
					continue;
				}
				let key = img.name.as_str().to_owned();
				if newest_by_name
					.get(&key)
					.is_none_or(|other| other.created_at < img.created_at)
				{
					newest_by_name.insert(key, img);
				}
			}
			for img in newest_by_name.into_values() {
				if let Some(digest) = img.digest.clone() {
					out.push(SelectableImage {
						kind: "custom".into(),
						choice: ImageChoice::Custom(img.name.clone()),
						id: Some(img.id),
						name: img.name.as_str().to_owned(),
						digest,
						architectures: img.architectures(),
						has_python: img.has_python(),
						finding_count: img.decision.as_ref().map_or(0, |d| d.findings.len()),
					});
				}
			}
		}
		out
	}

	/// Validate new Tasks' image selections and pin resolved digests on every newly leased Run
	/// across BOTH internal models and external ACP harnesses (`IM4`, `IM5`, `IM7`).
	pub fn pin_images(&mut self, before: &WorkspaceState, now: DateTime<Utc>) -> Result<()> {
		if self.registry.image_settings.official.is_empty()
			&& self.registry.image_settings.default_official.is_none()
		{
			return Ok(());
		}
		let mut pins = Vec::new();
		for (&task_id, task) in &self.tasks {
			if !before.tasks.contains_key(&task_id) {
				for agent_ref in &task.agents {
					if let Some(agent) = self.registry.agents.get(agent_ref) {
						let choice =
							Self::image_choice(task, agent.definition.uses.base_image.as_ref());
						self.resolve_image(&choice, now)?;
					}
				}
			}
			for run in task.runs.values() {
				if run.phase != RunPhase::Running
					|| before
						.tasks
						.get(&task_id)
						.and_then(|old| old.runs.get(&run.id))
						.is_some_and(|old| old.execution_generation == run.execution_generation)
					|| task.pinned_image(run.id)?.is_some()
				{
					continue;
				}
				let Ok(definition) = self.definition(run) else {
					continue;
				};
				let choice = Self::image_choice(task, definition.agent.uses.base_image.as_ref());
				let pinned = self.resolve_image(&choice, now)?;
				pins.push((task_id, run.id, pinned));
			}
		}
		for (task_id, run_id, pinned) in pins {
			let reference = pinned.reference.clone();
			self.task_mut(task_id)?.keep_pinned_image(run_id, &pinned)?;
			self.pin_run_image(task_id, run_id, &reference, now)?;
		}
		Ok(())
	}

	/// Hold any live Run whose pinned digest has been withdrawn (Emergency, Malware, or Retired
	/// past its grace period) and wake eligible `image_revoked:` / `image_check:` waits (`IM33`-`IM35`).
	pub fn settle_images(&mut self, now: DateTime<Utc>) -> Result<()> {
		let mut actions: Vec<(TaskId, RunId, Withdrawal)> = Vec::new();
		for (&task_id, task) in &self.tasks {
			for (&run_id, run) in &task.runs {
				if run.phase.has_ended() {
					continue;
				}
				let Some(pinned) = task.pinned_image(run_id)? else {
					continue;
				};
				let Some(withdrawal) = self.withdrawal_for_pinned(&pinned) else {
					continue;
				};
				if !withdrawal.stops_runs(now) {
					continue;
				}
				let already_held = match withdrawal.kind {
					WithdrawalKind::Malware => task.is_image_malware_wait(run_id),
					WithdrawalKind::Emergency | WithdrawalKind::Retired => {
						task.is_image_revoked_wait(run_id) || task.is_image_malware_wait(run_id)
					}
				};
				if !already_held {
					actions.push((task_id, run_id, withdrawal));
				}
			}
		}

		for (task_id, run_id, withdrawal) in actions {
			let is_malware = withdrawal.kind == WithdrawalKind::Malware;
			let task = self.task_mut(task_id)?;
			let run = task.runs.get_mut(&run_id).ok_or_else(|| missing("Run"))?;
			if matches!(run.phase, RunPhase::Ready | RunPhase::Running) {
				run.hold(now);
			} else if !run.phase.has_ended() {
				// Already waiting for person/operation/peer: revoke grants and keep/record image wait.
				run.phase = RunPhase::WaitingForOperation;
				run.wait_reason = Some(WaitReason::ExternalOperation);
			}
			crate::egress::revoke_stale(&mut task.grants, run, now);
			task.wait_keys.insert(
				run_id,
				if is_malware {
					wait_malware(run_id)
				} else {
					wait_revoked(run_id)
				},
			);
			task.retry_waits.remove(&run_id);
			if let Some(mut pinned) = task.pinned_image(run_id)? {
				pinned.stopped_at = None;
				task.keep_pinned_image(run_id, &pinned)?;
			}
			if is_malware {
				task.clear_settling(run_id);
				let _ = task.set_stop_checkpoint_retained(run_id, false);
				let mut ledger = task.scratch_ledger(run_id)?;
				ledger.quarantine(&withdrawal.reason);
				task.keep(run_id, "scratch_ledger", &ledger)?;
			}
			task.update_environment(run_id, |env| {
				if let Some(img) = &mut env.base_image {
					img.standing = Some(if is_malware {
						"malware".into()
					} else {
						withdrawal.kind.as_str().to_owned()
					});
					img.grace_until = withdrawal.grace_until;
				}
			})?;
		}

		self.wake_image_waits(now)
	}

	/// Mark that a withdrawn Run's old Pod has been confirmed stopped/discarded so eligible
	/// non-malware waits can resume on an approved successor (`IM34`).
	pub fn mark_image_pod_stopped(
		&mut self,
		task_id: TaskId,
		run_id: RunId,
		now: DateTime<Utc>,
	) -> Result<()> {
		let task = self.task_mut(task_id)?;
		if let Some(mut pinned) = task.pinned_image(run_id)? {
			pinned.stopped_at = Some(now);
			task.keep_pinned_image(run_id, &pinned)?;
		}
		self.wake_image_waits(now)
	}

	/// Whether an image wait (`image_revoked:` or `image_check:`) is ready to resume.
	/// `image_malware:` NEVER resolves automatically (`IM35`).
	pub(super) fn image_wait_is_over(
		&self,
		state: &TaskState,
		run: &TaskRun,
		now: DateTime<Utc>,
	) -> Option<DateTime<Utc>> {
		if run.phase != RunPhase::WaitingForOperation {
			return None;
		}
		if state.is_image_malware_wait(run.id) {
			return None;
		}
		if state.is_image_revoked_wait(run.id) {
			let pinned = state.pinned_image(run.id).ok()??;
			pinned.stopped_at?;
			let ledger = state.scratch_ledger(run.id).ok()?;
			if ledger.is_quarantined() || !ledger.is_recovery_verified() {
				return None;
			}
			let successor = self.resolve_image(&pinned.choice, now).ok()?;
			if successor.digest == pinned.digest {
				return None;
			}
			return Some(run.last_progress_at);
		}
		if state.is_image_check_wait(run.id) {
			let definition = self.definition(run).ok()?;
			let choice = Self::image_choice(state, definition.agent.uses.base_image.as_ref());
			self.resolve_image(&choice, now).ok()?;
			return Some(run.last_progress_at);
		}
		None
	}

	/// Wake Runs waiting on `image_revoked:{run}` (replacing their pinned image and delivering
	/// a High-priority `ImageReplaced` notice) or `image_check:{run}`.
	pub fn wake_image_waits(&mut self, now: DateTime<Utc>) -> Result<()> {
		let mut revoked_wakes: Vec<(TaskId, RunId, PinnedImage, PinnedImage, String)> = Vec::new();
		let mut check_wakes: Vec<(TaskId, RunId)> = Vec::new();

		for (&task_id, state) in &self.tasks {
			if !state.task.status.is_open() {
				continue;
			}
			for (&run_id, run) in &state.runs {
				if self.image_wait_is_over(state, run, now).is_none() {
					continue;
				}
				if state.is_image_revoked_wait(run_id) {
					if let Some(old_pin) = state.pinned_image(run_id)?
						&& let Ok(new_pin) = self.resolve_image(&old_pin.choice, now)
					{
						let reason = self
							.withdrawal_for_pinned(&old_pin)
							.map(|w| w.reason)
							.unwrap_or_else(|| "base image revoked".into());
						revoked_wakes.push((task_id, run_id, old_pin, new_pin, reason));
					}
				} else if state.is_image_check_wait(run_id) {
					check_wakes.push((task_id, run_id));
				}
			}
		}

		for (task_id, run_id, old_pin, mut new_pin, reason) in revoked_wakes {
			new_pin.replaced = Some(ReplacedImage {
				digest: old_pin.digest.clone(),
				reason: reason.clone(),
				at: now,
			});
			let from_identity = ImageIdentity::from_reference(&old_pin.reference);
			let mut to_identity = ImageIdentity::from_reference(&new_pin.reference);
			to_identity.replaced_reason = Some(reason.clone());
			{
				let task = self.task_mut(task_id)?;
				task.keep_pinned_image(run_id, &new_pin)?;
				task.update_environment(run_id, |env| {
					env.base_image = Some(to_identity.clone());
					env.image_replaced_at = Some(now);
				})?;
				let mut notice = Notice::new(
					Uuid::now_v7().into(),
					NoticeKind::ImageReplaced {
						from_digest: old_pin.digest.clone(),
						to_digest: new_pin.digest.clone(),
						image: new_pin.choice.clone(),
						reason: reason.clone(),
					},
					now,
				);
				notice.priority = NoticePriority::High;
				if let Some(inbox) = task.inboxes.get_mut(&run_id) {
					inbox.receive(notice);
				}
				task.wake(run_id, now)?;
			}
			self.record_activity(
				task_id,
				run_id,
				EnvironmentEvent::ImageReplaced {
					from: from_identity,
					to: to_identity,
					reason,
				}
				.to_new_activity(now),
			)?;
		}

		for (task_id, run_id) in check_wakes {
			self.task_mut(task_id)?.wake(run_id, now)?;
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::images::NewImage;
	use crate::registry::ImageSettings;
	use crate::test_support::{add_person, in_tenant, participants};
	use aidash_domain::TenantRole;
	use aidash_domain::custom_image::{Architecture, ImageName, ImagePlatform};
	use aidash_domain::dependency_policy::{
		Decision, Evaluation, Finding, FindingReason, Origin, Rule, Severity,
	};
	use chrono::Duration;

	fn setup_custom_image(
		state: &mut WorkspaceState,
		registrar: IdentityId,
		name: &str,
		digest_char: char,
		decision: Decision,
		high_ids: BTreeSet<String>,
		now: DateTime<Utc>,
	) -> (Uuid, String) {
		let digest = format!("sha256:{}", digest_char.to_string().repeat(64));
		let mut id = Uuid::nil();
		in_tenant(state, now, |tenant| {
			tenant.registry.image_settings = ImageSettings {
				enabled: Ok(()),
				official: BTreeMap::from([(
					BaseImage::Base,
					format!("ghcr.io/aidash/base@sha256:{}", "1".repeat(64)),
				)]),
				..ImageSettings::default()
			};
			id = tenant.register_image(
				registrar,
				NewImage {
					name: ImageName::parse(name).unwrap(),
					reference: format!("ghcr.io/org/{name}:v1"),
					connection_id: None,
					username: None,
					approve_for: BTreeSet::new(),
				},
				AuditActor::Person {
					identity_id: registrar,
					name: None,
				},
				now,
			)?;
			tenant.finish_image_import(
				id,
				digest.clone(),
				format!("registry.internal/t/{id}@{digest}"),
				vec![ImagePlatform {
					os: "linux".into(),
					architecture: Architecture::Amd64,
					digest: format!("sha256:{}", "2".repeat(64)),
					layer_digests: Vec::new(),
					size_bytes: 2048,
					has_python: true,
				}],
				2048,
				true,
				now,
			)?;
			let findings = high_ids
				.iter()
				.map(|fid| Finding {
					package_index: None,
					component: Some("pkg".into()),
					version: Some("1.0".into()),
					id: Some(fid.clone()),
					severity: Some(Severity::High),
					rule: Some(Rule::Severity {
						severity: Severity::High,
					}),
					origin: Origin::Builtin,
					decision: Decision::ApprovalRequired,
					reason: FindingReason::AdvisorySeverity {
						id: fid.clone(),
						severity: Severity::High,
					},
					waived_by: None,
				})
				.collect();
			tenant.record_image_evaluation(
				id,
				&Evaluation {
					decision,
					inspect_before_install: false,
					findings,
					high_ids,
					valid_until: now + Duration::hours(24),
				},
				now,
			)?;
			Ok(())
		})
		.unwrap();
		(id, digest)
	}

	#[test]
	fn separate_image_approver_and_high_finding_acknowledgement_are_enforced() {
		let now = DateTime::UNIX_EPOCH + Duration::days(30);
		let (mut state, _) = participants(1, now);
		let owner = state.tenant.owner_identity_id;
		let admin2 = add_person(&mut state, TenantRole::Administrator, now);
		in_tenant(&mut state, now, |t| {
			let access = t.access(owner)?;
			t.tenant.set_separate_image_approver(access, true, now)?;
			Ok(())
		})
		.unwrap();

		let (id, digest) = setup_custom_image(
			&mut state,
			owner,
			"analytics",
			'a',
			Decision::ApprovalRequired,
			BTreeSet::from(["CVE-2026-1234".into()]),
			now,
		);
		let actor = |person| AuditActor::Person {
			identity_id: person,
			name: None,
		};

		// Registrar cannot self-approve when separate_image_approver is true.
		assert!(matches!(
			state.approve_image(
				owner,
				id,
				&digest,
				BTreeSet::from(["CVE-2026-1234".into()]),
				actor(owner),
				now,
			),
			Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed))
		));

		// Another admin without acknowledging the High finding is refused.
		assert!(matches!(
			state.approve_image(admin2, id, &digest, BTreeSet::new(), actor(admin2), now),
			Err(Error::Conflict(_))
		));

		// Another admin acknowledging the exact High finding succeeds.
		let approval = state
			.approve_image(
				admin2,
				id,
				&digest,
				BTreeSet::from(["CVE-2026-1234".into()]),
				actor(admin2),
				now,
			)
			.unwrap();
		assert_eq!(approval.digest, digest);
		assert!(
			state
				.resolve_image(
					&ImageChoice::Custom(ImageName::parse("analytics").unwrap()),
					now
				)
				.is_ok()
		);

		// A new digest of the same name requires fresh approval.
		let (id2, _digest2) = setup_custom_image(
			&mut state,
			owner,
			"analytics",
			'b',
			Decision::Allow,
			BTreeSet::new(),
			now + Duration::minutes(5),
		);
		assert!(!state.image_approvals.contains_key(&id2));
	}

	#[test]
	fn emergency_revocation_halts_and_resumes_on_approved_successor_while_malware_never_resumes() {
		let now = DateTime::UNIX_EPOCH + Duration::days(30);
		let (mut state, runs) = participants(1, now);
		let auth = runs[0];
		let owner = state.tenant.owner_identity_id;
		let actor = AuditActor::Person {
			identity_id: owner,
			name: None,
		};

		let (id1, digest1) = setup_custom_image(
			&mut state,
			owner,
			"worker-img",
			'a',
			Decision::Allow,
			BTreeSet::new(),
			now,
		);
		state
			.approve_image(owner, id1, &digest1, BTreeSet::new(), actor.clone(), now)
			.unwrap();

		let choice = ImageChoice::Custom(ImageName::parse("worker-img").unwrap());
		let pinned = state.resolve_image(&choice, now).unwrap();
		state
			.task_mut(auth.task_id)
			.unwrap()
			.keep_pinned_image(auth.run_id, &pinned)
			.unwrap();
		// Commit a verified checkpoint so non-malware recovery is confirmed safe.
		state
			.commit_checkpoint_with_quota(
				auth,
				aidash_domain::scratch::ledger::CheckpointRecord {
					id: Uuid::new_v4(),
					purpose: aidash_domain::scratch::ledger::CheckpointPurpose::Step,
					through_step: 1,
					generation: auth.generation,
					sha256: "e".repeat(64),
					bytes: 512,
					archive: aidash_domain::scratch::ledger::StoredArchive {
						sha256: "f".repeat(64),
						generation: 1,
						size: 256,
					},
					excluded: Vec::new(),
					excluded_more: 0,
					saved_at: now,
					image_digest: Some(digest1.clone()),
				},
				1024 * 1024,
				now,
			)
			.unwrap();

		// Emergency withdrawal stops the Run immediately and revokes egress.
		let t1 = now + Duration::minutes(1);
		in_tenant(&mut state, t1, |t| {
			t.registry.withdrawn_digests.insert(
				digest1.clone(),
				Withdrawal {
					kind: WithdrawalKind::Emergency,
					reason: "critical CVE".into(),
					at: t1,
					grace_until: None,
					successor_digest: None,
				},
			);
			Ok(())
		})
		.unwrap();
		state.settle_images(t1).unwrap();
		let task = &state.tasks[&auth.task_id];
		assert_eq!(task.runs[&auth.run_id].phase, RunPhase::WaitingForOperation);
		assert!(task.is_image_revoked_wait(auth.run_id));

		// Register and approve a successor digest.
		let t2 = t1 + Duration::minutes(1);
		let (id2, digest2) = setup_custom_image(
			&mut state,
			owner,
			"worker-img",
			'b',
			Decision::Allow,
			BTreeSet::new(),
			t2,
		);
		state
			.approve_image(owner, id2, &digest2, BTreeSet::new(), actor, t2)
			.unwrap();

		// Cannot resume until old Pod is confirmed stopped.
		state.wake_image_waits(t2).unwrap();
		assert_eq!(
			state.tasks[&auth.task_id].runs[&auth.run_id].phase,
			RunPhase::WaitingForOperation
		);

		// Confirm Pod stopped -> Run automatically resumes on successor with High ImageReplaced notice!
		let t3 = t2 + Duration::minutes(1);
		state
			.mark_image_pod_stopped(auth.task_id, auth.run_id, t3)
			.unwrap();
		let task = &state.tasks[&auth.task_id];
		assert_eq!(task.runs[&auth.run_id].phase, RunPhase::Ready);
		assert_eq!(
			task.pinned_image(auth.run_id).unwrap().unwrap().digest,
			digest2
		);
		assert!(
			task.inboxes[&auth.run_id]
				.pending(&task.messages)
				.iter()
				.any(|n| matches!(
					&n.kind,
					NoticeKind::ImageReplaced { from_digest, to_digest, .. }
						if from_digest == &digest1 && to_digest == &digest2
				))
		);

		// Now mark the successor as Malware -> immediate hold, checkpoint quarantined, NEVER auto-resumes!
		let t4 = t3 + Duration::minutes(1);
		in_tenant(&mut state, t4, |t| {
			t.registry.withdrawn_digests.insert(
				digest2.clone(),
				Withdrawal {
					kind: WithdrawalKind::Malware,
					reason: "trojan binary".into(),
					at: t4,
					grace_until: None,
					successor_digest: None,
				},
			);
			Ok(())
		})
		.unwrap();
		state.settle_images(t4).unwrap();
		let task = &state.tasks[&auth.task_id];
		assert!(task.is_image_malware_wait(auth.run_id));
		assert!(task.scratch_ledger(auth.run_id).unwrap().is_quarantined());

		// Even after approving a clean v3 and confirming Pod stopped, malware Run NEVER auto-resumes.
		let t5 = t4 + Duration::minutes(1);
		let (id3, digest3) = setup_custom_image(
			&mut state,
			owner,
			"worker-img",
			'c',
			Decision::Allow,
			BTreeSet::new(),
			t5,
		);
		state
			.approve_image(
				owner,
				id3,
				&digest3,
				BTreeSet::new(),
				AuditActor::Person {
					identity_id: owner,
					name: None,
				},
				t5,
			)
			.unwrap();
		state
			.mark_image_pod_stopped(auth.task_id, auth.run_id, t5)
			.unwrap();
		assert_eq!(
			state.tasks[&auth.task_id].runs[&auth.run_id].phase,
			RunPhase::WaitingForOperation
		);
		assert!(state.tasks[&auth.task_id].is_image_malware_wait(auth.run_id));
	}
}
