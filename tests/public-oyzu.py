#!/usr/bin/env python3
"""Checks .github/scripts/public-oyzu.py against a fake oyzu 0.4.0.

The fake supports only the engine feature `old`, reads the published catalog
from published.json and records each build. A release whose version ends in 9
breaks when it runs, as oyzu/go 0.1.2 did.
Usage: tests/public-oyzu.py
"""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / '.github/scripts/public-oyzu.py'

FAKE = '''#!/usr/bin/env python3
import json, os, pathlib, re, sys, tomllib
here = pathlib.Path(__file__).parent
if sys.argv[1:] == ['--version']:
    print('oyzu ' + (here / 'version').read_text()); sys.exit()
leaked = [name for name in os.environ if 'TOKEN' in name or name.startswith('GITHUB')]
assert not leaked, leaked
def refuse(message):
    print(json.dumps({'error': message})); sys.exit(1)
releases = json.loads((here / 'published.json').read_text())
packages = json.loads((here / 'packages.json').read_text())
args = sys.argv[4:]
user = tomllib.loads(pathlib.Path(os.environ['OYZU_USER_CONFIG']).read_text())
assert user['plugins']['preview'] is True
offered = [r for r in reversed(releases) if packages[r]['catalog'] == ['old']]
if args[:2] == ['plugins', 'versions']:
    if not releases: refuse('PLUGIN_REFERENCE_UNKNOWN: no consulted catalog lists ' + args[2])
    print(json.dumps({'coverage': {'unavailable': None}, 'versions': [
        {'version': packages[r]['version'], 'release': r, 'eligible': r in offered,
         'labels': ['adoption-candidate'] if offered[:1] == [r] else []} for r in reversed(releases)]}))
    sys.exit()
assert args == ['build', '--no-cache'], args
repo = pathlib.Path(sys.argv[2])
assert (repo / 'go.mod').is_file()
bound = user['plugins'].get('packages', {}).get('go/app')
release = bound['oci'].partition('@')[2] if bound else offered[0]
package = packages[release]
with (here / 'built').open('a') as log: log.write(package['version'] + (' bound' if bound else '') + '\\n')
if package['features'] != ['old']:
    refuse('PLUGIN_ENGINE_REQUIREMENT: go/app requires role Builder with engine features ['
           + ', '.join(package['features']) + '], which engine 0.4.0 does not support')
if package['version'].endswith('9'): refuse('unknown field `metadata`')
(repo / 'oyzu.lock').write_text(f'[[plugin]]\\nreference = "go/app"\\nrelease = "{release}"\\n')
print(json.dumps({'status': 'succeeded', 'artifacts': ['app']}))
'''


def release(version, features=('old',), role='builder', os='linux', support='supported'):
    digest = 'sha256:' + version.replace('.', '').rjust(64, '0')
    return f'''
[[packages.releases]]
version = "{version}"
root_digest = "{digest}"
roles = [{{ role = "{role}", features = {json.dumps(list(features))} }}]
profiles = [{{ name = "library", role = "{role}" }}, {{ name = "app", role = "{role}" }}]
platforms = [{{ os = "{os}", arch = "amd64" }}]
routes = [{{ type = "oci", reference = "ghcr.io/oyzuai/plugins/go@{digest}" }}]
qualification = {{ support = {{ status = "{support}" }} }}
'''


def catalog(*releases, withdrawn=(), name='go'):
    rows = ', '.join(f'{{ package = "oyzu/{name}", version = "{version}" }}' for version in withdrawn)
    return f'withdrawals = [{rows}]\n[[packages]]\npublisher = "oyzu"\nname = "{name}"\n' + ''.join(releases)


def needs(version, oyzu='0.5.0'):
    return f'[[plugins]]\npackage = "oyzu/go"\nversion = "{version}"\noyzu = "{oyzu}"\n'


