#!/usr/bin/env python3
"""Check the required job's dependency and exercise its actual shell guard."""
from pathlib import Path
import os
import re
import subprocess
import sys
import unittest

WORKFLOW = Path(__file__).resolve().parents[1] / '.github/workflows/verify-pr.yml'


class RequiredCheck(unittest.TestCase):
    def test_public_oyzu_must_succeed(self):
        verify = re.search(r'^  verify:\n((?:    [^\n]+\n|\n)+)', workflow, re.M)
        self.assertIsNotNone(verify, 'the required job is missing')
        job = verify[1]
        self.assertIn('\n    needs: public-oyzu\n', '\n' + job)
        self.assertIn('\n    if: always()\n', '\n' + job)
        guard = re.search(
            r'^    steps:\n'
            r'      - name: Require public Oyzu\n'
            r'        env:\n'
            r'          PUBLIC_OYZU_RESULT: \$\{\{ needs\.public-oyzu\.result \}\}\n'
            r'        run: (.+)$',
            job, re.M,
        )
        self.assertIsNotNone(guard, 'verify must check the result before checkout')
        for result in ('success', 'failure', 'cancelled', 'timed_out', 'skipped', ''):
            with self.subTest(result=result or 'never ran'):
                env = os.environ | {'PUBLIC_OYZU_RESULT': result}
                status = subprocess.run(['bash', '-e', '-c', guard[1]], env=env).returncode
                self.assertEqual(status == 0, result == 'success')

    def test_compares_with_the_merged_base(self):
        # The checkout holds only the merge and its parents; base.sha may be neither.
        self.assertIn('\n      BASE: HEAD^1\n', workflow.split('\n  public-oyzu:\n')[1])


if __name__ == '__main__':
    workflow = sys.stdin.read() if sys.argv[1:] == ['--stdin'] else WORKFLOW.read_text(encoding='utf-8')
    unittest.main(argv=sys.argv[:1])
