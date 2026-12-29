# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

"""Small trusted CLI/API boundary used by the lifecycle controller."""

from contextlib import contextmanager
from contextvars import ContextVar
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import time
import urllib.error
import urllib.parse
import urllib.request

DEADLINE = ContextVar("controller_deadline", default=None)


class OperationDeadline(BaseException):
    """Stop retry loops and release the lock before the runner's hard timeout."""


class CommandError(RuntimeError):
    """Keep captured output private until an owner extracts safe diagnostics."""

    def __init__(self, executable, returncode, stdout, stderr):
        super().__init__(f"{executable} failed (exit {returncode}); no private command output was logged")
        self.returncode = returncode
        self.stdout = stdout
        self.stderr = stderr


@contextmanager
def operation_budget(seconds):
    token = DEADLINE.set(time.monotonic() + seconds)
    try:
        yield
    finally:
        DEADLINE.reset(token)


def trusted_revision():
    """Commit of this trusted checkout; every job of one run checks out the same."""
    root = Path(__file__).resolve().parents[4]
    return subprocess.check_output(["git", "-C", str(root), "rev-parse", "HEAD"], text=True).strip()


def bounded_timeout(seconds):
    deadline = DEADLINE.get()
    if deadline is None:
        return seconds
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise OperationDeadline("controller operation deadline reached")
    return min(seconds, remaining)


def run(*args, data=None, timeout=900, env=None):
    timeout = bounded_timeout(timeout)
    with subprocess.Popen(
        [str(arg) for arg in args],
        stdin=subprocess.PIPE if data is not None else subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        start_new_session=True,
        env=None if env is None else dict(os.environ, **env),
    ) as process:
        try:
            output, error = process.communicate(data, timeout=timeout)
        except BaseException:
            # Terraform needs an opportunity to persist state/unlock. Stop the
            # whole CLI process group before releasing the lifecycle lock.
            try:
                os.killpg(process.pid, signal.SIGINT)
            except ProcessLookupError:
                pass
            try:
                process.communicate(timeout=15)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                process.communicate(timeout=5)
            bounded_timeout(1)
            raise
    if process.returncode:
        raise CommandError(args[0], process.returncode, output, error)
    return output


def github(path):
    return json.loads(run("gh", "api", path))


def retire_provider_credentials(configuration, identity):
    """Delete only this environment's dynamic secrets before losing its inventory.

    Authenticated deployment has bootstrap-only list/delete permissions, never
    payload access. Listing is project-scoped; filtering and deletion are exact
    environment-prefix operations. Collect all pages before deleting anything.
    """
    project = configuration.get("byok_project_id", "")
    if not project:
        return 0
    if not re.fullmatch(r"develop|test|pr-[1-9][0-9]*|production", identity) or identity == "production" and configuration.get("deployment_tier") != "production":
        raise ValueError("invalid Provider Credential retirement environment")
    number = run(
        "gcloud", "projects", "describe", project,
        "--format=value(projectNumber)", timeout=30,
    ).decode().strip()
    if not re.fullmatch(r"[0-9]+", number):
        raise RuntimeError("BYOK project number is unavailable")
    token = run("gcloud", "auth", "print-access-token", timeout=30).decode().strip()
    if not token:
        raise RuntimeError("deployment authentication is unavailable")
    parent = f"projects/{number}/secrets/"
    prefix = parent + f"aidash-{identity}-cred-"

    def call(method, resource):
        request = urllib.request.Request(
            "https://secretmanager.googleapis.com/v1/" + resource,
            method=method,
            headers={"Authorization": "Bearer " + token},
        )
        with urllib.request.urlopen(request, timeout=bounded_timeout(60)) as response:
            return response.read()

    def inventory():
        names, pages = set(), set()
        page = ""
        while True:
            query = urllib.parse.urlencode({"pageSize": 1000, "pageToken": page})
            result = json.loads(call("GET", parent.rstrip("/") + "?" + query))
            for secret in result.get("secrets", []):
                name = secret.get("name", "")
                if not re.fullmatch(re.escape(parent) + r"[A-Za-z0-9_-]+", name):
                    raise RuntimeError("unexpected BYOK inventory resource")
                if name.startswith(prefix):
                    names.add(name)
            page = result.get("nextPageToken", "")
            if not page:
                return sorted(names)
            if page in pages:
                raise RuntimeError("BYOK inventory pagination did not advance")
            pages.add(page)

    names = inventory()
    for name in names:
        try:
            call("DELETE", name)
        except urllib.error.HTTPError as error:
            if error.code != 404:
                raise
    if inventory():
        raise RuntimeError("Provider Credential retirement is incomplete")
    return len(names)


