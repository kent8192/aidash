use super::*;
use aidash_runner_protocol::{
	canonical::canonical_json,
	task::{ExpandRequest, ExpandResponse, StorageCapacity, StorageReading},
};
use k8s_openapi::api::core::v1::{PersistentVolume, PersistentVolumeClaim, Pod};
use std::collections::{BTreeMap, BTreeSet, HashMap};

const STORAGE_SAMPLE_TTL_SECONDS: u64 = 30;
const LOCAL_STORAGE_DRIVERS: &[&str] = &["topolvm.io", "local.csi.openebs.io", "local", "hostPath"];
const POOL_ATTRIBUTE_KEYS: &[&str] = &[
	"topolvm.io/device-class",
	"device-class",
	"pool",
	"poolName",
	"vgName",
	"storagePool",
];

/// One node guard reading of a mounted Task Layer volume.
#[derive(Clone)]
pub(crate) struct StorageSample {
	layer_id: Uuid,
	claim_uid: String,
	pool_id: String,
	observed_at: i64,
	sampled_at: u64,
	capacity_bytes: u64,
	used_bytes: u64,
	available_bytes: u64,
}

fn pv_driver(pv: &V) -> String {
	let spec = &pv["spec"];
	if let Some(driver) = spec["csi"]["driver"].as_str().filter(|s| !s.is_empty()) {
		return driver.to_owned();
	}
	if spec.get("local").is_some_and(|v| !v.is_null()) {
		return "local".into();
	}
	if spec.get("hostPath").is_some_and(|v| !v.is_null()) {
		return "hostPath".into();
	}
	String::new()
}

pub(crate) fn pv_pool_id(pv: &V, claim: &V, pod: &V) -> String {
	let spec = &pv["spec"];
	let storage_class = spec["storageClassName"]
		.as_str()
		.filter(|s| !s.is_empty())
		.or_else(|| {
			claim["spec"]["storageClassName"]
				.as_str()
				.filter(|s| !s.is_empty())
		})
		.unwrap_or("");
	let driver = pv_driver(pv);
	let mut pool_attrs = BTreeMap::new();
	if let Some(attrs) = spec["csi"]["volumeAttributes"].as_object() {
		for (k, v) in attrs {
			if POOL_ATTRIBUTE_KEYS.contains(&k.as_str())
				&& let Some(s) = v.as_str().filter(|s| !s.is_empty())
			{
				pool_attrs.insert(k.clone(), V::String(s.to_owned()));
			}
		}
	}
	let mut canonical_terms: Vec<Vec<V>> = Vec::new();
	let mut scope_parts: BTreeSet<String> = BTreeSet::new();
	if let Some(terms) = spec["nodeAffinity"]["required"]["nodeSelectorTerms"].as_array() {
		for term in terms {
			let mut exprs: Vec<V> = Vec::new();
			for kind in ["matchExpressions", "matchFields"] {
				if let Some(list) = term[kind].as_array() {
					for expr in list {
						let key = expr["key"].as_str().unwrap_or("");
						let op = expr["operator"].as_str().unwrap_or("");
						let mut vals: Vec<String> = expr["values"]
							.as_array()
							.into_iter()
							.flatten()
							.map(|v| {
								v.as_str()
									.map(str::to_owned)
									.unwrap_or_else(|| v.to_string())
							})
							.collect();
						vals.sort();
						if op == "In" && vals.len() == 1 {
							scope_parts.insert(format!("{key}={}", vals[0]));
						}
						exprs.push(json!([kind, key, op, vals]));
					}
				}
			}
			if !exprs.is_empty() {
				exprs.sort_by_cached_key(|e| canonical_json(e, true));
				canonical_terms.push(exprs);
			}
		}
	}
	canonical_terms.sort_by(|a, b| {
		canonical_json(&V::Array(a.clone()), true).cmp(&canonical_json(&V::Array(b.clone()), true))
	});
	if canonical_terms.is_empty()
		&& LOCAL_STORAGE_DRIVERS.contains(&driver.as_str())
		&& let Some(node) = pod["spec"]["nodeName"].as_str().filter(|s| !s.is_empty())
	{
		canonical_terms.push(vec![json!([
			"node",
			"kubernetes.io/hostname",
			"In",
			[node]
		])]);
		scope_parts.insert(format!("node={node}"));
	}
	let descriptor = json!({
		"storage_class": storage_class,
		"driver": driver,
		"attributes": pool_attrs,
		"topology": canonical_terms,
	});
	let digest = &hex::encode(Sha256::digest(canonical_json(&descriptor, true)))[..16];
	let mut scope = if scope_parts.is_empty() {
		"cluster".to_owned()
	} else {
		scope_parts.into_iter().collect::<Vec<_>>().join(",")
	};
	if scope.len() > 48 {
		scope.truncate(48);
	}
	format!("{storage_class}:{driver}:{scope}:{digest}")
}

