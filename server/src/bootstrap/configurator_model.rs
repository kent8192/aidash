//! `manage configurator-model`: the model that the operator of a deployment lends to the
//! Configurator of one Tenant and pays for (ADR 0292).
//!
//! The setting is a row of the database, so a change holds from the next prompt on, without a
//! restart. The key comes from the standard input and never from an argument, which other
//! processes could read. Nothing prints it again.
use crate::{Error, Result, Store};
use aidash_application::{OutsideTx, registry::LentModel};
use aidash_domain::TenantId;
use clap::{Args, Parser, Subcommand};
use secrecy::SecretString;
use std::io::Read;

pub(super) const NAME: &str = "configurator-model";
/// More than any provider's key has.
const MAX_KEY: u64 = 4096;

#[derive(Debug, Parser)]
#[command(
	name = NAME,
	about = "The model that this deployment lends to the Configurator of a Tenant and pays for"
)]
pub(super) struct Command {
	#[command(subcommand)]
	action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
	/// Lend a model. The API key for it is read from the standard input.
	Set {
		#[command(flatten)]
		of: Of,
		/// What people call the model.
		#[arg(long)]
		label: String,
		/// anthropic, google, openai or openrouter
		#[arg(long)]
		provider: String,
		/// The name of the model at that provider.
		#[arg(long)]
		model: String,
	},
	/// Tell which model is lent, without its key.
	Show {
		#[command(flatten)]
		of: Of,
	},
	/// Take the model back and forget its key.
	Clear {
		#[command(flatten)]
		of: Of,
	},
}

#[derive(Debug, Args)]
struct Of {
	#[arg(long)]
	tenant: TenantId,
}

fn read_key(from: impl Read) -> Result<SecretString> {
	let mut key = String::new();
	from.take(MAX_KEY + 1).read_to_string(&mut key)?;
	let key = key.trim();
	if key.is_empty() || key.len() as u64 > MAX_KEY || !key.bytes().all(|b| b.is_ascii_graphic()) {
		return Err(Error::Invalid(
			"Give the API key on the standard input, as one line of printable ASCII".into(),
		));
	}
	Ok(key.to_owned().into())
}

impl Command {
	pub(super) fn parse(args: &[String]) -> Result<Self> {
		let args = std::iter::once(NAME).chain(args.iter().map(String::as_str));
		Self::try_parse_from(args).map_err(|error| Error::Invalid(error.to_string()))
	}

	/// Do it, and say what holds afterwards.
	pub(super) async fn run(
		self,
		store: &Store,
		outside: &mut OutsideTx,
		stdin: impl Read,
	) -> Result<String> {
		let (tenant, change) = match self.action {
			Action::Set {
				of,
				label,
				provider,
				model,
			} => {
				let lent = LentModel::new(&label, &provider, &model)?;
				(of.tenant, Some(Some((lent, read_key(stdin)?))))
			}
			Action::Show { of } => (of.tenant, None),
			Action::Clear { of } => (of.tenant, Some(None)),
		};
		if let Some(change) = change {
			store.lend_model(outside, tenant, change).await?;
		}
		Ok(match store.lent_model(outside, tenant).await? {
			Some(lent) => format!(
				"{} ({} at {}) answers in the Configurator of Tenant {tenant}. This deployment pays.",
				lent.label,
				lent.slug,
				lent.provider.id()
			),
			None => {
				format!("This deployment lends no model to the Configurator of Tenant {tenant}.")
			}
		})
	}
}

#[cfg(test)]
mod tests;
