import importlib.util
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("mesh", Path(__file__).parents[1] / "sbin" / "pingu_mesh.py")
mesh = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mesh)

class MeshControlTests(unittest.TestCase):
    def test_tombstone_precedes_remote_revocation_and_blocks_late_enrollment(self):
        identity = 'mesh-' + 'a' * 32 + '-' + 'b' * 32
        with tempfile.TemporaryDirectory() as folder:
            journal = Path(folder) / 'revoked.json'
            with patch.object(mesh, 'JOURNAL', str(journal)), patch.object(mesh, 'CONTROL_URL', 'https://mesh.example.com:8444'):
                with patch.object(mesh, '_cli', side_effect=RuntimeError('offline')):
                    with self.assertRaises(RuntimeError): mesh.control({'id':identity,'action':'revoke'})
                self.assertIn(identity, journal.read_text())
                with patch.object(mesh, '_cli') as command:
                    with self.assertRaises(ValueError): mesh.control({'id':identity,'action':'enroll'})
                    command.assert_not_called()
                with patch.object(mesh, '_cli', return_value=[]):
                    self.assertEqual(mesh.control({'id':identity,'action':'revoke'})['state'],'revoked')

    def test_enrollment_credentials_are_single_use_and_never_journaled(self):
        with tempfile.TemporaryDirectory() as folder:
            journal = Path(folder) / 'revoked.json'
            with patch.object(mesh, 'JOURNAL', str(journal)), patch.object(mesh, 'CONTROL_URL', 'https://mesh.example.com:8444'):
                with patch.object(mesh, '_cli', side_effect=[[],{'id':7},{'key':'sensitive'}]) as command:
                    result=mesh.control({'id':'mesh-'+'a'*32+'-'+'b'*32,'action':'enroll'})
                    self.assertEqual(result['auth_key'],'sensitive')
                    self.assertEqual(command.call_args.args,('preauthkeys','create','-u',7,'-e','10m'))
                    self.assertFalse(journal.exists())

    def test_revocation_expires_credentials_before_deleting_nodes_and_user(self):
        identity = 'mesh-' + 'c' * 32 + '-' + 'd' * 32
        username = 'pingu-' + mesh.hashlib.sha256(identity.encode()).hexdigest()[:40]
        with tempfile.TemporaryDirectory() as folder:
            journal = Path(folder) / 'revoked.json'
            calls = []
            def cli(*args):
                # Revocation is durable even if any downstream command fails.
                self.assertIn(identity, journal.read_text())
                calls.append(args)
                if args == ('users', 'list'):
                    return [{'id': 7, 'name': username}]
                if args == ('preauthkeys', 'list'):
                    return [{'id': 4, 'user': {'id': 7}}, {'id': 5, 'user': {'id': 8}}]
                if args == ('nodes', 'list', '-u', username):
                    return [{'id': 9}]
                return None
            with patch.object(mesh, 'JOURNAL', str(journal)), patch.object(mesh, 'CONTROL_URL', 'https://mesh.example.com'), patch.object(mesh, '_cli', side_effect=cli):
                self.assertEqual(mesh.control({'id': identity, 'action': 'revoke'})['state'], 'revoked')
            self.assertEqual(calls, [
                ('users', 'list'), ('preauthkeys', 'list'),
                ('preauthkeys', 'expire', '-i', 4),
                ('nodes', 'list', '-u', username),
                ('nodes', 'delete', '-i', 9, '--force'),
                ('users', 'destroy', '-i', 7, '--force'),
            ])

    def test_invalid_identity_and_action_never_reach_headscale(self):
        with patch.object(mesh, '_cli') as command:
            for data in [{'id': '../other', 'action': 'enroll'},
                         {'id': 'mesh-' + 'a' * 32 + '-' + 'b' * 32, 'action': 'delete-all'}]:
                with self.assertRaises(ValueError):
                    mesh.control(data)
            command.assert_not_called()

class MeshURLTests(unittest.TestCase):
    def test_runtime_file_is_read_without_restarting_gate(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'control-url'
            with patch.object(mesh, 'CONTROL_URL', ''), patch.object(mesh, 'CONTROL_URL_FILE', str(path)):
                with self.assertRaises(RuntimeError): mesh.control_url()
                path.write_text('https://mesh.example.com:8444\n')
                self.assertEqual(mesh.control_url(), 'https://mesh.example.com:8444')
                path.write_text('https://new-mesh.example.com:8444\n')
                self.assertEqual(mesh.control_url(), 'https://new-mesh.example.com:8444')
                with patch.object(mesh, 'CONTROL_URL', 'https://override.example.com'):
                    self.assertEqual(mesh.control_url(), 'https://override.example.com')

    def test_rejects_credentials_paths_bad_ports_and_oversized_urls(self):
        for value in ['http://mesh.example.com', 'https://user:secret@mesh.example.com',
                      'https://mesh.example.com/path', 'https://mesh.example.com:99999',
                      'https://mesh.example.com?key=secret', 'https://mesh.example.com/\n',
                      'https://' + 'a' * 4096]:
            with patch.object(mesh, 'CONTROL_URL', value):
                with self.assertRaises(RuntimeError): mesh.control_url()