class PublicOyzu(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.repo = self.root / 'repo'
        (self.repo / 'config').mkdir(parents=True)
        self.git('init', '-q')
        self.cli = self.root / 'oyzu'
        self.cli.write_text(FAKE)
        self.cli.chmod(0o755)
        (self.root / 'version').write_text('0.4.0 (release; x86_64-unknown-linux-gnu)')

    def git(self, *args):
        subprocess.run(['git', '-c', 'user.name=t', '-c', 'user.email=t@example.invalid', *args],
                       cwd=self.repo, check=True, capture_output=True)

    def write(self, text, newer=''):
        (self.repo / 'config/plugins.toml').write_text(text)
        (self.repo / 'config/plugins-newer-oyzu.toml').write_text(newer)

    def run_check(self, old, new, newer='', old_newer='', packages=None, command='check'):
        """The exit code and output for a pull request that turns `old` into `new`."""
        self.write(old, old_newer)
        self.git('add', '.')
        self.git('commit', '-q', '--allow-empty', '-m', 'base')
        self.write(new, newer)
        facts, published = {}, []
        for text in (new, old):
            for package in tomllib.loads(text)['packages']:
                for row in package.get('releases', []):
                    features = row['roles'][0]['features']
                    facts[row['root_digest']] = dict(version=row['version'], catalog=features,
                                                     features=(packages or {}).get(row['version'], features))
                    if text is old:
                        published.append(row['root_digest'])
        (self.root / 'published.json').write_text(json.dumps(published))
        (self.root / 'packages.json').write_text(json.dumps(facts))
        result = subprocess.run(
            ['python3', str(SCRIPT), command, '--base', 'HEAD',
             *(['--cli', str(self.cli)] if command != 'list' else [])],
            cwd=self.repo, capture_output=True, text=True,
            env={'PATH': os.environ['PATH'], 'GITHUB_TOKEN': 'secret', 'GH_TOKEN': 'secret'})
        return result.returncode, result.stdout + result.stderr

    def built(self):
        log = self.root / 'built'
        return log.read_text().splitlines() if log.exists() else []

    def test_a_new_release_that_builds_passes(self):
        code, output = self.run_check(catalog(release('0.1.0')), catalog(release('0.1.0'), release('0.1.1')))
        self.assertEqual(code, 0, output)
        self.assertEqual(self.built(), ['0.1.1 bound'])

    def test_a_new_release_the_public_oyzu_picks_but_cannot_use_fails(self):
        code, output = self.run_check(catalog(release('0.1.0')), catalog(release('0.1.0'), release('0.1.9')))
        self.assertEqual(code, 1)
        self.assertIn('unknown field `metadata`', output)

    def test_a_release_for_a_newer_oyzu_must_say_so(self):
        code, output = self.run_check(catalog(release('0.1.0')),
                                      catalog(release('0.1.0'), release('0.1.1', ['new', 'old'])))
        self.assertEqual(code, 1)
        self.assertIn('list it in config/plugins-newer-oyzu.toml', output)

    def test_a_release_that_says_so_is_refused_and_the_older_one_still_picked(self):
        code, output = self.run_check(catalog(release('0.1.0')),
                                      catalog(release('0.1.0'), release('0.1.1', ['new', 'old'])), needs('0.1.1'))
        self.assertEqual(code, 0, output)
        self.assertIn('| oyzu/go 0.1.1 | refused | needs oyzu 0.5.0 |', output)
        self.assertEqual(self.built(), ['0.1.1 bound', '0.1.0'])

    def test_a_refusal_does_not_hide_an_older_release_that_broke(self):
        code, output = self.run_check(catalog(release('0.1.9')),
                                      catalog(release('0.1.9'), release('0.2.0', ['new'])), needs('0.2.0'))
        self.assertEqual(code, 1, output)

    def test_an_entry_that_hides_a_needed_feature_fails(self):
        code, output = self.run_check(catalog(release('0.1.0')), catalog(release('0.1.0'), release('0.1.1')),
                                      needs('0.1.1'), packages={'0.1.1': ['new', 'old']})
        self.assertEqual(code, 1)
        self.assertIn('lists other features than the package', output)

    def test_a_note_that_is_not_true_fails(self):
        code, output = self.run_check(catalog(release('0.1.0')), catalog(release('0.1.0'), release('0.1.1')),
                                      needs('0.1.1'))
        self.assertEqual(code, 1)
        self.assertIn('remove it from', output)

    def test_a_note_ends_when_that_oyzu_is_public(self):
        (self.root / 'version').write_text('0.5.0')
        code, output = self.run_check(catalog(release('0.1.0')), catalog(release('0.1.0'), release('0.1.9')),
                                      needs('0.1.9'))
        self.assertEqual(code, 1, output)

    def test_a_note_for_a_release_that_is_not_listed_fails(self):
        code, output = self.run_check(catalog(release('0.1.0')), catalog(release('0.1.0')), needs('0.7.0'))
        self.assertEqual(code, 1)
        self.assertIn('does not list', output)

    def test_a_malformed_note_fails(self):
        for note in (needs('0.1.0', 'later'), needs('0.1.0') * 2, '[[plugins]]\npackage = "oyzu/go"\n'):
            with self.subTest(note):
                code, _ = self.run_check(catalog(release('0.1.0')), catalog(release('0.1.0')), note)
                self.assertEqual(code, 1)

    def test_a_withdrawal_builds_with_the_release_left(self):
        both = release('0.1.0'), release('0.1.9')
        code, output = self.run_check(catalog(*both), catalog(*both, withdrawn=['0.1.9']))
        self.assertEqual(code, 0, output)
        self.assertEqual(self.built(), ['0.1.0 bound'])

    def test_marking_a_release_unsupported_counts_as_withdrawing_it(self):
        for left, expected in ('0.1.0', 0), ('0.1.9', 1):
            with self.subTest(left):
                code, output = self.run_check(catalog(release(left), release('0.2.0')),
                                              catalog(release(left), release('0.2.0', support='unsupported')))
                self.assertEqual(code, expected, output)
                self.assertEqual(self.built()[-1], f'{left} bound')
        code, output = self.run_check(catalog(release('0.1.0')), catalog(release('0.1.0', support='unsupported')))
        self.assertEqual(code, 0, output)
        self.assertIn('none left', output)

    def test_a_changed_entry_also_tries_what_people_get_without_it(self):
        # The package still builds, but its entry now asks for more than today's oyzu has.
        code, output = self.run_check(catalog(release('0.1.9'), release('0.2.0')),
                                      catalog(release('0.1.9'), release('0.2.0', ['new', 'old'])),
                                      packages={'0.2.0': ['old']})
        self.assertEqual(code, 1, output)
        self.assertEqual(self.built(), ['0.2.0 bound', '0.1.9 bound'])

    def test_changed_names_and_detectors_warn(self):
        def rows(reference, file):
            return (f'references = [{{ reference = "{reference}", package = "oyzu/go", description = "{file}" }}]\n'
                    f'detections = [{{ id = "go", uses = "go/app", match = {{ file = "{file}" }} }}]\n')
        old = catalog(release('0.1.0'))
        code, output = self.run_check(rows('go/app', 'go.mod') + old, rows('go/new', 'go.work') + old)
        self.assertEqual(code, 0, output)
        for name in 'references go/app', 'references go/new', 'detections go':
            self.assertIn(f'::warning title=Public oyzu::{name}: not checked', output)

    def test_a_withdrawal_that_leaves_nothing_warns(self):
        code, output = self.run_check(catalog(release('0.1.9')), catalog(withdrawn=['0.1.9']))
        self.assertEqual(code, 0, output)
        self.assertIn('::warning title=Public oyzu::oyzu/go for today\'s oyzu: none left', output)

    def test_only_builders_with_a_linux_build_are_built(self):
        for new in (release('0.1.1', role='publisher'), release('0.1.1', os='windows')):
            with self.subTest(new):
                code, output = self.run_check(catalog(), catalog(new))
                self.assertEqual(code, 0, output)
                self.assertIn('::warning title=Public oyzu::oyzu/go', output)
        self.assertEqual(self.built(), [])

    def test_a_builder_without_a_sample_fails(self):
        code, output = self.run_check(catalog(name='cobol'), catalog(release('0.1.0'), name='cobol'))
        self.assertEqual(code, 1)
        self.assertIn('.github/samples/cobol', output)

    def test_list_names_only_what_changed(self):
        old = catalog(release('0.1.0'), release('0.1.1'), release('0.1.2'))
        self.assertEqual(self.run_check(old, old, command='list'), (0, ''))
        new = catalog(release('0.1.0', support='deprecated'), release('0.1.1', ['new']), release('0.1.3'))
        self.assertEqual(self.run_check(old, new, command='list'), (0, 'oyzu/go 0.1.1 0.1.3 -0.1.1 -0.1.2\n'))

    def test_every_builds_packages_that_did_not_change(self):
        code, output = self.run_check(catalog(release('0.1.0')), catalog(release('0.1.0')), command='every')
        self.assertEqual(code, 0, output)
        self.assertEqual(self.built(), ['0.1.0'])

    def test_every_uses_the_catalog_as_the_change_leaves_it(self):
        both = release('0.1.0'), release('0.1.9')
        code, output = self.run_check(catalog(*both), catalog(both[0], release('0.2.0'), withdrawn=['0.1.9']),
                                      command='every')
        self.assertEqual(code, 0, output)
        self.assertEqual(self.built(), ['0.2.0 bound', '0.1.0 bound'])

    def test_every_supported_builder_has_a_sample(self):
        packages = tomllib.loads((ROOT / 'config/plugins.toml').read_text())['packages']
        names = {package['name'] for package in packages for row in package['releases']
                 for role in row['roles'] if role['role'] == 'builder'}
        self.assertLessEqual(names, {path.name for path in (ROOT / '.github/samples').iterdir()})


if __name__ == '__main__':
    unittest.main()
