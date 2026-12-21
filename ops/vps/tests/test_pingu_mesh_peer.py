import importlib.util
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock

spec = importlib.util.spec_from_file_location('peer', Path(__file__).parents[1] / 'sbin/pingu_mesh_peer.py')
peer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(peer)

class PeerTests(unittest.TestCase):
    def test_provisioning_is_private_outbound_only_and_does_not_rotate_on_retry(self):
        identity = 'mesh-' + 'a' * 32 + '-' + 'b' * 32
        grant = {'id': identity, 'state': 'active', 'control_url': 'https://mesh.example',
                 'ipv4_cidr': '100.117.234.0/24', 'hostname': 'pingu-aaaa', 'auth_key': 'test-key'}
        control = Mock(return_value=grant)
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'peer.json'
            peer.provision(identity, control, path, os.getuid(), os.getgid())
            saved = json.loads(path.read_text())
            self.assertFalse(saved['allow_inbound'])
            self.assertEqual(saved['exposed_ports'], [])
            self.assertEqual(len(saved['api_token']), 64)
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            with self.assertRaises(ValueError): peer.provision(identity, control, path, os.getuid(), os.getgid())
            self.assertEqual(json.loads(path.read_text()), saved)
            control.assert_called_once_with({'id': identity, 'action': 'enroll'})

    def test_bad_identity_never_requests_enrollment(self):
        control = Mock()
        with self.assertRaises(ValueError): peer.provision('../bad', control, '/unused', 0, 0)
        control.assert_not_called()
