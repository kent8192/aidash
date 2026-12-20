"""Release and live evidence for streamed and static Execution Pod helpers."""
import json
import os
import re

HELPER_PROTOCOL = '2.1.0'
LEGACY_HELPER_PROTOCOL = '1.0.0'
_SEMVER = re.compile(
    r'(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)'
    r'(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?'
    r'(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?'
)


def protocol_supported(version):
    match = _SEMVER.fullmatch(version) if isinstance(version, str) else None
    current_major = int(HELPER_PROTOCOL.split('.')[0])
    return bool(match and match[1] in (str(current_major), str(current_major - 1)))


IMAGE_BINARY = '/opt/aidash/aidash-pod-helper'
BINARY = '/.aidash-helpers/aidash-pod-helper'
MANIFEST = '/.aidash-helpers/manifest.json'
# Operation families. Each includes its lifecycle (e.g. supervise includes
# claim/result/output/forget). Stop is independently required across upgrades.
CAPABILITIES = frozenset(('prepare', 'bootstrap', 'supervise', 'stop', 'guest-exec',
                          'probe', 'files', 'checkpoint', 'network-canary', 'mcp_session'))


def validate_manifest(peer, required=CAPABILITIES):
    """Match version.rs released SemVer and check both ends of every requirement."""
    version = peer.get('protocol_version') if isinstance(peer, dict) else None
    if (not protocol_supported(version) or not re.fullmatch(r'[0-9.]+', version)
            or any(len(n) > 10 or int(n) > 4294967295 for n in version.split('.'))):
        raise ValueError('incompatible helper protocol version')
    capabilities = peer.get('capabilities')
    if not isinstance(capabilities, list) or not all(isinstance(c, str) for c in capabilities):
        raise ValueError('invalid helper capabilities')
    if (not isinstance(required, (tuple, list, frozenset, set))
            or not all(isinstance(c, str) for c in required)):
        raise ValueError('invalid required helper capabilities')
    if not set(required) <= CAPABILITIES.intersection(capabilities):
        raise ValueError('unsupported required helper capability')
    return peer


def streamed_manifest():
    return dict(protocol_version=HELPER_PROTOCOL, capabilities=sorted(CAPABILITIES))


def release(config):
    abi = config.get('helper_base_abi', os.getenv('AIDASH_HELPER_BASE_ABI', 'rust'))
    if abi not in ('python', 'rust'):
        raise ValueError('unknown helper base ABI')
    manifest = config.get('helper_manifest')
    if manifest is None and os.getenv('AIDASH_HELPER_MANIFEST'):
        manifest = json.loads(os.environ['AIDASH_HELPER_MANIFEST'])
    if manifest is None and abi == 'rust':
        # The default release is built alongside this Runner. Check the image
        # against this advertisement in the container acceptance test.
        manifest = dict(protocol_version='2.1.0', capabilities=sorted(CAPABILITIES | {
            'files_v2', 'guest_exec', 'manifest', 'network_canary', 'rlimit_nproc_lock',
            'sandbox_v2', 'system_changes', 'task_layer_v2'}))
    if manifest is None:
        manifest = streamed_manifest()
    validate_manifest(manifest)
    validate_manifest(manifest, config.get('required_helper_capabilities', ()))
    return abi, manifest


def health(config):
    abi, manifest = release(config)
    # The URL version is independent of the wire protocol. Legacy peers
    # have no SemVer evidence. Never infer it from the Runner version.
    return dict(protocol_version='1.0.0', capabilities=['dual_base', 'helper_manifest'],
                helper_protocol_version=HELPER_PROTOCOL, pod_base_abi=abi,
                pod_base_protocol_version=manifest['protocol_version'],
                pod_base_capabilities=manifest['capabilities'],
                node_guard_capabilities=[], sandbox_capabilities=[], acp_capabilities=[],
                node_guard_protocol_version=None, sandbox_protocol_version=None,
                acp_protocol_version=None)


def execution_container(pod):
    return next((c for c in pod.get('spec', {}).get('containers', [])
                 if c.get('name') == 'execution'), {})


def rust_pod(pod):
    return execution_container(pod).get('command', [])[:1] == [BINARY]


def verify_pod(runner, config, pod):
    """Inspect the immutable mount before work, never gate recovery on negotiation."""
    container = execution_container(pod)
    image = container.get('image')
    meta = pod['metadata']
    if image and image == config.get('helper_image') and rust_pod(pod) != (release(config)[0] == 'rust'):
        raise ValueError('helper launch ABI mismatch')
    statuses = pod.get('status', {}).get('containerStatuses', [])
    status = next((c for c in statuses if c['name'] == 'execution'), {})
    digest = (status.get('imageID') or '').split('@')[-1].removeprefix('containerd://')
    if rust_pod(pod) or digest:
        if not meta.get('uid') or not re.search(r'@sha256:[0-9a-f]{64}$', image or ''):
            raise ValueError('missing helper identity')
        if digest != image.split('@')[-1]:
            raise ValueError('helper image digest mismatch')
    if not rust_pod(pod):
        # Legacy bootstrap versions are checked separately from streamed operations.
        validate_manifest(streamed_manifest(), config.get('required_helper_capabilities', ()))
        return HELPER_PROTOCOL
    name = meta['name']
    # The no-argument manifest subcommand exports /.aidash-helpers/manifest.json.
    result = runner.kube(['exec', name, '-c', 'execution', '--', BINARY, 'manifest'])
    peer = validate_manifest(json.loads(result.stdout))
    validate_manifest(peer, config.get('required_helper_capabilities', ()))
    current = runner.kube_json(['get', 'pod', name, '-o', 'json'])
    if (current['metadata'].get('uid') != meta['uid'] or current['metadata'].get('deletionTimestamp')
            or execution_container(current).get('image') != image or not rust_pod(current)):
        raise ValueError('helper Pod changed during negotiation')
    return peer['protocol_version']
