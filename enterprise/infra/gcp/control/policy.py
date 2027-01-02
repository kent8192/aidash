# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

"""Pure lifecycle policy. No cloud calls, shell interpretation, or application writes."""

from copy import deepcopy
import re

SHA = re.compile(r"[0-9a-f]{40}")
ENVIRONMENT = re.compile(r"(?:develop|test|pr-[1-9][0-9]*|production)")
DEVELOP = re.compile(r"develop/[0-9]+\.[0-9]+\.[0-9]+")
IMAGE_KINDS = ("app", "sandbox", "nats", "control", "caddy", "inspector")
PREVIEW = re.compile(
    r"/preview (up|stop|destroy)(?: (spot|normal))?(?: ([0-9a-f]{40}))?"
)


class Refused(ValueError):
    """Invalid, stale, or unauthorized lifecycle request."""


def application_scope(backup, namespace="aidash-production"):
    """The completed Backup selected exactly the protected application."""
    return (
        backup.get("selectedApplications", {}).get("namespacedNames")
        == [{"namespace": namespace, "name": "aidash"}]
        and not any(
            field in backup
            for field in ("selectedNamespaces", "excludedNamespaces", "allNamespaces")
        )
    )


def validate_backup_metadata(backup, *, namespace="aidash-production", cluster, error_cls=ValueError):
    """Shared validation rule for Pre-update Backups and restore drill baselines.

    Accepts stateless zero-volume backups (`volumeCount == 0`) while keeping
    strict checks on resource counts, Secrets, permissive mode, application
    scope, cluster identity, and volume-flag consistency. Returns the validated
    non-negative integer `volumeCount`.
    """
    if backup.get("state") != "SUCCEEDED":
        raise error_cls("The Pre-update Backup has not succeeded")
    resource_count = backup.get("resourceCount", 0)
    if type(resource_count) is not int or resource_count <= 0:
        raise error_cls("The Pre-update Backup contains no resources")
    if backup.get("permissiveMode", False):
        raise error_cls("The Pre-update Backup was created in permissive mode")
    if not backup.get("containsSecrets"):
        raise error_cls("The Pre-update Backup contains no Secrets")
    volume_count = backup.get("volumeCount", 0)
    if type(volume_count) is not int or volume_count < 0:
        raise error_cls("The Pre-update Backup reports an invalid volumeCount")
    if volume_count > 0 and not backup.get("containsVolumeData"):
        raise error_cls("The Pre-update Backup reports inconsistent volume metadata")
    if not application_scope(backup, namespace=namespace):
        raise error_cls("The Pre-update Backup does not select the protected application")
    if backup.get("clusterMetadata", {}).get("cluster") != cluster:
        raise error_cls("The Pre-update Backup came from another cluster")
    return volume_count


def preview_command(body):
    match = PREVIEW.fullmatch(body.strip())
    if not match:
        return None
    action, mode, sha = match.groups()
    if action != "up" and (mode or sha):
        raise Refused("Only /preview up accepts a node pool mode or an approved SHA")
    return {"action": action, "mode": mode or "", "approved_sha": sha or ""}


def eligible_base(branch):
    return branch == "main" or bool(DEVELOP.fullmatch(branch))


def validate_request(request, production=False):
    if request["environment"] == "production":
        if not production or request["action"] not in {"up", "resume", "update"} or request.get("force") or request.get("mode") == "spot":
            raise Refused("Production permits only verified releases on normal capacity")
    elif production or not ENVIRONMENT.fullmatch(request["environment"]):
        raise Refused(
            "Environment does not belong to the isolated deployment tier"
        )
    if request["action"] not in {"create", "up", "resume", "stop", "destroy", "update"}:
        raise Refused("Unknown lifecycle action")
    if request.get("sha") and not SHA.fullmatch(request["sha"]):
        raise Refused("Source must resolve to an immutable full SHA")
    if request.get("mode", "") not in {"", "spot", "normal"}:
        raise Refused("Unknown provisioning model")
    if request["environment"] == "develop" and request.get("mode") == "spot":
        raise Refused("Shared development staging uses a normal (non-Spot) node pool")
    if request["action"] in {"create", "up", "resume", "update"} and not request.get(
        "sha"
    ):
        raise Refused("An authorized, CI-successful source is required")
    if request.get("fork") and request.get("approved_sha") != request.get("sha"):
        raise Refused("Fork deployment requires an explicit approval of this exact SHA")


