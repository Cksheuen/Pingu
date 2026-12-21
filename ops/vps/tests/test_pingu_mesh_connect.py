import importlib.util
from pathlib import Path
import tempfile
import unittest

spec = importlib.util.spec_from_file_location('connector', Path(__file__).parents[1] / 'sbin/pingu_mesh_connect.py')
connector = importlib.util.module_from_spec(spec)
spec.loader.exec_module(connector)

class Socket:
    def __init__(self, response): self.response, self.sent = response, []
    def recv(self, size):
        result, self.response = self.response[:1], self.response[1:]
        return result
    def sendall(self, data): self.sent.append(data)

class ConnectorTests(unittest.TestCase):
    def test_authenticated_fragmented_handshake_preserves_stream(self):
        sock = Socket(b'\x05\x02\x01\x00\x05\x00\x00\x01' + b'\0' * 6 + b'SSH-2.0')
        connector.connect(sock, 'private-token', '100.117.234.2', 22)
        self.assertEqual(sock.response, b'SSH-2.0')
        self.assertEqual(sock.sent[0], b'\x05\x01\x02')
        self.assertEqual(sock.sent[-1], b'\x05\x01\x00\x01\x64\x75\xea\x02\x00\x16')

    def test_rejects_public_lan_and_option_destinations_before_auth(self):
        for address in ['127.0.0.1', '192.168.1.1', '8.8.8.8', '-oProxyCommand=id']:
            sock = Socket(b'')
            with self.assertRaises(ValueError): connector.connect(sock, 'token', address, 22)
            self.assertEqual(sock.sent, [])

    def test_denies_no_auth_socks_and_short_responses(self):
        for response in [b'\x05\x00', b'\x05']:
            with self.assertRaises(OSError):
                connector.connect(Socket(response), 'token', '100.117.234.2', 22)

    def test_private_files_reject_symlinks_and_readable_credentials(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'config'
            path.write_text('{}')
            path.chmod(0o644)
            with self.assertRaises(ValueError): connector.private_json(path)
            path.chmod(0o600)
            self.assertEqual(connector.private_json(path), {})
            link = Path(directory) / 'link'
            link.symlink_to(path)
            with self.assertRaises(OSError): connector.private_json(link)
