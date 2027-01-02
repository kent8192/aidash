//! `manage image`: Host Access CLI for Deployment-wide image revocation, retirement,
//! reinstatement (never allowed for malware), and listing (ADR 0295 IM30-IM35).

use crate::{
	Error, Result, Store, database::scope::DatabaseScope, models::ImageWithdrawals, store::clock,
};
use aidash_application::OutsideTx;
use aidash_domain::custom_image::{ImageDigest, WithdrawalKind};
use chrono::Duration;
use clap::{Parser, Subcommand};
use reinhardt::db::orm::Model;
use serde_json::json;

pub(super) const NAME: &str = "image";

#[derive(Debug, Parser)]
#[command(
	name = NAME,
	about = "Revoke, retire, reinstate, or list Deployment-wide image withdrawals"
)]
pub(crate) struct Command {
	#[command(subcommand)]
	action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
	/// Immediately stop all Runs on `digest` (or permanently quarantine with `--malware`).
	Revoke {
		digest: String,
		#[arg(long)]
		reason: String,
		#[arg(long, default_value_t = false)]
		malware: bool,
		#[arg(long)]
		successor: Option<String>,
		#[arg(long, default_value = "deployment-operator")]
		by: String,
	},
	/// Block new Runs immediately and retire existing Runs after a grace period (default 7 days).
	Retire {
		digest: String,
		#[arg(long)]
		reason: String,
		#[arg(long)]
		grace_days: Option<u32>,
		#[arg(long)]
		successor: Option<String>,
		#[arg(long, default_value = "deployment-operator")]
		by: String,
	},
	/// Reinstate a retired or emergency-revoked image digest (NEVER permitted for malware).
	Reinstate {
		digest: String,
		#[arg(long, default_value = "deployment-operator")]
		by: String,
	},
	/// List all Deployment image withdrawals.
	List,
}

impl Command {
	pub(crate) fn parse(args: &[String]) -> Result<Self> {
		let args = std::iter::once(NAME).chain(args.iter().map(String::as_str));
		Self::try_parse_from(args).map_err(|error| Error::Invalid(error.to_string()))
	}