fn label_selector_matches(selector: &V, labels: &HashMap<String, String>) -> bool {
	if let Some(map) = selector["matchLabels"].as_object() {
		for (k, v) in map {
			if labels.get(k).map(String::as_str) != v.as_str() {
				return false;
			}
		}
	}
	if let Some(exprs) = selector["matchExpressions"].as_array() {
		for expr in exprs {
			let key = expr["key"].as_str().unwrap_or("");
			let op = expr["operator"].as_str().unwrap_or("");
			let vals: Vec<&str> = expr["values"]
				.as_array()
				.into_iter()
				.flatten()
				.filter_map(V::as_str)
				.collect();
			let actual = labels.get(key).map(String::as_str);
			let matched = match op {
				"In" => actual.is_some_and(|v| vals.contains(&v)),
				"NotIn" => actual.is_none_or(|v| !vals.contains(&v)),
				"Exists" => actual.is_some(),
				"DoesNotExist" => actual.is_none(),
				_ => false,
			};
			if !matched {
				return false;
			}
		}
	}
	true
}

fn pool_free_bytes(
	pv: &V,
	claim: &V,
	pod: &V,
	csi_items: &[V],
	storage_class: &str,
	nodes_by_name: &HashMap<String, HashMap<String, String>>,
) -> Option<u64> {
	let spec = &pv["spec"];
	let effective_class = spec["storageClassName"]
		.as_str()
		.filter(|s| !s.is_empty())
		.or_else(|| {
			claim["spec"]["storageClassName"]
				.as_str()
				.filter(|s| !s.is_empty())
		})
		.unwrap_or(storage_class);
	if effective_class.is_empty() {
		return None;
	}
	let node_name = pod["spec"]["nodeName"].as_str().unwrap_or("");
	let driver = pv_driver(pv);
	let local_driver = LOCAL_STORAGE_DRIVERS.contains(&driver.as_str());
	let has_pv_terms = spec["nodeAffinity"]["required"]["nodeSelectorTerms"]
		.as_array()
		.is_some_and(|t| !t.is_empty());
	let mut labels = nodes_by_name.get(node_name).cloned().unwrap_or_default();
	if !node_name.is_empty() {
		labels
			.entry("kubernetes.io/hostname".into())
			.or_insert_with(|| node_name.to_owned());
	}
	let mut best: Option<u64> = None;
	for item in csi_items {
		if item["storageClassName"].as_str() != Some(effective_class) {
			continue;
		}
		let selector = &item["nodeTopology"];
		let has_selector = selector["matchLabels"]
			.as_object()
			.is_some_and(|m| !m.is_empty())
			|| selector["matchExpressions"]
				.as_array()
				.is_some_and(|a| !a.is_empty());
		if (has_pv_terms || local_driver) && !has_selector {
			continue;
		}
		if has_selector && !label_selector_matches(selector, &labels) {
			continue;
		}
		if let Some(bytes) = item["capacity"].as_str().and_then(memory_bytes) {
			best = Some(best.map_or(bytes, |prev| prev.max(bytes)));
		}
	}
	best
}

/// The bytes a claim requests, and the bytes its volume has.
fn claim_storage_bytes(claim: &PersistentVolumeClaim) -> Option<(u64, u64)> {
	let requested = live::requested_storage(claim)?;
	let provisioned = claim
		.status
		.as_ref()
		.and_then(|s| s.capacity.as_ref())
		.and_then(|c| c.get("storage"))
		.and_then(|q| memory_bytes(&q.0))
		.unwrap_or(requested);
	Some((requested, provisioned))
}

