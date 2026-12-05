import subprocess
import tempfile
import unittest
from pathlib import Path

from rustfmt_preflight import require_staged_format_snapshot


class StagedDeletionTests(unittest.TestCase):
    def test_ignored_staged_deletion_refused_until_removed(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)

            def git(*args):
                return subprocess.run(['git', *args], cwd=root, check=True, capture_output=True).stdout

            git('init', '-q')
            git('config', 'user.email', 'test@example.invalid')
            git('config', 'user.name', 'test')
            git('config', 'commit.gpgsign', 'false')
            git('config', 'core.autocrlf', 'false')
            config = root / 'rustfmt.toml'
            config.write_text('max_width = 100\n', encoding='utf-8')
            git('add', 'rustfmt.toml')
            git('commit', '-qm', 'base')
            git('rm', '--cached', 'rustfmt.toml')
            (root / '.git' / 'info' / 'exclude').write_text('rustfmt.toml\n', encoding='utf-8')
            config.write_text('max_width = 60\n', encoding='utf-8')
            self.assertEqual(git('diff', '--name-only', '--', 'rustfmt.toml'), b'')
            self.assertEqual(git('ls-files', '--others', '--exclude-standard', '--', 'rustfmt.toml'), b'')
            with self.assertRaisesRegex(ValueError, 'removed from the index'):
                require_staged_format_snapshot(root)
            config.unlink()
            require_staged_format_snapshot(root)
            config.write_text('max_width = 80\n', encoding='utf-8')
            git('add', '-f', 'rustfmt.toml')
            require_staged_format_snapshot(root)
