use super::*;
use aidash_runner_protocol::canonical::canonical_json;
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
				exprs.sort_by(|a, b| canonical_json(a, true).cmp(&canonical_json(b, true)));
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

fn claim_storage_bytes(claim: &PersistentVolumeClaim) -> Option<(u64, u64)> {
	let req = claim
		.spec
		.as_ref()?
		.resources
		.as_ref()?
		.requests
		.as_ref()?
		.get("storage")
		.and_then(|q| memory_bytes(&q.0))?;
	let prov = claim
		.status
		.as_ref()
		.and_then(|s| s.capacity.as_ref())
		.and_then(|c| c.get("storage"))
		.and_then(|q| memory_bytes(&q.0))
		.unwrap_or(req);
	Some((req, prov))
}

fn pod_placement_annotation(pod: &Pod) -> Option<V> {
	pod.metadata
		.annotations
		.as_ref()?
		.get("aidash.run/task-placement")
		.and_then(|s| serde_json::from_str(s).ok())
}

fn pod_claim_name(pod: &Pod) -> Option<&str> {
	pod.spec
		.as_ref()?
		.volumes
		.as_ref()?
		.iter()
		.find(|v| v.name == "scratch")
		.and_then(|v| v.persistent_volume_claim.as_ref())
		.map(|p| p.claim_name.as_str())
}

fn same_pod_identity(a: &V, b: &V) -> bool {
	["pod_id", "pod_generation", "layer_id", "scratch_space_id"]
		.iter()
		.all(|k| !a[k].is_null() && a[k] == b[k])
}