pub(super) fn pod_claim_name(pod: &Pod) -> Option<String> {
	let volume = pod
		.spec
		.as_ref()?
		.volumes
		.as_ref()?
		.iter()
		.find(|v| v.name == "scratch")?;
	if let Some(pvc) = volume.persistent_volume_claim.as_ref() {
		return Some(pvc.claim_name.clone());
	}
	if volume.ephemeral.is_some() {
		return pod.metadata.name.as_deref().map(live::claim_name);
	}
	None
}

impl Controller {
	pub(crate) async fn sample_storage(&self) {
		if !self.config["node_guard"].is_object() {
			return;
		}
		let Ok(pods) = self.kube.list(live::LAYER).await else {
			return;
		};
		if pods.is_empty() {
			if let Ok(mut guard) = self.storage_samples.lock() {
				guard.clear();
			}
			return;
		}
		let Ok(claims) = self.kube.list_claims(live::LAYER).await else {
			return;
		};
		let claims_by_name: HashMap<String, PersistentVolumeClaim> = claims
			.into_iter()
			.filter_map(|c| c.metadata.name.clone().map(|n| (n, c)))
			.collect();
		let now_secs = now();
		let mut seen = BTreeSet::new();
		for pod in pods {
			if pod.metadata.deletion_timestamp.is_some()
				|| pod.status.as_ref().and_then(|s| s.phase.as_deref()) != Some("Running")
			{
				continue;
			}
			let Some(binding) = live::placement(&pod) else {
				continue;
			};
			let uuid = |k: &str| binding[k].as_str().and_then(|s| Uuid::parse_str(s).ok());
			let (Some(pod_id), Some(gen_id), Some(layer_id)) = (
				uuid("pod_id"),
				binding["pod_generation"].as_u64(),
				uuid("layer_id"),
			) else {
				continue;
			};
			let key = (pod_id, gen_id);
			seen.insert(key);
			let Some(claim_name) = pod_claim_name(&pod) else {
				continue;
			};
			let Some(claim) = claims_by_name.get(&claim_name) else {
				continue;
			};
			let Some(claim_uid) = claim.metadata.uid.as_deref() else {
				continue;
			};
			let Some(vol_name) = claim.spec.as_ref().and_then(|s| s.volume_name.as_deref()) else {
				continue;
			};
			let Ok(Some(pv)) = self.kube.volume(vol_name).await else {
				continue;
			};
			let Ok(pod_val) = serde_json::to_value(&pod) else {
				continue;
			};
			let Ok(claim_val) = serde_json::to_value(claim) else {
				continue;
			};
			let Ok(pv_val) = serde_json::to_value(&pv) else {
				continue;
			};
			let Some(node) = pod.spec.as_ref().and_then(|s| s.node_name.as_deref()) else {
				continue;
			};
			let Ok(guard) = self.guard_name(node).await else {
				continue;
			};
			let cid = pod
				.status
				.as_ref()
				.and_then(|s| s.container_statuses.as_ref())
				.and_then(|l| l.iter().find(|c| c.name == "execution"))
				.and_then(|c| c.container_id.as_deref())
				.and_then(|s| s.strip_prefix("containerd://"));
			let (Some(cid), Some(pod_uid), Some(pod_name)) = (
				cid,
				pod.metadata.uid.as_deref(),
				pod.metadata.name.as_deref(),
			) else {
				continue;
			};
			let Some(area) = pod_name
				.get(8..40)
				.and_then(|s| Uuid::parse_str(s).ok())
				.map(|u| u.to_string())
			else {
				continue;
			};
			let epoch = pod
				.metadata
				.annotations
				.as_ref()
				.and_then(|m| m.get("aidash.run/epoch"))
				.and_then(|s| s.parse::<u64>().ok())
				.unwrap_or(1);
			let image = pod
				.spec
				.as_ref()
				.and_then(|s| s.containers.first())
				.and_then(|c| c.image.as_deref())
				.unwrap_or("");
			let input = json!({
				"action": "v2_storage_usage",
				"protocol": "aidash-runner/2",
				"area_id": area,
				"pod_uid": pod_uid,
				"pod_name": pod_name,
				"container_name": "execution",
				"container_id": cid,
				"epoch": epoch,
				"image": image,
				"volume_name": vol_name,
			});
			let Ok(usage) = self.guard_call(&guard, &input).await else {
				continue;
			};
			let (Some(cap), Some(used), Some(avail)) = (
				usage["capacity_bytes"].as_u64(),
				usage["used_bytes"].as_u64(),
				usage["available_bytes"].as_u64(),
			) else {
				continue;
			};
			let pool_id = pv_pool_id(&pv_val, &claim_val, &pod_val);
			let sample = StorageSample {
				layer_id,
				claim_uid: claim_uid.to_owned(),
				pool_id,
				observed_at: usage["observed_at"].as_i64().unwrap_or(now_secs as i64),
				sampled_at: now_secs,
				capacity_bytes: cap,
				used_bytes: used,
				available_bytes: avail,
			};
			if let Ok(mut map) = self.storage_samples.lock() {
				map.insert(key, sample);
			}
		}
		if let Ok(mut map) = self.storage_samples.lock() {
			map.retain(|k, _| seen.contains(k));
		}
	}