def transition(state, request, incarnation, now, hostname_token="", production=False):
    """Accept intent under the lifecycle lock, before building a release.

    Sequence is a trusted GitHub run ID, not an issue-comment field. Tombstones
    retain it so old reruns cannot resurrect a retired environment.
    """
    validate_request(request, production=production)
    result = deepcopy(state)
    envs = result.setdefault("environments", {})
    identity = request["environment"]
    previous = envs.get(identity)
    sequence = int(request["sequence"])
    if previous and sequence <= previous["sequence"]:
        return result, False
    action = request["action"]
    exists = previous and previous["desired"] != "destroyed"
    if action == "stop" and not exists:
        # Fence an older create even if stop arrived first. An absent stop must
        # not invent an incomplete environment eligible for automatic updates.
        action = "destroy"
    if (
        action in {"create", "up"}
        and previous
        and not exists
        and previous.get("status") != "destroyed"
    ):
        raise Refused(
            "Retirement is still in progress; retry after owned resources are removed"
        )
    if action == "update":
        if not exists or identity == "test":
            return result, False
        if previous["source_ref"] != request["source_ref"]:
            return result, False
        if previous.get("fork") or request.get("fork"):
            return result, False
        if previous["sha"] == request["sha"]:
            return result, False
    if action == "resume" and not exists:
        raise Refused("The environment does not exist; use create")
    if action == "create" and exists:
        if (
            previous["sha"] != request["sha"]
            or previous["source_ref"] != request["source_ref"]
        ):
            raise Refused(
                "Create cannot replace retained data; use an explicit resume with a source or destroy"
            )
        return result, False
    kind = "pr" if identity.startswith("pr-") else identity
    entry = (
        deepcopy(previous)
        if exists
        else {
            "kind": kind,
            "incarnation": incarnation,
            "desired": "stopped",
            "spot": kind not in {"develop", "production"},
            "applied": None,
            "release": None,
            "status": "absent",
            "published": False,
        }
    )
    if kind in {"develop", "pr"} and not entry.get("hostname_token") and hostname_token:
        if not re.fullmatch(r"[a-f0-9]{32}", hostname_token):
            raise Refused("Invalid controller-generated hostname token")
        entry["hostname_token"] = hostname_token
    entry.pop("outcome_at", None)
    if action != "update":
        entry.pop("failed_deployment_at", None)
    entry.pop("outcome_run_id", None)
    entry.pop("outcome_trusted_sha", None)
    entry.pop("outcome_published", None)
    entry.pop("pre_update_backup", None)
    entry.pop("writers_started", None)
    entry.pop("staging_publication_run_id", None)
    entry.pop("staging_verified_at", None)
    entry.pop("staging_publication_pending", None)
    # An update never wakes a stopped Environment, so it must not weaken a stop
    # still waiting to run. Dropping `force` would send an interrupted forced
    # stop through the seal, which restarts the writers it was keeping down.
    stop_pending = (
        action == "update"
        and previous["desired"] == "stopped"
        and previous.get("status") != "stopped"
    )
    entry.update(
        sequence=sequence,
        generation=(previous or {}).get("generation", 0) + 1,
        force=bool(request.get("force")) or (stop_pending and bool(previous.get("force"))),
        requested_at=now,
        last_action=action,
    )
    if action in {"create", "up", "resume", "update"}:
        if kind == "develop" and not DEVELOP.fullmatch(request["source_ref"]):
            raise Refused("Development staging must follow develop/x.y.z")
        if exists and kind != "test" and entry["source_ref"] != request["source_ref"]:
            raise Refused(
                "Retargeting a retained staging environment requires destroy/create"
            )
        if entry.get("sha") != request["sha"]:
            entry["release"] = None
        entry.update(
            {
                key: request.get(key, "")
                for key in ("sha", "source_ref", "source_repo", "fork", "approved_sha")
            }
        )
        for key in ("main_sha", "release_pr", "ci_run_id", "last_comment_at"):
            if key in request:
                entry[key] = request[key]
        if action != "update":
            entry["desired"] = "running"
            entry["start_pending"] = True
            entry["keepalive_at"] = now
            if request.get("mode"):
                entry["spot"] = request["mode"] == "spot"
        # An update records a pending source even while stopped, but never wakes it.
    else:
        entry["desired"] = "destroyed" if action == "destroy" else "stopped"
        entry["start_pending"] = False
    entry["status"] = "requested"
    envs[identity] = entry
    # A second PR waits. Do not replace another PR or erase its retained data.
    if kind == "pr" and entry["desired"] == "running":
        owners = [
            key
            for key, value in envs.items()
            if key != identity
            and value["kind"] == "pr"
            and (value.get("applied") or {}).get("running")
        ]
        if owners:
            entry["status"] = "waiting_for_pr_slot"
    return result, True


def current_release(entry, trusted):
    """The retained release, only if the reconciling trusted revision built it.

    Privileged images (control, nats) speak protocols with the charts and
    controller of the same trusted commit; a release from another commit is
    never combined with them and must be rebuilt.
    """
    release = entry.get("release")
    return release if release and release.get("trusted_sha") == trusted else None


def build_needed(entry, trusted):
    return entry["desired"] == "running" and not current_release(entry, trusted)


def attach_release(state, identity, generation, release, trusted):
    result = deepcopy(state)
    entry = result["environments"].get(identity)
    if not entry or entry["generation"] != generation or entry["desired"] != "running":
        return result, False
    if release["source_sha"] != entry["sha"]:
        raise Refused("Build source does not match current authorized intent")
    if release.get("trusted_sha") != trusted:
        raise Refused("Build trusted revision does not match the reconciling controller")
    if set(release["images"]) != set(IMAGE_KINDS):
        raise Refused("Release must contain exactly the supported runtime images")
    for name in IMAGE_KINDS:
        if not re.fullmatch(
            r"us-central1-docker\.pkg\.dev/[a-z0-9-]+/aidash/[a-z0-9-]+@sha256:[a-f0-9]{64}",
            release["images"].get(name, ""),
        ):
            raise Refused(
                "Every deployed image must have a digest in the private registry"
            )
    entry["release"] = release
    return result, True
