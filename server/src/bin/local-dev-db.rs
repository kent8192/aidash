//! Prepare local Workspace databases.
use std::{env, error::Error, io};
#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		let database_urls: Vec<String> = env::args().skip(1).collect();
		if database_urls.is_empty() {
			return Err(io::Error::new(
				io::ErrorKind::InvalidInput,
				"usage: local-dev-db <database-url> [database-url...]",
			)
			.into());
		}
		for (index, database_url) in database_urls.iter().enumerate() {
			outside
				.exclusive(async || aidash_server::bootstrap::migrate(database_url, &[]).await)
				.await?;
			println!("Prepared local Aidash database {}.", index + 1);
		}
		Ok(())
	}))
	.await
}