	pub(crate) async fn storage(&self) -> Reply<StorageCapacity> {
		let configured = |key: &str| {
			self.config
				.get(key)
				.and_then(V::as_u64)
				.map_or(Ok(1 << 30), |n| if n == 0 { Err(bad()) } else { Ok(n) })
		};
		let unit_bytes = configured("storage_unit_bytes")?;
		let minimum_bytes = configured("storage_minimum_bytes")?;
		let Some(storage_class) = self
			.config
			.get("storage_class")
			.and_then(V::as_str)
			.filter(|s| !s.is_empty())
		else {
			return Ok(StorageCapacity {
				adaptive: false,
				minimum_bytes,
				unit_bytes,
				largest_free_bytes: None,
				layers: self.storage_layers(&[], "").await?,
			});
		};
		let (class, csi_items) = tokio::try_join!(
			self.kube.get_storage_class(storage_class),
			self.kube.list_csi_storage_capacities()
		)
		.map_err(|_| unavailable())?;
		let provisioner = class
			.as_ref()
			.and_then(|v| v["provisioner"].as_str())
			.unwrap_or("");
		let online_expansion = class.as_ref().is_some_and(|v| {
			v["allowVolumeExpansion"] == true && provisioner != "kubernetes.io/no-provisioner"
		});
		let matching: Vec<&V> = csi_items
			.iter()
			.filter(|i| i["storageClassName"].as_str() == Some(storage_class))
			.collect();
		let csi_trustworthy = !matching.is_empty()
			&& (!LOCAL_STORAGE_DRIVERS.contains(&provisioner)
				|| matching.iter().all(|i| {
					i["nodeTopology"]["matchLabels"]
						.as_object()
						.is_some_and(|m| !m.is_empty())
						|| i["nodeTopology"]["matchExpressions"]
							.as_array()
							.is_some_and(|a| !a.is_empty())
				}));
		Ok(StorageCapacity {
			adaptive: self.config["node_guard"].is_object() && online_expansion && csi_trustworthy,
			minimum_bytes: minimum_bytes.max(minimum_storage_bytes(&matching).unwrap_or(0)),
			unit_bytes,
			largest_free_bytes: largest_free_bytes(&matching),
			layers: self.storage_layers(&csi_items, storage_class).await?,
		})
	}