class Store:
    def __init__(self, bucket):
        self.bucket = bucket

    def call(self, method, path, data=None):
        token = run("gcloud", "auth", "print-access-token", timeout=30).decode().strip()
        request = urllib.request.Request(
            "https://storage.googleapis.com/" + path,
            data=data,
            method=method,
            headers={
                "Authorization": "Bearer " + token,
                "Content-Type": "application/json",
            },
        )
        with urllib.request.urlopen(request, timeout=bounded_timeout(60)) as response:
            return response.read()

    def read(self, key):
        encoded = urllib.parse.quote(key, safe="")
        try:
            meta = json.loads(
                self.call("GET", f"storage/v1/b/{self.bucket}/o/{encoded}")
            )
            data = self.call(
                "GET",
                f"storage/v1/b/{self.bucket}/o/{encoded}?alt=media&generation={meta['generation']}",
            )
            return json.loads(data), meta["generation"]
        except urllib.error.HTTPError as error:
            if error.code != 404:
                raise
            return None, "0"

    def write(self, key, value, generation):
        query = urllib.parse.urlencode(
            {"uploadType": "media", "name": key, "ifGenerationMatch": generation}
        )
        return json.loads(
            self.call(
                "POST",
                f"upload/storage/v1/b/{self.bucket}/o?{query}",
                json.dumps(value, sort_keys=True).encode(),
            )
        )["generation"]

    def mutate(self, callback):
        for _ in range(10):
            state, generation = self.read("lifecycle/state.json")
            new, result = callback(state or {"environments": {}})
            try:
                self.write("lifecycle/state.json", new, generation)
                return result
            except urllib.error.HTTPError as error:
                if error.code != 412:
                    raise
        raise RuntimeError("lifecycle state changed repeatedly; retry the operation")

    @contextmanager
    def lock(self, wait_seconds=0):
        key = "lifecycle/apply.lock"
        deadline = time.monotonic() + wait_seconds
        while True:
            try:
                generation = self.write(
                    key, {"run_id": os.environ.get("GITHUB_RUN_ID", "local")}, "0"
                )
                break
            except urllib.error.HTTPError as error:
                if error.code != 412:
                    raise
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise RuntimeError(
                        "lifecycle lock is busy; retry after its owner finishes"
                    ) from error
                time.sleep(min(5, remaining))
        try:
            yield
        finally:
            encoded = urllib.parse.quote(key, safe="")
            # Reserve a fresh bounded budget for authenticated release, even
            # after the operation exhausted its own wall-clock allowance.
            with operation_budget(90):
                self.call(
                    "DELETE",
                    f"storage/v1/b/{self.bucket}/o/{encoded}?ifGenerationMatch={generation}",
                )


def private_json(path, value):
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(descriptor, "w") as file:
        json.dump(value, file)


NODE_POOL = re.compile(r'module\.environment\["([^"]+)"\]\.google_container_node_pool\.')


def fence_change(change, retiring, starting):
    """Refuse plans that destroy shared/retained resources or start a stopped Environment."""
    kind, actions = change["type"], set(change["change"]["actions"])
    if kind in {"google_kms_key_ring", "google_kms_crypto_key", "google_kms_crypto_key_version"} and "delete" in actions:
        raise RuntimeError(
            "plan would destroy signing key material; transfer draft key state to bootstrap first"
        )
    if kind == "google_container_cluster" and "delete" in actions:
        raise RuntimeError("plan would delete the shared cluster")
    if kind == "google_sql_database_instance" and "delete" in actions:
        raise RuntimeError("plan would delete the Cloud SQL database instance")
    if kind != "google_container_node_pool":
        return
    match = NODE_POOL.match(change.get("address", ""))
    identity = match.group(1) if match else None
    # A replacement (e.g. Spot toggle) is part of an explicit start; a bare delete
    # is retirement only. The shared system pool is never deleted by automation.
    if "delete" in actions and identity not in retiring and not (
        "create" in actions and identity in starting
    ):
        raise RuntimeError("plan would delete a node pool without explicit retirement")
    if identity is None or "create" not in actions and "update" not in actions:
        return
    before = 0 if "create" in actions else (change["change"].get("before") or {}).get("node_count") or 0
    after = (change["change"].get("after") or {}).get("node_count") or 0
    if before == 0 and after > 0 and identity not in starting:
        raise RuntimeError(
            "plan would start an Environment node pool without a current explicit start authorization"
        )


