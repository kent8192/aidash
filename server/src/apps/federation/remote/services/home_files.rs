//! Deliveries to the Home and the Home's person, for a Run executing for another Home (ADR 0139,
//! decisions 20 and 22).
//!
//! Files go back to the Home through admission-bound deliveries, not `file-transfer/1`: the
//! Home identifies the sender by the live grant and the admission, picks the target from its own
//! records, and answers from what the delivery's key already made, so every request here may be
//! repeated after a lost reply.
use super::runtime::Home;
use crate::{Error, Result};
use aidash_domain::{
	HumanRequest,
	federation::delivery::{self, CHUNK_BYTES, File, Purpose},
};
use base64::Engine as _;
use serde_json::{Value, json};
use uuid::Uuid;

impl Home {
	/// Send `files` to the Home and return its committed receipt. The key is the Run's call key,
	/// so the same call after a crash finds the delivery the first made. Nothing is held open
	/// between requests: a delivery the Run abandons is expired by the Home.
	pub(crate) async fn deliver(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		purpose: &Purpose,
		files: &aidash_application::capabilities::files::MessageFiles,
	) -> Result<Value> {
		let grant = crate::authorization::peer::admission::run_grant(
			outside,
			&self.federation.store,
			&self.run,
		)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		let sender = self
			.admitted_sender(outside, "home_delivery", &json!({"key":key}))
			.await?;
		let manifest: Vec<File> = files
			.files
			.iter()
			.map(|(file, _)| File {
				path: file.path.clone(),
				digest: file.digest.clone(),
				size: file.size,
				media_type: file.media_type.clone(),
			})
			.collect();
		let id = delivery::delivery_id(self.run.id, key);
		let open = json!({
			"grant_id":grant,
			"admission_id":self.run.id,
			"key":key,
			"purpose":purpose,
			"files":manifest,
		});
		let staged = self.delivery_request(&sender, "prepare", &open).await?;
		if delivery::receipt_matches(id, &manifest, &staged) {
			// The same call, after its delivery committed: the receipt is the answer.
			return Ok(staged);
		}
		if staged["state"] != "staging" || staged["transfer_id"] != json!(id) {
			return Err(Error::Conflict("DELIVERY_NOT_STAGING".into()));
		}
		// Each file is read from the Execution Pod one part at a time as it is
		// sent, so no file is held whole (#1168).
		for (index, (file, _)) in files.files.iter().enumerate() {
			let mut offset = 0_u64;
			while offset < file.size {
				let bytes = files.part(outside, index, offset).await?;
				if bytes.len() as u64 > CHUNK_BYTES {
					return Err(Error::Conflict("DELIVERY_PART_TOO_LARGE".into()));
				}
				let reply = self
					.delivery_request(
						&sender,
						"chunks",
						&json!({
							"grant_id":grant,
							"admission_id":self.run.id,
							"key":key,
							"tool":purpose.tool(),
							"file":index,
							"offset":offset,
							"data":base64::engine::general_purpose::STANDARD.encode(&bytes),
						}),
					)
					.await?;
				if reply["state"] != "staging" {
					return Err(Error::Conflict("DELIVERY_CHUNK_UNCONFIRMED".into()));
				}
				offset += bytes.len() as u64;
			}
		}
		let receipt = self.delivery_request(&sender, "commit", &open).await?;
		if !delivery::receipt_matches(id, &manifest, &receipt) {
			return Err(Error::Conflict("INVALID_DELIVERY_RECEIPT".into()));
		}
		Ok(receipt)
	}
	/// What the Home's Tenant storage had left after a delivery, from its
	/// receipt; `None` when the Home has no limit (#1168 decision 11).
	pub(crate) fn free_bytes(receipt: &Value) -> Option<u64> {
		receipt["free_bytes"].as_u64()
	}
	async fn delivery_request(
		&self,
		sender: &aidash_domain::federation::route::Sender,
		route: &str,
		body: &Value,
	) -> Result<Value> {
		crate::authorization::peer::authority_request_keeping_not_found::<Value>(
			&self.federation,
			sender,
			&self.run.home_node,
			&format!("/scoped/execution/deliveries/{route}"),
			body,
		)
		.await
	}
	/// `outbound_get`: the Home's person at the root of the chain is asked to allow the fetch.
	pub(crate) async fn forward_outbound_request(
		&self,
		outside: &mut aidash_application::OutsideTx,
		prompt: &str,
		key: &str,
	) -> Result<HumanRequest> {
		self.command(
			outside,
			"outbound_request",
			json!({"run_id":self.run.id,"key":key,"prompt":prompt}),
		)
		.await
	}
	/// The state of the request put to the Home's person, whether answered, and how.
	pub(crate) async fn forward_outbound_read(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<HumanRequest> {
		self.command(
			outside,
			"outbound_read",
			json!({"run_id":self.run.id,"id":id}),
		)
		.await
	}
}

impl Home {
	pub(crate) async fn deliver_completion_attachments(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		message: Uuid,
		attachments: &[crate::apps::execution::repositories::deliverables::Attachment],
	) -> Result<Vec<Uuid>> {
		use tokio::io::AsyncReadExt as _;
		let key = format!("completion:{message}");
		let grant = crate::authorization::peer::admission::run_grant(
			outside,
			&self.federation.store,
			&self.run,
		)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		let sender = self
			.admitted_sender(outside, "home_delivery", &json!({"key":key}))
			.await?;
		let manifest: Vec<File> = attachments
			.iter()
			.map(|file| File {
				path: file.path.clone(),
				digest: file.digest.clone(),
				size: file.size,
				media_type: file.media_type.clone(),
			})
			.collect();
		let purpose = Purpose::CompletionAttachments {
			message_id: message,
		};
		let id = delivery::delivery_id(self.run.id, &key);
		let open = json!({
			"grant_id": grant, "admission_id": self.run.id, "key": key,
			"purpose": purpose, "files": manifest
		});
		let staged = self.delivery_request(&sender, "prepare", &open).await?;
		let receipt = if delivery::receipt_matches(id, &manifest, &staged) {
			staged
		} else {
			if staged["state"] != "staging" || staged["transfer_id"] != json!(id) {
				return Err(Error::Conflict("DELIVERY_NOT_STAGING".into()));
			}
			crate::database::provider_io::require_no_transaction("completion attachment read");
			let blobs = self.federation.store.capabilities.blob_store().await?;
			let mut bytes = vec![0; CHUNK_BYTES as usize];
			for (index, file) in manifest.iter().enumerate() {
				let digest = file
					.digest
					.parse()
					.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
				let mut source = blobs
					.get(tenant, digest, None)
					.await?
					.ok_or(Error::Internal(
						"a delivered attachment has no stored blob".into(),
					))?;
				let mut offset = 0;
				while offset < file.size {
					let length = (file.size - offset).min(CHUNK_BYTES) as usize;
					source.read_exact(&mut bytes[..length]).await?;
					let reply = self
						.delivery_request(
							&sender,
							"chunks",
							&json!({
								"grant_id":grant, "admission_id":self.run.id, "key":key,
								"tool":purpose.tool(), "file":index, "offset":offset,
								"data":base64::engine::general_purpose::STANDARD.encode(&bytes[..length]),
							}),
						)
						.await?;
					if reply["state"] != "staging" {
						return Err(Error::Conflict("DELIVERY_CHUNK_UNCONFIRMED".into()));
					}
					offset += length as u64;
				}
			}
			self.delivery_request(&sender, "commit", &open).await?
		};
		if !delivery::receipt_matches(id, &manifest, &receipt)
			|| receipt["receipt"]["message_id"] != json!(message)
		{
			return Err(Error::Conflict("INVALID_DELIVERY_RECEIPT".into()));
		}
		let ids = receipt["receipt"]["files"]
			.as_array()
			.ok_or(Error::Conflict("INVALID_DELIVERY_RECEIPT".into()))?;
		ids.iter()
			.map(|file| serde_json::from_value(file["attachment_id"].clone()).map_err(Into::into))
			.collect()
	}
}