	async fn storage_layers(
		&self,
		csi_items: &[V],
		storage_class: &str,
	) -> Reply<Vec<StorageReading>> {
		let now_secs = now();
		let samples: Vec<((Uuid, u64), StorageSample)> = self
			.storage_samples
			.lock()
			.map_err(|_| unavailable())?
			.iter()
			.filter(|(_, s)| now_secs.saturating_sub(s.sampled_at) <= STORAGE_SAMPLE_TTL_SECONDS)
			.map(|(key, s)| (*key, s.clone()))
			.collect();
		if samples.is_empty() {
			return Ok(vec![]);
		}
		let (pods, claims, nodes) = tokio::try_join!(
			self.kube.list(live::LAYER),
			self.kube.list_claims(live::LAYER),
			self.kube.list_nodes()
		)
		.map_err(|_| unavailable())?;
		let pods: HashMap<String, Pod> = pods
			.into_iter()
			.filter_map(|p| p.metadata.name.clone().map(|n| (n, p)))
			.collect();
		let claims: HashMap<String, PersistentVolumeClaim> = claims
			.into_iter()
			.filter_map(|c| c.metadata.name.clone().map(|n| (n, c)))
			.collect();
		let nodes_by_name: HashMap<String, HashMap<String, String>> = nodes
			.into_iter()
			.filter_map(|n| {
				let name = n["metadata"]["name"].as_str()?.to_owned();
				let labels = n["metadata"]["labels"]
					.as_object()
					.map(|m| {
						m.iter()
							.filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
							.collect()
					})
					.unwrap_or_default();
				Some((name, labels))
			})
			.collect();
		let mut layers = Vec::new();
		for ((pod_id, generation), sample) in samples {
			let pod_name = name(&json!({"pod_id": pod_id, "pod_generation": generation}));
			let claim_name = live::claim_name(&pod_name);
			let (Some(pod), Some(claim)) = (pods.get(&pod_name), claims.get(&claim_name)) else {
				continue;
			};
			let Some((requested_bytes, provisioned_bytes)) = claim_storage_bytes(claim) else {
				continue;
			};
			let Some(volume) = claim.spec.as_ref().and_then(|s| s.volume_name.as_deref()) else {
				continue;
			};
			let Some(pv) = self.kube.volume(volume).await.map_err(|_| unavailable())? else {
				continue;
			};
			let free_bytes = pool_free_bytes(
				&json!(pv),
				&json!(claim),
				&json!(pod),
				csi_items,
				storage_class,
				&nodes_by_name,
			);
			layers.push(StorageReading {
				pod_id,
				generation: generation as i64,
				layer_id: sample.layer_id,
				claim_uid: sample.claim_uid,
				pool_id: sample.pool_id,
				free_bytes,
				observed_at: sample.observed_at,
				capacity_bytes: sample.capacity_bytes,
				used_bytes: sample.used_bytes,
				available_bytes: sample.available_bytes,
				requested_bytes,
				provisioned_bytes,
			});
		}
		Ok(layers)
	}

	/// Grow the volume of a running Task Pod. The claim's own spec says how
	/// large it already is, so a resend settles and a shrink is stale.
	pub(crate) async fn expand_volume(&self, request: ExpandRequest) -> Reply<ExpandResponse> {
		let generation = u64::try_from(request.generation)
			.ok()
			.filter(|&n| n > 0)
			.ok_or_else(bad)?;
		let max = self.config["max_capacity_bytes"].as_u64().unwrap_or(0);
		let target = request.target_bytes;
		if request.claim_uid.is_empty()
			|| request.pool_id.is_empty()
			|| target == 0
			|| target > i64::MAX as u64
			|| max > 0 && target > max
		{
			return Err(bad());
		}
		let pod_id = request.pod_id.to_string();
		let incarnation = json!({"pod_id":pod_id,"pod_generation":generation});
		let pod_name = name(&incarnation);
		let claim_name = live::claim_name(&pod_name);
		self.refuse_retired(&incarnation)?;
		let _lock = self.pod_lock(&pod_id)?.lock_owned().await;
		// The Pod and claim below prove the rest. A lease file would fail here for
		// good once the Runner has lost its journal (ADR 0217).
		if self.stop_recorded(&incarnation)? {
			return Err(stale());
		}
		let (pod, claim) =
			tokio::try_join!(self.kube.get(&pod_name), self.kube.get_claim(&claim_name))
				.map_err(|_| unavailable())?;
		let (Some(pod), Some(claim)) = (pod, claim) else {
			return Err(stale());
		};
		let placement = live::placement(&pod).ok_or_else(stale)?;
		if pod.metadata.deletion_timestamp.is_some()
			|| pod.status.as_ref().and_then(|s| s.phase.as_deref()) != Some("Running")
			|| placement["pod_id"] != incarnation["pod_id"]
			|| placement["pod_generation"] != incarnation["pod_generation"]
			|| placement["layer_id"] != json!(request.layer_id)
			|| pod_claim_name(&pod).as_deref() != Some(claim_name.as_str())
			|| claim.metadata.deletion_timestamp.is_some()
			|| claim.metadata.uid.as_ref() != Some(&request.claim_uid)
		{
			return Err(stale());
		}
		let phase = claim.status.as_ref().and_then(|s| s.phase.as_deref());
		let volume_name = claim
			.spec
			.as_ref()
			.and_then(|s| s.volume_name.as_deref())
			.filter(|s| !s.is_empty() && phase.is_none_or(|p| p == "Bound"))
			.ok_or_else(|| {
				refusal(
					StatusCode::CONFLICT,
					Code::PodUnavailable,
					"Task Layer claim is not bound",
				)
			})?;
		let pv: PersistentVolume = self
			.kube
			.volume(volume_name)
			.await
			.map_err(|_| unavailable())?
			.ok_or_else(stale)?;
		let bound = pv
			.spec
			.as_ref()
			.and_then(|s| s.claim_ref.as_ref())
			.and_then(|r| r.uid.as_ref());
		if bound != Some(&request.claim_uid)
			|| pv_pool_id(&json!(pv), &json!(claim), &json!(pod)) != request.pool_id
		{
			return Err(stale());
		}

		let held = claim_storage_bytes(&claim).ok_or_else(unavailable)?;
		let answer = |(requested_bytes, provisioned_bytes): (u64, u64), rejected: bool| {
			Ok(ExpandResponse {
				request: request.clone(),
				requested_bytes,
				provisioned_bytes,
				rejected,
			})
		};
		if target < held.0 {
			return Err(stale());
		}
		if target == held.0 {
			return answer(held, false);
		}
		let patch = json!({
			"metadata": {
				"uid": request.claim_uid,
				"resourceVersion": claim.metadata.resource_version,
			},
			"spec": {"resources": {"requests": {"storage": target.to_string()}}},
		});
		match self.kube.patch_claim(&claim_name, patch).await {
			Ok(patched) => answer(
				claim_storage_bytes(&patched).unwrap_or((target, held.1)),
				false,
			),
			Err(error) if refused(&error) => {
				// The API refused it for good only if the claim is as it was.
				let now = self
					.kube
					.get_claim(&claim_name)
					.await
					.map_err(|_| unavailable())?
					.ok_or_else(unavailable)?;
				if now.metadata.uid.as_ref() != Some(&request.claim_uid)
					|| claim_storage_bytes(&now) != Some(held)
				{
					return Err(unavailable());
				}
				answer(held, true)
			}
			Err(_) => Err(unavailable()),
		}
	}
}

