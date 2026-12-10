//! Workload identities and the time bounds of their certificate chains.
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Workload {
	Server,
	Worker,
	Runner,
	EgressGateway,
	PreviewGateway,
	Migration,
	Postgres,
	Nats,
}

impl Workload {
	pub fn name(self) -> &'static str {
		match self {
			Self::Server => "server",
			Self::Worker => "worker",
			Self::Runner => "runner",
			Self::EgressGateway => "egress-gateway",
			Self::PreviewGateway => "preview-gateway",
			Self::Migration => "migration",
			Self::Postgres => "postgres",
			Self::Nats => "nats",
		}
	}

	pub fn may_call_runner(self) -> bool {
		matches!(self, Self::Server | Self::Worker)
	}

	pub fn may_connect_nats(self) -> bool {
		matches!(self, Self::Server | Self::Worker | Self::Migration)
	}

	pub fn may_use_root(self) -> bool {
		matches!(self, Self::Server | Self::Migration)
	}

	pub fn validity(self) -> CertificateValidity {
		match self {
			Self::Postgres | Self::Nats => CertificateValidity::CELL,
			_ => CertificateValidity {
				lifetime: TimeDelta::hours(1),
				renew_before: TimeDelta::minutes(20),
			},
		}
	}
}

#[derive(Clone, Copy, Debug)]
pub struct CertificateValidity {
	pub lifetime: TimeDelta,
	pub renew_before: TimeDelta,
}

impl CertificateValidity {
	pub const CELL: Self = Self {
		lifetime: TimeDelta::hours(24),
		renew_before: TimeDelta::hours(12),
	};

	pub fn chain(
		self,
		issued_at: DateTime<Utc>,
		issuer_expires_at: DateTime<Utc>,
	) -> crate::Result<CertificateSchedule> {
		let expires_at = (issued_at + self.lifetime).min(issuer_expires_at);
		let renew_at = expires_at - self.renew_before;
		if renew_at <= issued_at {
			return Err(crate::Error::Invalid(
				"renew the issuing certificate first".into(),
			));
		}
		Ok(CertificateSchedule {
			renew_at,
			expires_at,
		})
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CertificateSchedule {
	pub renew_at: DateTime<Utc>,
	pub expires_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn infrastructure_renewal_accounts_for_the_issuer_expiry() {
		let now = DateTime::UNIX_EPOCH;
		let cell_end = now + TimeDelta::hours(13);
		let schedule = Workload::Nats.validity().chain(now, cell_end).unwrap();
		assert_eq!(schedule.renew_at, now + TimeDelta::hours(1));
		assert_eq!(schedule.expires_at, cell_end);
		assert!(
			Workload::Postgres
				.validity()
				.chain(schedule.renew_at, cell_end)
				.is_err()
		);

		let worker = Workload::Worker.validity().chain(now, cell_end).unwrap();
		assert_eq!(worker.renew_at, now + TimeDelta::minutes(40));
		assert_eq!(worker.expires_at, now + TimeDelta::hours(1));
	}
}
