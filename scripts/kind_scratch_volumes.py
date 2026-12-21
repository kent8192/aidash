"""Loop-backed LVM storage for TopoLVM on a kind node, kept across node restarts (#1832).

Runs as root inside the kind node. Loop devices and device-mapper tables are
kernel state of the Docker VM, so an engine or VM restart detaches them while
the sparse backing files survive in the node's /var. Device names are not
identities: after a restart /dev/loopN may hold another node's file. The record
therefore names each backing file with its size and PV UUID, and `restore`
reattaches only devices whose LVM label matches it.

  create GROUP FILE BYTES   new volume group on one new sparse file
  grow FILE BYTES           add a new sparse file to the recorded group
  restore                   boot unit: verify, reattach, activate (idempotent)
  record GROUP FILE...      rewrite the record from the live group and its files
  release                   deactivate the group and detach its own devices
"""
import json
import os
import stat
import subprocess
import sys
import time
from pathlib import Path

RECORD = Path('/var/lib/aidash-scratch-volumes.json')
STATUS = Path('/var/lib/aidash-scratch-volumes.status.json')
LVM_LOCAL = Path('/etc/lvm/lvmlocal.conf')
DEV = Path('/dev')
LOOP_MAJOR = 7
ATTACH_ATTEMPTS = 5


class Refusal(Exception):
    """The recorded storage cannot be verified; nothing may be created or detached."""


def run(arguments):
    return subprocess.run(arguments, check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True).stdout


def write_json(path, value):
    temporary = path.with_name(path.name + '.tmp')
    temporary.write_text(json.dumps(value, indent=2, sort_keys=True) + '\n')
    temporary.replace(path)


def accept_only(devices):
    """The LVM filter admits only these devices, so this node never scans another node's volumes."""
    accepted = ''.join('"a|^{}$|", '.format(device) for device in devices)
    return 'devices {{ global_filter = [ {}"r|.*|" ] }}'.format(accepted)


def write_lvm_config(devices):
    # Without udev in the node LVM must create device nodes itself.
    LVM_LOCAL.write_text('activation { udev_sync = 0 udev_rules = 0 }\n' + accept_only(devices) + '\n')


def pv_label(device):
    """(PV UUID, VG name, VG UUID) read from the device itself, or None without an LVM label."""
    try:
        report = json.loads(run(['pvs', '--config', accept_only([device]), '--reportformat', 'json',
                                 '-o', 'pv_uuid,vg_name,vg_uuid', device]))
    except subprocess.CalledProcessError:
        return None
    rows = report['report'][0]['pv']
    return (rows[0]['pv_uuid'], rows[0]['vg_name'], rows[0]['vg_uuid']) if rows else None


def ensure_loop_node(device):
    # /dev in a kind node is a snapshot taken at container start.
    number = int(device.removeprefix('/dev/loop'))
    if not Path(device).exists():
        os.mknod(device, 0o660 | stat.S_IFBLK, os.makedev(LOOP_MAJOR, number))


def attach(path):
    """Attach `path` to a free loop device; another node may take the same device first."""
    for _ in range(ATTACH_ATTEMPTS):
        device = run(['losetup', '--find']).strip()
        ensure_loop_node(device)
        try:
            run(['losetup', device, str(path)])
            return device
        except subprocess.CalledProcessError:
            time.sleep(1)
    raise Refusal('no free loop device for {}'.format(path))


def attached(path):
    return [line.split(':', 1)[0] for line in run(['losetup', '--associated', str(path)]).splitlines() if line]


def locate(record):
    """Find or attach the loop device of every recorded file, checking each one's LVM label."""
    devices = []
    for entry in record['files']:
        path = Path(entry['path'])
        try:
            size = path.stat().st_size
        except FileNotFoundError:
            raise Refusal('backing file {} is missing'.format(path)) from None
        if size != entry['bytes']:
            raise Refusal('backing file {} has {} bytes, recorded {}'.format(path, size, entry['bytes']))
        expected = (entry['pv_uuid'], record['group'], record['vg_uuid'])
        # The same path inside another kind node is a different file with another label.
        device = next((device for device in attached(path) if pv_label(device) == expected), None)
        if device is None:
            device = attach(path)
            label = pv_label(device)
            if label != expected:
                raise Refusal('{} on {} carries {}, recorded {}'.format(path, device, label, expected))
        devices.append(device)
    return devices