class Terraform:
    def __init__(self, root, configuration):
        self.root = Path(root)
        self.configuration = configuration
        run(
            "terraform",
            f"-chdir={self.root}",
            "init",
            "-input=false",
            "-no-color",
            f"-backend-config=bucket={configuration['state_bucket']}",
            "-backend-config=prefix=terraform/environments",
        )

    def configuration_in_state(self, store):
        state, _ = store.read("terraform/environments/default.tfstate")
        if state is None:
            return {}
        value = state.get("outputs", {}).get("managed_configuration", {}).get("value")
        if value is None and state.get("resources"):
            raise RuntimeError(
                "Terraform state lacks managed_configuration; inspect partial apply before continuing"
            )
        # Keep the applied BYOK project authoritative until every environment
        # has retired its exact prefix. Changing this input earlier would make
        # cleanup target another project, or skip it, before removing IAM.
        outputs = state.get("outputs", {})
        environments = outputs.get("environments", {}).get("value") or {}
        applied_projects = {
            item.get("byok_project_id", "") for item in environments.values()
        }
        if value or environments:
            applied_projects.add(outputs.get("byok_project_id", {}).get("value", ""))
        configured_project = self.configuration.get("byok_project_id", "")
        if any(project and project != configured_project for project in applied_projects):
            raise RuntimeError(
                "Restore the applied BYOK project and retire all managed environments "
                "before changing byok_project_id"
            )
        # Outputs can be persisted before a partial apply creates its pools.
        # They record requested inputs, not proof that an Environment started.
        running = set()
        for resource in state.get("resources", []):
            if resource.get("mode") != "managed" or resource.get("type") != "google_container_node_pool":
                continue
            address = f'{resource.get("module") or ""}.{resource["type"]}.{resource["name"]}'
            match = NODE_POOL.match(address)
            if not match:
                continue
            for instance in resource.get("instances", []):
                if instance.get("deposed"):
                    continue
                count = (instance.get("attributes") or {}).get("node_count")
                if type(count) is not int or count < 0:
                    raise RuntimeError(
                        "Terraform state lacks a known Environment node count; inspect partial apply before continuing"
                    )
                if count > 0:
                    running.add(match.group(1))
        managed = {identity: dict(entry) for identity, entry in (value or {}).items()}
        for identity, entry in managed.items():
            if entry.get("running") and identity not in running:
                # Shared GCIP/broker applies must keep incomplete starts at zero.
                # Only the current lifecycle generation may authorize starting it.
                entry.update(running=False, published=False, address=None)
            if entry.get("kind") in {"develop", "pr"} and not entry.get("hostname_token"):
                # Keep old origins usable for stop/destroy and unaffected retained data.
                # A verified deployment replaces this map with its newly issued token.
                entry["legacy_hostname"] = True
        return managed

    def broker_configuration(self, environments):
        # Match Terraform's optional defaults and set ordering in persisted intent.
        brokers = self.configuration.get("credential_brokers", {})
        for key, value in brokers.items():
            # Terraform drops the unknown attribute from its intent output, so a
            # stale image would re-apply on every tick; refuse it instead (#151).
            if "image" in value:
                raise RuntimeError(
                    f"credential_brokers.{key}.image is not configurable: the broker image "
                    "digest comes from enterprise/infra/gcp/environments/broker-image.json"
                )
        return {
            key: self.normalized_broker(value)
            for key, value in brokers.items()
            if key in environments
        }

    @staticmethod
    def normalized_broker(value):
        signing = value.get("signing_version")
        versions = value.get("verification_versions")
        tenant_signing = value.get("tenant_secret_signing_version")
        tenant_versions = value.get("tenant_secret_verification_versions")
        if versions is None:
            versions = ["1"]
        if tenant_versions is None:
            tenant_versions = ["1"]
        if not isinstance(versions, (list, tuple, set)):
            raise RuntimeError("Broker verification versions must be a collection")
        if not isinstance(tenant_versions, (list, tuple, set)):
            raise RuntimeError("Tenant Secret broker verification versions must be a collection")
        return dict(
            value,
            enabled=value.get("enabled") or False,
            signing_version="1" if signing is None else str(signing),
            verification_versions=sorted({str(version) for version in versions}),
            tenant_secret_broker_service_account_email=value.get("tenant_secret_broker_service_account_email") or "",
            tenant_secret_signing_key_id=value.get("tenant_secret_signing_key_id") or "",
            tenant_secret_signing_version="1" if tenant_signing is None else str(tenant_signing),
            tenant_secret_verification_versions=sorted({str(version) for version in tenant_versions}),
        )

    def broker_configuration_in_state(self, store):
        state, _ = store.read("terraform/environments/default.tfstate")
        if state is None:
            return {}
        value = state.get("outputs", {}).get("managed_credential_brokers", {}).get("value")
        return None if value is None else {key: self.normalized_broker(broker) for key, broker in value.items()}

    def broker_configuration_changed(self, store, environments):
        previous = self.broker_configuration_in_state(store)
        # Legacy state has no broker-intent output. Apply once to reconcile any
        # old resources and establish the durable comparison for future ticks.
        return previous != self.broker_configuration(environments)

    def apply(self, environments, retiring=(), starting=(), before_apply=None):
        variables = {
            key: self.configuration[key]
            for key in (
                "project_id",
                "cloudflare_zone_id",
                "deploy_service_account",
                "domain",
            )
        }
        variables["byok_project_id"] = self.configuration.get("byok_project_id", "")
        variables.update(
            deployment_tier=self.configuration.get("deployment_tier", "nonproduction"),
            state_bucket=self.configuration.get("state_bucket", ""),
            nonproduction_project_id=self.configuration.get("nonproduction_project_id", ""),
            nonproduction_state_bucket=self.configuration.get("nonproduction_state_bucket", ""),
            production_hostname=urllib.parse.urlsplit(self.configuration.get("production_origin", "https://aidash.run")).hostname,
            staging_project_id=self.configuration.get("staging_project_id", ""),
            gke_backup_enabled=self.configuration.get("gke_backup_enabled", False),
        )
        variables["environments"] = environments
        variables["gcip_tenants"] = self.configuration.get("gcip_tenants", {})
        variables["gcip_idp_secrets"] = json.loads(os.environ.get("AIDASH_GCIP_IDP_SECRETS") or "{}")
        variables["credential_brokers"] = self.broker_configuration(environments)
        path = self.root / "controller.auto.tfvars.json"
        plan = self.root / "controller.tfplan"
        private_json(path, variables)
        try:
            run(
                "terraform",
                f"-chdir={self.root}",
                "plan",
                "-input=false",
                "-no-color",
                "-lock-timeout=120s",
                "-out=" + str(plan),
            )
            value = json.loads(
                run("terraform", f"-chdir={self.root}", "show", "-json", plan)
            )
            for change in value.get("resource_changes", []):
                fence_change(change, retiring, starting)
            if before_apply:
                before_apply(value)
            run(
                "terraform",
                f"-chdir={self.root}",
                "apply",
                "-input=false",
                "-no-color",
                plan,
                timeout=1800,
            )
        finally:
            path.unlink(missing_ok=True)
            plan.unlink(missing_ok=True)

    def outputs(self):
        return json.loads(
            run("terraform", f"-chdir={self.root}", "output", "-json", "environments")
        )

    def shared_outputs(self):
        """Cluster connection and shared Cloud SQL instance; empty before the first apply."""
        value = json.loads(run("terraform", f"-chdir={self.root}", "output", "-json"))
        return {
            key: (value.get(key) or {}).get("value")
            for key in ("cluster", "cloudsql")
        }
