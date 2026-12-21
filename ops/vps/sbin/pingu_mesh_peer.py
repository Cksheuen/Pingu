#!/usr/bin/env python3
"""Explicit VPS peer provisioning. Does not install binaries or start services.

Run as root on the authorized VPS after Headscale and the peer service account
exist. The operator supplies a dedicated granted identity, never a raw auth key.
"""
import argparse
import importlib.util
import ipaddress
import json
import os
from pathlib import Path
import pwd
import re
import secrets
import tempfile
import urllib.parse


def launch_config(grant, token):
    url = urllib.parse.urlsplit(grant['control_url'])
    if url.scheme != 'https' or not url.hostname or url.username or url.password or url.path not in ('', '/') or url.query or url.fragment:
        raise ValueError('invalid control URL')
    network = ipaddress.ip_network(grant['ipv4_cidr'])
    if network.version != 4 or network.prefixlen != 24 or not network.subnet_of(ipaddress.ip_network('100.64.0.0/10')):
        raise ValueError('invalid mesh network')
    if not re.fullmatch(r'pingu-[a-f0-9-]{1,57}', grant['hostname']):
        raise ValueError('invalid hostname')
    if not isinstance(grant['auth_key'], str) or not 1 <= len(grant['auth_key']) <= 2048:
        raise ValueError('invalid enrollment credential')
    return {'state_dir': '/var/lib/pingu-mesh-peer', 'hostname': grant['hostname'],
            'control_url': grant['control_url'], 'auth_key': grant['auth_key'],
            'api_token': token, 'allow_inbound': False, 'exposed_ports': [],
            'blocked_ports': list(range(2080, 2100)) + list(range(9090, 9110))}


def write_private(path, value, uid, gid):
    path = Path(path)
    descriptor, temporary = tempfile.mkstemp(prefix='.pingu-peer-', dir=path.parent)
    try:
        with os.fdopen(descriptor, 'w') as stream:
            os.fchmod(stream.fileno(), 0o600)
            os.fchown(stream.fileno(), uid, gid)
            json.dump(value, stream)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
        directory = os.open(path.parent, os.O_RDONLY)
        try: os.fsync(directory)
        finally: os.close(directory)
    finally:
        if os.path.exists(temporary): os.unlink(temporary)


def provision(identity, control, destination, uid, gid):
    if not re.fullmatch(r'mesh-[a-f0-9]{32}-[a-f0-9]{32}', identity):
        raise ValueError('invalid dedicated peer identity')
    # Refuse replacement: rotating the SOCKS credential under active transfers
    # requires a deliberate service stop and recovery, not a retry here.
    if Path(destination).exists():
        raise ValueError('peer config already exists; preserve its identity')
    grant = control({'id': identity, 'action': 'enroll'})
    if grant.get('id') != identity or grant.get('state') != 'active':
        raise ValueError('invalid enrollment result')
    configuration = launch_config(grant, secrets.token_hex(32))
    write_private(destination, configuration, uid, gid)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--identity', required=True, help='Dedicated mesh-<device>-<generation> identity')
    args = parser.parse_args()
    if os.geteuid() != 0:
        parser.error('run only on the authorized VPS as root')
    try:
        account = pwd.getpwnam('pingu-mesh-peer')
        if not Path('/usr/local/bin/pingu-mesh').is_file():
            raise ValueError('peer executable is not installed')
        spec = importlib.util.spec_from_file_location('pingu_mesh', Path(__file__).with_name('pingu_mesh.py'))
        mesh = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mesh)
        provision(args.identity, mesh.control, '/etc/pingu-mesh-peer.json', account.pw_uid, account.pw_gid)
        print('Private peer configuration created. Service has not been started.')
        return 0
    except (OSError, ValueError, KeyError, RuntimeError):
        print('Peer provisioning failed; verify service account, component and Headscale configuration.', file=__import__('sys').stderr)
        return 1


if __name__ == '__main__': raise SystemExit(main())