def record(group, *paths):
    report = json.loads(run(['pvs', '--reportformat', 'json', '-o', 'pv_name,pv_uuid,vg_name,vg_uuid']))
    rows = [row for row in report['report'][0]['pv'] if row['vg_name'] == group]
    if not rows:
        raise SystemExit('volume group {} has no physical volumes'.format(group))
    # The kernel names a loop's file relative to the volume it was opened from,
    # such as /lib/x.img for the node's /var/lib/x.img, so match by inode instead.
    owners = {device: str(path) for path in paths for device in attached(path)}
    files = []
    for row in rows:
        path = owners.get(row['pv_name'])
        if not path:
            raise SystemExit('{} is not attached to any of {}'.format(row['pv_name'], ', '.join(map(str, paths))))
        files.append({'path': path, 'bytes': Path(path).stat().st_size, 'pv_uuid': row['pv_uuid']})
    write_json(RECORD, {'group': group, 'vg_uuid': rows[0]['vg_uuid'], 'files': files})


def new_backing_file(path, size):
    path = Path(path)
    if path.exists():
        raise SystemExit('{} already exists'.format(path))
    with open(path, 'xb') as target:
        target.truncate(int(size))
    return attach(path)


def create(group, path, size):
    if RECORD.exists():
        raise SystemExit('{} already records a volume group'.format(RECORD))
    device = new_backing_file(path, size)
    write_lvm_config([device])
    run(['vgcreate', group, device])
    record(group, path)
    return restore()


def grow(path, size):
    current = json.loads(RECORD.read_text())
    devices = locate(current)
    device = new_backing_file(path, size)
    write_lvm_config(devices + [device])
    run(['vgextend', current['group'], device])
    record(current['group'], *[entry['path'] for entry in current['files']], path)
    return restore()


def boot_id():
    # The Docker VM's boot; a status from an earlier boot says nothing about this one.
    return Path('/proc/sys/kernel/random/boot_id').read_text().strip()


def restore():
    write_json(STATUS, {'state': 'checking', 'boot_id': boot_id(), 'checked_at': int(time.time())})
    try:
        current = json.loads(RECORD.read_text())
        devices = locate(current)
        write_lvm_config(devices)
        run(['vgchange', '--activate', 'y', current['group']])
        run(['vgmknodes', current['group']])
    except (Refusal, FileNotFoundError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        if isinstance(error, FileNotFoundError):
            reason = 'no record at {}'.format(RECORD)
        elif isinstance(error, subprocess.CalledProcessError):
            reason = '{} failed: {}'.format(' '.join(error.cmd[:2]), (error.stderr or '').strip()[-500:])
        else:
            reason = str(error)
        if not isinstance(error, subprocess.CalledProcessError):
            write_lvm_config([])
        write_json(STATUS, {'state': 'refused', 'reason': reason, 'boot_id': boot_id(),
                            'checked_at': int(time.time())})
        print('scratch storage refused: ' + reason, file=sys.stderr)
        return 1
    write_json(STATUS, {'state': 'verified', 'group': current['group'], 'devices': devices,
                        'boot_id': boot_id(), 'checked_at': int(time.time())})
    return 0


def release():
    current = json.loads(RECORD.read_text())
    status = 0
    try:
        run(['vgchange', '--activate', 'n', current['group']])
    except subprocess.CalledProcessError as error:
        print('deactivation failed: ' + (error.stderr or '').strip(), file=sys.stderr)
        status = 1
    for entry in current['files']:
        expected = (entry['pv_uuid'], current['group'], current['vg_uuid'])
        for device in attached(entry['path']):
            if pv_label(device) == expected:
                run(['losetup', '--detach', device])
    return status


def main(arguments):
    # Argument counts; record takes a group and at least one file.
    commands = {'create': (create, {3}), 'grow': (grow, {2}), 'restore': (restore, {0}),
                'record': (record, range(2, 65)), 'release': (release, {0})}
    if not arguments or arguments[0] not in commands or len(arguments) - 1 not in commands[arguments[0]][1]:
        raise SystemExit(__doc__)
    function, _ = commands[arguments[0]]
    try:
        return function(*arguments[1:]) or 0
    except Refusal as refusal:
        raise SystemExit('refused: {}'.format(refusal)) from None


if __name__ == '__main__':
    raise SystemExit(main(sys.argv[1:]))
