import importlib.util
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock, patch
import subprocess

spec = importlib.util.spec_from_file_location('cert', Path(__file__).parents[1] / 'sbin/pingu_mesh_cert.py')
cert = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cert)

class CertTests(unittest.TestCase):
    def test_mismatched_keys_do_not_create_bundle(self):
        run = Mock(side_effect=[Mock(stdout=b''), Mock(stdout=b'public'), Mock(stdout=b'cert-key'), Mock(stdout=b'other-key')])
        with self.assertRaises(ValueError): cert.certificate_bundle('/nonexistent', run)

    def test_real_certificate_bundle_matches_and_preserves_chain_and_key(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)
            subprocess.run(['openssl', 'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '2', '-subj', '/CN=fixture.invalid',
                            '-keyout', str(path/'privkey.pem'), '-out', str(path/'fullchain.pem')],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
            combined = cert.certificate_bundle(path)
            self.assertEqual(combined, (path/'fullchain.pem').read_bytes() + b'\n' + (path/'privkey.pem').read_bytes())

    def test_other_certificate_renewal_is_ignored(self):
        with patch('sys.argv', ['hook', '--expected-lineage', '/mesh']), patch.dict(cert.os.environ, {'RENEWED_LINEAGE': '/proxy'}), patch.object(cert, 'certificate_bundle') as bundle:
            self.assertEqual(cert.main(), 0)
            bundle.assert_not_called()