	pub(crate) async fn run(self, store: &Store, outside: &mut OutsideTx) -> Result<String> {
		match self.action {
			Action::Revoke {
				digest,
				reason,
				malware,
				successor,
				by,
			} => {
				let digest = ImageDigest::parse(&digest)?.as_str().to_owned();
				let reason = reason.trim().to_owned();
				if reason.is_empty() {
					return Err(Error::Invalid("Withdrawal reason must not be empty".into()));
				}
				let successor = successor
					.map(|s| Ok::<_, Error>(ImageDigest::parse(&s)?.as_str().to_owned()))
					.transpose()?;
				let kind = if malware {
					WithdrawalKind::Malware
				} else {
					WithdrawalKind::Emergency
				};
				store
					.pool
					.atomic_with(outside, &DatabaseScope::Global, async |tx| {
						let now = clock(tx).await?;
						let existing = ImageWithdrawals::objects()
							.filter(ImageWithdrawals::field_digest().eq(digest.clone()))
							.all_with_executor(tx)
							.await?
							.pop();
						// Malware can never be downgraded to emergency.
						let effective_kind =
							if existing.as_ref().is_some_and(|r| r.kind == "malware") {
								WithdrawalKind::Malware
							} else {
								kind
							};
						let row = ImageWithdrawals {
							digest: digest.clone(),
							kind: effective_kind.as_str().to_owned(),
							reason: reason.clone(),
							grace_until: None,
							successor_digest: successor.clone(),
							withdrawn_by: by.clone(),
							withdrawn_at: now,
							reinstated_at: None,
						};
						if existing.is_some() {
							row.put(tx).await?;
						} else {
							row.add(tx).await?;
						}
						Ok::<_, Error>(())
					})
					.await?;
				let settled =
					crate::inspection::settle_digest_withdrawal(store, outside, &digest, true)
						.await?;
				Ok(format!(
					"Withdrawn {digest} ({}) — settled {settled} Workspace(s).",
					kind.as_str()
				))
			}
			Action::Retire {
				digest,
				reason,
				grace_days,
				successor,
				by,
			} => {
				let digest = ImageDigest::parse(&digest)?.as_str().to_owned();
				let reason = reason.trim().to_owned();
				if reason.is_empty() {
					return Err(Error::Invalid("Retirement reason must not be empty".into()));
				}
				let grace = grace_days
					.map(i64::from)
					.unwrap_or_else(|| store.image_settings().grace.num_days())
					.clamp(0, 90);
				let successor = successor
					.map(|s| Ok::<_, Error>(ImageDigest::parse(&s)?.as_str().to_owned()))
					.transpose()?;
				let grace_until = store
					.pool
					.atomic_with(outside, &DatabaseScope::Global, async |tx| {
						let now = clock(tx).await?;
						let until = now + Duration::days(grace);
						let existing = ImageWithdrawals::objects()
							.filter(ImageWithdrawals::field_digest().eq(digest.clone()))
							.all_with_executor(tx)
							.await?
							.pop();
						if existing.as_ref().is_some_and(|r| r.kind == "malware") {
							return Err(Error::Conflict(
								"A malware withdrawal cannot be downgraded to routine retirement"
									.into(),
							));
						}
						let row = ImageWithdrawals {
							digest: digest.clone(),
							kind: WithdrawalKind::Retired.as_str().to_owned(),
							reason: reason.clone(),
							grace_until: Some(until),
							successor_digest: successor.clone(),
							withdrawn_by: by.clone(),
							withdrawn_at: now,
							reinstated_at: None,
						};
						if existing.is_some() {
							row.put(tx).await?;
						} else {
							row.add(tx).await?;
						}
						Ok::<_, Error>(until)
					})
					.await?;
				if grace == 0 {
					let _ =
						crate::inspection::settle_digest_withdrawal(store, outside, &digest, true)
							.await?;
				}
				Ok(format!(
					"Retired {digest} (grace period ends {grace_until})."
				))
			}
			Action::Reinstate { digest, by: _ } => {
				let digest = ImageDigest::parse(&digest)?.as_str().to_owned();
				store
					.pool
					.atomic_with(outside, &DatabaseScope::Global, async |tx| {
						let now = clock(tx).await?;
						let mut row = ImageWithdrawals::objects()
							.filter(ImageWithdrawals::field_digest().eq(digest.clone()))
							.all_with_executor(tx)
							.await?
							.pop()
							.ok_or_else(|| Error::NotFound("Image withdrawal".into()))?;
						if row.kind == "malware" {
							return Err(Error::Conflict(
								"An image withdrawn for malware can never be reinstated".into(),
							));
						}
						row.reinstated_at = Some(now);
						row.put(tx).await?;
						Ok::<_, Error>(())
					})
					.await?;
				Ok(format!("Reinstated {digest}."))
			}
			Action::List => {
				let rows = store
					.pool
					.atomic_read_only_with(outside, &DatabaseScope::Global, async |tx| {
						Ok::<_, Error>(
							ImageWithdrawals::objects()
								.all()
								.all_with_executor(tx)
								.await?,
						)
					})
					.await?;
				let items: Vec<_> = rows
					.into_iter()
					.map(|r| {
						json!({
							"digest": r.digest,
							"kind": r.kind,
							"reason": r.reason,
							"grace_until": r.grace_until,
							"successor_digest": r.successor_digest,
							"withdrawn_by": r.withdrawn_by,
							"withdrawn_at": r.withdrawn_at,
							"reinstated_at": r.reinstated_at,
						})
					})
					.collect();
				Ok(serde_json::to_string_pretty(&items)?)
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parses_image_cli_commands() {
		let digest = format!("sha256:{}", "a".repeat(64));
		assert!(
			Command::parse(&[
				"revoke".into(),
				digest.clone(),
				"--reason".into(),
				"CVE".into()
			])
			.is_ok()
		);
		assert!(
			Command::parse(&[
				"revoke".into(),
				digest.clone(),
				"--reason".into(),
				"trojan".into(),
				"--malware".into(),
			])
			.is_ok()
		);
		assert!(
			Command::parse(&[
				"retire".into(),
				digest.clone(),
				"--reason".into(),
				"old".into(),
				"--grace-days".into(),
				"7".into(),
			])
			.is_ok()
		);
		assert!(Command::parse(&["reinstate".into(), digest]).is_ok());
		assert!(Command::parse(&["list".into()]).is_ok());
	}
}
