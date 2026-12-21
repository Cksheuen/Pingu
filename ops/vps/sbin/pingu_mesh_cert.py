#!/usr/bin/env python3
"""Certificate-specific Certbot deploy hook; never touches proxy services."""
import argparse
import grp
import os
from pathlib import Path
import subprocess
import tempfile


def certificate_bundle(lineage, run=subprocess.run):
    cert = Path(lineage) / 'fullchain.pem'
    key = Path(lineage) / 'privkey.pem'
    def command(arguments, data=None):
        return run(arguments, input=data, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                   timeout=15, check=True).stdout
    command(['openssl', 'x509', '-in', str(cert), '-noout', '-checkend', '86400'])
    public = command(['openssl', 'x509', '-in', str(cert), '-pubkey', '-noout'])
    cert_public = command(['openssl', 'pkey', '-pubin', '-outform', 'DER'], public)
    key_public = command(['openssl', 'pkey', '-in', str(key), '-passin', 'pass:', '-pubout', '-outform', 'DER'])
    if cert_public != key_public:
        raise ValueError('certificate and private key mismatch')
    return cert.read_bytes() + b'\n' + key.read_bytes()


def publish(destination, content, group):
    destination = Path(destination)
    fd, temporary = tempfile.mkstemp(prefix='.mesh-cert-', dir=destination.parent)
    try:
        with os.fdopen(fd, 'wb') as stream:
            os.fchmod(stream.fileno(), 0o640)
            os.fchown(stream.fileno(), 0, group)
            stream.write(content)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, destination)
    finally:
        if os.path.exists(temporary): os.unlink(temporary)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--expected-lineage', required=True)
    args = parser.parse_args()
    if os.environ.get('RENEWED_LINEAGE') != args.expected_lineage:
        return 0
    destination = Path('/etc/pingu-mesh/tls/server.pem')
    try:
        content = certificate_bundle(args.expected_lineage)
        group = grp.getgrnam('pingu-mesh').gr_gid
        destination.parent.mkdir(parents=True, exist_ok=True, mode=0o750)
        os.chown(destination.parent, 0, group)
        previous = destination.read_bytes() if destination.exists() else None
        publish(destination, content, group)
        # Both TLS paths point to one atomic PEM bundle. The running process
        # keeps its old cert until restarted; unrelated services are untouched.
        restarted = subprocess.run(['systemctl', 'try-restart', 'pingu-mesh.service'], timeout=45, check=False)
        if restarted.returncode:
            if previous is not None:
                publish(destination, previous, group)
                subprocess.run(['systemctl', 'try-restart', 'pingu-mesh.service'], timeout=45, check=False)
            raise RuntimeError('mesh certificate activation failed')
        return 0
    except (OSError, ValueError, KeyError, RuntimeError, subprocess.SubprocessError):
        print('Mesh certificate deployment failed', file=__import__('sys').stderr)
        return 1


if __name__ == '__main__': raise SystemExit(main())
