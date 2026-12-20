//! Journal sessions bind a Run, not a reusable filesystem. Each query receives
//! only the fresh export supplied by the authenticated server.
use crate::{
	Controller, Reply,
	admission::Profile,
	bad,
	journal::{read, save},
	unavailable,
};
use axum::{
	Json,
	body::Bytes,
	http::{Method, StatusCode, request::Parts},
	response::{IntoResponse, Response},
};
use base64::{
	Engine,
	engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use serde_json::{Value as V, json};
use sha2::{Digest, Sha256};
use std::{
	fs,
	path::Path,
	time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

fn now() -> f64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_secs_f64()
}
fn id(s: &str) -> Reply<Uuid> {
	Uuid::parse_str(s).map_err(|_| bad())
}
fn field(body: &V, key: &str) -> Reply<Uuid> {
	id(body[key].as_str().ok_or_else(bad)?)
}
fn persist(path: &Path, value: &V) -> Reply<()> {
	save(path, value).map_err(|_| unavailable())
}
fn json_reply(value: V) -> Reply<Response> {
	Ok(Json(value).into_response())
}
fn document(body: &V) -> Reply<Profile> {
	let original = STANDARD
		.decode(body["input"].as_str().ok_or_else(bad)?)
		.map_err(|_| bad())?;
	if original.is_empty()
		|| original.len() > 16 << 20
		|| body.get("command").is_some()
		|| body.get("code").is_some()
	{
		return Err(bad());
	}
	let args = match body["kind"].as_str() {
		Some("extract") => vec!["/opt/aidash/extract.py".into(), "570".into()],
		Some("count") => vec!["/opt/aidash/extract.py".into(), "--count".into()],
		Some("render") => {
			let page = body["page"].as_u64().filter(|p| *p > 0).ok_or_else(bad)?;
			let options = serde_json::to_vec(
				&json!({"visual":body["visual"],"text_only":body["text_only"]==true}),
			)
			.map_err(|_| bad())?;
			if options.len() > 8192 {
				return Err(bad());
			}
			vec![
				crate::SANDBOX_TOOLS.into(),
				"render".into(),
				page.to_string(),
				URL_SAFE_NO_PAD.encode(options),
			]
		}
		_ => return Err(bad()),
	};
	Ok(Profile::Document { original, args })
}
fn visible(mut value: V) -> V {
	if let Some(obj) = value.as_object_mut() {
		obj.remove("files");
		obj.remove("digest");
	}
	value
}
fn activity(root: &Path) -> std::io::Result<(usize, f64)> {
	let mut count = 0;
	let mut last = 0.0_f64;
	if root.try_exists()? {
		for entry in fs::read_dir(root)? {
			let path = entry?.path();
			if path.extension().is_some_and(|x| x == "json") {
				let record = read(&path)?;
				if record["termination_confirmed"] != true {
					count += 1;
				}
				last = last.max(record["completed_at"].as_f64().unwrap_or_default());
			}
		}
	}
	Ok((count, last))
}

impl Controller {
	// Called before admission, under exclusive ownership of the journal. A
	// crashed process cannot adopt stdout from the old exec websocket.
	pub(crate) async fn recover_isolated(&self) -> anyhow::Result<()> {
		use anyhow::Context;
		let instance = self
			.index()
			.map_err(|_| anyhow::anyhow!("missing instance"))?
			.instance;
		let selector = format!("aidash-isolated=true,aidash-instance={instance}");
		for pod in self.kube.list(&selector).await? {
			let name = pod.metadata.name.context("missing isolated pod name")?;
			anyhow::ensure!(name.starts_with("operation-"), "unexpected isolated pod");
			let uid = pod.metadata.uid.context("missing isolated pod UID")?;
			self.kube
				.delete(&name, &uid, Duration::from_secs(70))
				.await?;
		}
		let root = self.root.join("isolated");
		if root.try_exists()? {
			for entry in fs::read_dir(root)? {
				let path = entry?.path();
				if !path
					.file_name()
					.and_then(|n| n.to_str())
					.is_some_and(|n| n.starts_with("document-") && n.ends_with(".json"))
				{
					continue;
				}
				let mut record = read(&path)?;
				if record["status"] == "running" {
					record["status"] = json!("failed");
					record["termination_confirmed"] = json!(true);
					record["completed_at"] = json!(now());
					save(&path, &record)?;
				}
			}
		}
		Ok(())
	}
	async fn retire_isolated(&self, operation: Uuid) -> Reply<()> {
		let name = format!("operation-{operation}");
		if let Some(pod) = self.kube.get(&name).await.map_err(|_| unavailable())? {
			let instance = self.index()?.instance.to_string();
			if pod
				.metadata
				.labels
				.as_ref()
				.and_then(|l| l.get("aidash-instance"))
				!= Some(&instance)
			{
				return Err(unavailable());
			}
			self.kube
				.delete(
					&name,
					&pod.metadata.uid.ok_or_else(unavailable)?,
					Duration::from_secs(70),
				)
				.await
				.map_err(|_| unavailable())?;
		}
		Ok(())
	}
	pub(crate) async fn isolated_activity(&self) -> (usize, f64) {
		let (active, last) = activity(&self.root.join("isolated")).unwrap_or((1, 0.0));
		let live = self
			.kube
			.list("aidash-isolated=true")
			.await
			.map_or(1, |v| v.len());
		(active.max(live), last)
	}
	pub(crate) async fn isolated(&self, p: &Parts, body: Bytes) -> Reply<Response> {
		let parts = p
			.uri
			.path()
			.trim_start_matches('/')
			.split('/')
			.collect::<Vec<_>>();
		let b: V = if body.is_empty() {
			json!({})
		} else {
			serde_json::from_slice(&body).map_err(|_| bad())?
		};
		if !b.is_object() {
			return Err(bad());
		}
		let root = self.root.join("isolated");
		match (&p.method, parts.as_slice()) {
			(&Method::POST, ["v2", "journal-eval", "sessions"]) => {
				if !self.admitted() {
					return Err(unavailable());
				}
				let session = Uuid::new_v4();
				let record = json!({"session_id":session.to_string(),"run_id":field(&b,"run_id")?.to_string(),"status":"ready","termination_confirmed":false});
				persist(&root.join(format!("session-{session}.json")), &record)?;
				json_reply(record)
			}
			(&Method::POST, ["v2", "journal-eval", "sessions", key, op]) => {
				let session = id(key)?;
				let path = root.join(format!("session-{session}.json"));
				let lock = self.session_lock(format!("journal-{session}"))?;
				let _guard = lock.lock().await;
				let mut record = read(&path).map_err(|_| bad())?;
				if let Some(active) = record["operation_id"].as_str() {
					self.retire_isolated(id(active)?).await?;
					record["operation_id"] = V::Null;
					persist(&path, &record)?;
				}
				if *op == "stop" {
					if record["status"] != "stopped" {
						record["status"] = json!("stopped");
						record["termination_confirmed"] = json!(true);
						record["completed_at"] = json!(now());
						persist(&path, &record)?;
					}
					return json_reply(record);
				}
				if *op != "query"
					|| record["status"] != "ready"
					|| record["run_id"] != b["run_id"]
					|| b["code"].as_str().is_none_or(|s| s.len() > 65536)
					|| !b["journal"].is_array()
				{
					return Err(bad());
				}
				if !self.admitted() {
					return Err(unavailable());
				}
				let operation = Uuid::new_v4();
				record["operation_id"] = json!(operation.to_string());
				persist(&path, &record)?;
				let result = self
					.ephemeral(operation, Profile::Query(body.to_vec()))
					.await
					.map_err(|_| unavailable())?;
				record["operation_id"] = V::Null;
				record["completed_at"] = json!(now());
				persist(&path, &record)?;
				json_reply(result)
			}
			(&Method::POST, ["v2", "document-jobs"]) => {
				let job = field(&b, "job_id")?;
				let path = root.join(format!("document-{job}.json"));
				let digest = hex::encode(Sha256::digest(b.to_string().as_bytes()));
				let guard = self.isolated_lock.lock().await;
				if path.try_exists().map_err(|_| unavailable())? {
					let saved = read(&path).map_err(|_| unavailable())?;
					if saved["digest"] != digest {
						return Ok(StatusCode::CONFLICT.into_response());
					}
					return json_reply(visible(saved));
				}
				if !self.admitted() {
					return Err(unavailable());
				}
				let request = document(&b)?;
				let operation = Uuid::new_v4();
				persist(
					&path,
					&json!({"status":"running","job_id":job.to_string(),"digest":digest,"termination_confirmed":false}),
				)?;
				drop(guard);
				let mut result = match self.ephemeral(operation, request).await {
					Ok(value) => value,
					Err(_) => {
						self.retire_isolated(operation).await?;
						json!({"status":"failed","termination_confirmed":true})
					}
				};
				result["job_id"] = json!(job.to_string());
				result["digest"] = json!(digest);
				result["completed_at"] = json!(now());
				persist(&path, &result)?;
				json_reply(visible(result))
			}
			(_, ["v2", "document-jobs", key, rest @ ..]) => {
				let path = root.join(format!("document-{}.json", id(key)?));
				let _guard = self.isolated_lock.lock().await;
				let mut record = match read(&path) {
					Ok(value) => value,
					Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
						return Ok(StatusCode::NOT_FOUND.into_response());
					}
					Err(_) => return Err(unavailable()),
				};
				match (&p.method, rest) {
					(&Method::GET, []) => json_reply(visible(record)),
					(&Method::GET, ["files", file]) => {
						let Some(data) = record["files"][*file].as_str() else {
							return Ok(StatusCode::NOT_FOUND.into_response());
						};
						let bytes = STANDARD.decode(data).map_err(|_| unavailable())?;
						Ok(bytes.into_response())
					}
					(&Method::POST, ["ack"]) => {
						if record["termination_confirmed"] != true {
							return Ok(StatusCode::CONFLICT.into_response());
						}
						record
							.as_object_mut()
							.ok_or_else(unavailable)?
							.remove("files");
						record["acknowledged"] = json!(true);
						persist(&path, &record)?;
						json_reply(visible(record))
					}
					_ => Ok(StatusCode::NOT_FOUND.into_response()),
				}
			}
			_ => Ok(StatusCode::NOT_FOUND.into_response()),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn document_dispatch_rejects_command_and_page_injection() {
		for body in [
			json!({"input":"YQ==","kind":"shell"}),
			json!({"input":"YQ==","kind":"extract","command":"sh"}),
			json!({"input":"YQ==","kind":"render","page":"1; id"}),
		] {
			assert!(document(&body).is_err());
		}
		let Ok(Profile::Document { args, original }) =
			document(&json!({"input":"YQ==","kind":"count"}))
		else {
			panic!("valid count rejected")
		};
		assert_eq!(args, ["/opt/aidash/extract.py", "--count"]);
		assert_eq!(original, b"a");
	}
}
