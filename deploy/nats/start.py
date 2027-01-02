"""Configure one Cell's Core NATS and JetStream users and enrol the broker."""
import hashlib
import json
import os
from pathlib import Path
import re
import sys


def configuration(cell, deployment, namespace, directory):
    if not re.fullmatch(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?", cell):
        raise ValueError("invalid Cell")
    if not re.fullmatch(r"aidash://[a-zA-Z0-9-]{1,100}", deployment):
        raise ValueError("invalid Deployment")
    digest = hashlib.sha256(f"{len(namespace.encode())}:{namespace}:{len(deployment)}:{deployment}:v1".encode()).hexdigest()
    node = deployment.removeprefix("aidash://")
    activation = f"AIDASH_ACT_V1_{digest}"
    events = "AIDASH_" + node.replace("-", "_")
    event = f"aidash.{node}.events"
    subject = f"aidash.activation.v1.{digest}"
    api = "$JS.API"

    def create(stream, consumer, topic):
        return [f"{api}.STREAM.INFO.{stream}", f"{api}.STREAM.CREATE.{stream}",
                f"{api}.CONSUMER.INFO.{stream}.{consumer}",
                f"{api}.CONSUMER.CREATE.{stream}.{consumer}.{topic}",
                f"{api}.CONSUMER.DURABLE.CREATE.{stream}.{consumer}"]

    def pull(stream, consumer):
        return [f"{api}.CONSUMER.INFO.{stream}.{consumer}", f"{api}.CONSUMER.MSG.NEXT.{stream}.{consumer}",
                f"$JS.ACK.{stream}.{consumer}.>"]

    events_access = [event, *create(events, "execution", event), *pull(events, "execution")]
    activation_manage = create(activation, "workers-v1", subject) + [f"{api}.STREAM.UPDATE.{activation}"]
    publish = [subject, f"{api}.STREAM.INFO.{activation}", *activation_manage]
    wake = f"aidash.wake.v1.{digest}.{cell}"
    news, work, demand, enforce = (f"{wake}.{route}" for route in ("run.*", "work", "demand", "enforce"))
    publish += [news, work, demand, enforce]
    permissions = {
        "server.workload.aidash.internal": (events_access + publish, [event, demand]),
        f"worker.{cell}.workload.aidash.internal": (
            events_access + publish + pull(activation, "workers-v1"),
            [news, f"{work} workers", enforce],
        ),
        "egress.workload.aidash.internal": ([], [enforce]),
        f"egress.{cell}.workload.aidash.internal": ([], [enforce]),
        f"egress-gateway.{cell}.workload.aidash.internal": ([], [enforce]),
        "migration.workload.aidash.internal": (activation_manage, []),
    }
    store_dir = os.environ.get("AIDASH_NATS_STORE_DIR", str(directory / "jetstream"))
    config = {"port": 4222, "http_port": 8222, "jetstream": {"store_dir": store_dir},
              "tls": {"cert_file": str(directory / "tls.crt"), "key_file": str(directory / "tls.key"),
                      "ca_file": str(directory / "ca.pem"), "verify_and_map": True},
              "authorization": {"users": [
                  {"user": name, "permissions": {"publish": sorted(set(pubs + ["$SYS.REQ.USER.INFO"])),
                                                 "subscribe": subs + [f"_INBOX.{name}.>"]}}
                  for name, (pubs, subs) in permissions.items()]}}
    server_name = os.environ.get("AIDASH_NATS_SERVER_NAME", "").strip()
    if server_name:
        config["server_name"] = server_name
    routes_raw = os.environ.get("AIDASH_NATS_CLUSTER_ROUTES", "").strip()
    if routes_raw:
        routes = [route.strip() for route in routes_raw.split(",") if route.strip()]
        if routes:
            config["cluster"] = {
                "name": os.environ.get("AIDASH_NATS_CLUSTER_NAME", f"aidash-{cell}"),
                "port": int(os.environ.get("AIDASH_NATS_CLUSTER_PORT", "6222")),
                "routes": routes,
            }
    return config


if __name__ == "__main__":
    from workload_enrol import run

    directory = Path("/run/aidash/workload")
    directory.mkdir(parents=True, exist_ok=True)
    cell = os.environ.get("AIDASH_CELL", "default")
    config = configuration(cell, os.environ["AIDASH_DEPLOYMENT_ID"],
                           os.environ.get("AIDASH_ACTIVATION_NAMESPACE", "default"), directory)
    Path(config["jetstream"]["store_dir"]).mkdir(parents=True, exist_ok=True)
    path = directory / "nats.conf"
    path.write_text(json.dumps(config))
    raise SystemExit(run({"material": str(directory), "trust": "/run/aidash/trust/ca.pem",
                          "token_file": "/run/aidash/enrolment/token", "host": os.environ["AIDASH_ISSUER_HOST"],
                          "compose": os.environ.get("AIDASH_ENROLMENT") == "compose",
                          "identity": {"workload": "nats", "cell": cell}},
                         ["nats-server", "-c", str(path), *sys.argv[1:]]))