impl Controller {
	pub(crate) async fn sample_storage(&self) {
		if !self.config["node_guard"].is_object() {
			return;
		}
		let Ok(pods) = self.kube.list("aidash.run/task-layer").await else {
			return;
		};
		if pods.is_empty() {
			if let Ok(mut guard) = self.storage_samples.lock() {
				guard.clear();
			}
			return;
		}
		let claims_by_name: HashMap<String, PersistentVolumeClaim> = self
			.kube
			.list_claims("aidash.run/task-layer")
			.await
			.unwrap_or_default()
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
			let Some(binding) = pod_placement_annotation(&pod) else {
				continue;
			};
			let (Some(pod_id), Some(gen_id), Some(layer_id)) = (
				binding["pod_id"].as_str(),
				binding["pod_generation"].as_u64(),
				binding["layer_id"].as_str(),
			) else {
				continue;
			};
			let key = (pod_id.to_owned(), gen_id);
			seen.insert(key.clone());
			let claim_name = format!("task-layer-{layer_id}");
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
			let sample = json!({
				"pod_id": pod_id,
				"generation": gen_id,
				"layer_id": layer_id,
				"claim_uid": claim_uid,
				"pool_id": pool_id,
				"observed_at": usage["observed_at"].as_u64().unwrap_or(now_secs),
				"sampled_at": now_secs,
				"capacity_bytes": cap,
				"used_bytes": used,
				"available_bytes": avail,
			});
			if let Ok(mut map) = self.storage_samples.lock() {
				map.insert(key, sample);
			}
		}
		if let Ok(mut map) = self.storage_samples.lock() {
			map.retain(|k, _| seen.contains(k));
		}
	}

	pub(crate) async fn storage_capacity(&self) -> Reply<Response> {
		let default_unit: u64 = 1 << 30;
		let unit_bytes = self
			.config
			.get("storage_unit_bytes")
			.and_then(V::as_u64)
			.unwrap_or(default_unit);
		let mut min_bytes = self
			.config
			.get("storage_minimum_bytes")
			.and_then(V::as_u64)
			.unwrap_or(default_unit);
		if unit_bytes == 0 || min_bytes == 0 {
			return Err(bad());
		}
		let Some(storage_class) = self
			.config
			.get("storage_class")
			.and_then(V::as_str)
			.filter(|s| !s.is_empty())
		else {
			let layers = self.storage_layers(&[], "").await;
			return Ok(Json(json!({
				"largest_free_bytes": V::Null,
				"adaptive": false,
				"minimum_bytes": min_bytes,
				"unit_bytes": unit_bytes,
				"layers": layers,
			}))
			.into_response());
		};
		let sc = self
			.kube
			.get_storage_class(storage_class)
			.await
			.ok()
			.flatten();
		let provisioner = sc
			.as_ref()
			.and_then(|v| v["provisioner"].as_str())
			.unwrap_or("");
		let online_expansion = sc.as_ref().is_some_and(|v| {
			v["allowVolumeExpansion"] == true && provisioner != "kubernetes.io/no-provisioner"
		});
		let csi_items = self
			.kube
			.list_csi_storage_capacities()
			.await
			.unwrap_or_default();
		let matching: Vec<&V> = csi_items
			.iter()
			.filter(|i| i["storageClassName"].as_str() == Some(storage_class))
			.collect();
		let largest = largest_free_bytes(&matching);
		if let Some(csi_min) = minimum_storage_bytes(&matching) {
			min_bytes = min_bytes.max(csi_min);
		}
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
		let adaptive = self.config["node_guard"].is_object() && online_expansion && csi_trustworthy;
		let layers = self.storage_layers(&csi_items, storage_class).await;
		Ok(Json(json!({
			"largest_free_bytes": largest,
			"adaptive": adaptive,
			"minimum_bytes": min_bytes,
			"unit_bytes": unit_bytes,
			"layers": layers,
		}))
		.into_response())
	}

	async fn storage_layers(&self, csi_items: &[V], storage_class: &str) -> Vec<V> {
		let now_secs = now();
		let snapshot: Vec<V> = self
			.storage_samples
			.lock()
			.map(|m| {
				m.values()
					.filter(|s| {
						s["sampled_at"].as_u64().is_some_and(|t| {
							now_secs.saturating_sub(t) <= STORAGE_SAMPLE_TTL_SECONDS
						})
					})
					.cloned()
					.collect()
			})
			.unwrap_or_default();
		if snapshot.is_empty() {
			return vec![];
		}
		let pods: HashMap<String, Pod> = self
			.kube
			.list("aidash.run/task-layer")
			.await
			.unwrap_or_default()
			.into_iter()
			.filter_map(|p| p.metadata.name.clone().map(|n| (n, p)))
			.collect();
		let claims: HashMap<String, PersistentVolumeClaim> = self
			.kube
			.list_claims("aidash.run/task-layer")
			.await
			.unwrap_or_default()
			.into_iter()
			.filter_map(|c| c.metadata.name.clone().map(|n| (n, c)))
			.collect();
		let nodes_by_name: HashMap<String, HashMap<String, String>> = self
			.kube
			.list_nodes()
			.await
			.unwrap_or_default()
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
		for sample in snapshot {
			let (Some(pod_id), Some(gen_id), Some(layer_id)) = (
				sample["pod_id"].as_str(),
				sample["generation"].as_u64(),
				sample["layer_id"].as_str(),
			) else {
				continue;
			};
			let p_name = name(&json!({"pod_id": pod_id, "pod_generation": gen_id}));
			let Some(pod) = pods.get(&p_name) else {
				continue;
			};
			let claim_name = format!("task-layer-{layer_id}");
			let Some(claim) = claims.get(&claim_name) else {
				continue;
			};
			let Some((requested_bytes, provisioned_bytes)) = claim_storage_bytes(claim) else {
				continue;
			};
			let Some(vol_name) = claim.spec.as_ref().and_then(|s| s.volume_name.as_deref()) else {
				continue;
			};
			let Ok(Some(pv)) = self.kube.volume(vol_name).await else {
				continue;
			};
			let (Ok(pv_val), Ok(claim_val), Ok(pod_val)) = (
				serde_json::to_value(&pv),
				serde_json::to_value(claim),
				serde_json::to_value(pod),
			) else {
				continue;
			};
			let free_bytes = pool_free_bytes(
				&pv_val,
				&claim_val,
				&pod_val,
				csi_items,
				storage_class,
				&nodes_by_name,
			);
			layers.push(json!({
				"pod_id": pod_id,
				"generation": gen_id,
				"layer_id": layer_id,
				"claim_uid": sample["claim_uid"],
				"pool_id": sample["pool_id"],
				"free_bytes": free_bytes,
				"observed_at": sample["observed_at"],
				"capacity_bytes": sample["capacity_bytes"],
				"used_bytes": sample["used_bytes"],
				"available_bytes": sample["available_bytes"],
				"requested_bytes": requested_bytes,
				"provisioned_bytes": provisioned_bytes,
			}));
		}
		layers
	}

	pub(crate) async fn expand_task_pod(&self, body: &V) -> Reply<V> {
		let obj = body.as_object().ok_or_else(bad)?;
		if obj.len() != 6
			|| ![
				"pod_id",
				"generation",
				"layer_id",
				"claim_uid",
				"pool_id",
				"target_bytes",
			]
			.iter()
			.all(|k| obj.contains_key(*k))
		{
			return Err(bad());
		}
		let pod_id = id(&body["pod_id"])?;
		let layer_id = id(&body["layer_id"])?;
		let generation = positive(&body["generation"])?;
		let claim_uid = body["claim_uid"]
			.as_str()
			.filter(|s| !s.is_empty())
			.ok_or_else(bad)?;
		let pool_id = body["pool_id"]
			.as_str()
			.filter(|s| !s.is_empty())
			.ok_or_else(bad)?;
		let target_bytes = positive(&body["target_bytes"])?;
		if let Some(max) = self
			.config
			.get("max_capacity_bytes")
			.and_then(V::as_u64)
			.filter(|&n| n > 0)
			&& target_bytes > max
		{
			return Err(bad());
		}
		let _lock = self.task_lock.lock().await;
		let dir = self.root.join("task-pods").join(pod_id);
		if load(&dir.join("retired.json"))?
			.as_u64()
			.is_some_and(|r| r >= generation)
		{
			return Err(stale());
		}
		let previous = load(&dir.join("placement.json"))?;
		if previous.is_null()
			|| previous["pod_generation"].as_u64() != Some(generation)
			|| previous["layer_id"].as_str() != Some(layer_id)
		{
			return Err(stale());
		}
		let journal = dir.join(allocation(&previous));
		for ended in ["stopped.json", "evicted.json", "retire.json"] {
			if journal
				.join(ended)
				.try_exists()
				.map_err(|_| unavailable())?
			{
				return Err(stale());
			}
		}
		let lease = load(&dir.join(format!("lease-{generation}.json")))?
			.as_u64()
			.unwrap_or(0);
		if lease <= now() {
			return Err(stale());
		}
		let pod_name = name(&previous);
		let pod = self
			.kube
			.get(&pod_name)
			.await
			.map_err(|_| unavailable())?
			.ok_or_else(stale)?;
		if pod.metadata.deletion_timestamp.is_some()
			|| pod.status.as_ref().and_then(|s| s.phase.as_deref()) != Some("Running")
		{
			return Err(stale());
		}
		let expected_claim = format!("task-layer-{layer_id}");
		let live_identity = pod_placement_annotation(&pod).ok_or_else(stale)?;
		if !same_pod_identity(&live_identity, &previous)
			|| pod_claim_name(&pod) != Some(expected_claim.as_str())
		{
			return Err(stale());
		}
		let claim = self
			.kube
			.get_claim(&expected_claim)
			.await
			.map_err(|_| unavailable())?
			.ok_or_else(stale)?;
		if claim.metadata.deletion_timestamp.is_some()
			|| claim.metadata.uid.as_deref() != Some(claim_uid)
		{
			return Err(stale());
		}
		let volume_name = claim
			.spec
			.as_ref()
			.and_then(|s| s.volume_name.as_deref())
			.filter(|s| !s.is_empty())
			.ok_or_else(|| {
				refusal(
					StatusCode::CONFLICT,
					Code::PodUnavailable,
					"Task Layer claim is not bound",
				)
			})?;
		if claim
			.status
			.as_ref()
			.and_then(|s| s.phase.as_deref())
			.is_some_and(|p| p != "Bound")
		{
			return Err(refusal(
				StatusCode::CONFLICT,
				Code::PodUnavailable,
				"Task Layer claim is not bound",
			));
		}
		let pv: PersistentVolume = self
			.kube
			.volume(volume_name)
			.await
			.map_err(|_| unavailable())?
			.ok_or_else(stale)?;
		if pv
			.spec
			.as_ref()
			.and_then(|s| s.claim_ref.as_ref())
			.and_then(|r| r.uid.as_deref())
			!= Some(claim_uid)
		{
			return Err(stale());
		}
		let (pv_val, claim_val, pod_val) = (
			serde_json::to_value(&pv).map_err(|_| unavailable())?,
			serde_json::to_value(&claim).map_err(|_| unavailable())?,
			serde_json::to_value(&pod).map_err(|_| unavailable())?,
		);
		if pv_pool_id(&pv_val, &claim_val, &pod_val) != pool_id {
			return Err(stale());
		}
		let (spec_bytes, status_bytes) = claim_storage_bytes(&claim).ok_or_else(unavailable)?;
		let storage_path = journal.join("storage.json");
		let prior_recorded = load(&storage_path)?.as_u64();
		let effective_recorded =
			prior_recorded.or_else(|| previous["capacity"]["storage_bytes"].as_u64());
		if effective_recorded.is_some_and(|r| target_bytes < r) || target_bytes < spec_bytes {
			return Err(stale());
		}
		if spec_bytes >= target_bytes {
			if prior_recorded != Some(target_bytes) {
				store(&storage_path, &target_bytes.into())?;
			}
			return Ok(json!({
				"pod_id": pod_id,
				"generation": generation,
				"layer_id": layer_id,
				"claim_uid": claim_uid,
				"pool_id": pool_id,
				"target_bytes": target_bytes,
				"requested_bytes": spec_bytes,
				"provisioned_bytes": status_bytes,
			}));
		}
		let unresolved = prior_recorded == Some(target_bytes);
		store(&storage_path, &target_bytes.into())?;
		let mut meta = json!({"uid": claim_uid});
		if let Some(rv) = claim.metadata.resource_version.as_deref() {
			meta["resourceVersion"] = json!(rv);
		}
		let patch = json!({
			"metadata": meta,
			"spec": {"resources": {"requests": {"storage": target_bytes.to_string()}}},
		});
		match self.kube.patch_claim(&expected_claim, patch).await {
			Ok(patched) => {
				let (req_bytes, prov_bytes) =
					claim_storage_bytes(&patched).unwrap_or((target_bytes, status_bytes));
				Ok(json!({
					"pod_id": pod_id,
					"generation": generation,
					"layer_id": layer_id,
					"claim_uid": claim_uid,
					"pool_id": pool_id,
					"target_bytes": target_bytes,
					"requested_bytes": req_bytes,
					"provisioned_bytes": prov_bytes,
				}))
			}
			Err(err) => {
				let msg = err.to_string().to_ascii_lowercase();
				let rejected = msg.contains("forbidden")
					|| msg.contains("invalid")
					|| msg.contains("quota")
					|| msg.contains("insufficient")
					|| msg.contains("exceeded");
				if !unresolved && rejected {
					if let Some(prev) = prior_recorded {
						let _ = store(&storage_path, &prev.into());
					} else {
						let _ = fs::remove_file(&storage_path);
					}
					if let Ok(Some(confirmed)) = self.kube.get_claim(&expected_claim).await
						&& confirmed.metadata.uid.as_deref() == Some(claim_uid)
						&& claim_storage_bytes(&confirmed) == Some((spec_bytes, status_bytes))
					{
						return Ok(json!({
							"pod_id": pod_id,
							"generation": generation,
							"layer_id": layer_id,
							"claim_uid": claim_uid,
							"pool_id": pool_id,
							"target_bytes": target_bytes,
							"rejected": true,
							"requested_bytes": spec_bytes,
							"provisioned_bytes": status_bytes,
						}));
					}
				}
				Err(unavailable())
			}
		}
	}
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