/// Admission, quota and validation answers; a conflict or a lost connection
/// says nothing about the size itself.
fn refused(error: &anyhow::Error) -> bool {
	matches!(
		error.downcast_ref::<kube::Error>(),
		Some(kube::Error::Api(status)) if matches!(status.code, 403 | 422)
	)
}

fn largest_free_bytes(matching: &[&V]) -> Option<u64> {
	matching
		.iter()
		.filter_map(|item| {
			let cap = item["capacity"].as_str().and_then(memory_bytes);
			let max_vol = item["maximumVolumeSize"].as_str().and_then(memory_bytes);
			match (cap, max_vol) {
				(Some(a), Some(b)) => Some(a.min(b)),
				(Some(a), None) | (None, Some(a)) => Some(a),
				(None, None) => None,
			}
		})
		.max()
}

fn minimum_storage_bytes(matching: &[&V]) -> Option<u64> {
	matching
		.iter()
		.filter_map(|item| item["minimumVolumeSize"].as_str().and_then(memory_bytes))
		.filter(|&bytes| bytes > 0)
		.max()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn largest_free_bytes_bounds_capacity_by_maximum_volume_size() {
		let a = json!({"capacity": "100Gi", "maximumVolumeSize": "20Gi"});
		let b = json!({"capacity": "15Gi", "maximumVolumeSize": "50Gi"});
		let c = json!({"capacity": "12Gi"});
		let items = vec![&a, &b, &c];
		assert_eq!(largest_free_bytes(&items), Some(20_u64 << 30));
	}

	#[test]
	fn minimum_storage_bytes_uses_minimum_volume_size_not_maximum() {
		let a = json!({"capacity": "100Gi", "maximumVolumeSize": "500Gi"});
		let b =
			json!({"capacity": "100Gi", "minimumVolumeSize": "2Gi", "maximumVolumeSize": "500Gi"});
		let c =
			json!({"capacity": "100Gi", "minimumVolumeSize": "4Gi", "maximumVolumeSize": "500Gi"});
		assert_eq!(minimum_storage_bytes(&[&a]), None);
		assert_eq!(minimum_storage_bytes(&[&a, &b, &c]), Some(4_u64 << 30));
	}
}
