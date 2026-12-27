#!/usr/bin/env python3
"""Build a sample with each plugin release a pull request adds or changes,
using the oyzu that people install today.

The signed catalog can only be tried once it is published, so a release is
selected with a `plugins.packages` binding to its exact root digest. oyzu
applies the same engine feature check to a bound package as to a catalog entry.

Each new or changed release must build. One listed in
config/plugins-newer-oyzu.toml for a newer oyzu must be refused instead. When a
release is refused, withdrawn or removed, the release people get in its place
must build too. Nothing is published.

`list` prints the releases to check, and nothing when there are none. `every`
checks them and also builds with every other package in the catalog.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib

SAMPLES = Path(__file__).resolve().parents[1] / 'samples'
CATALOG = 'config/plugins.toml'
NEWER = 'config/plugins-newer-oyzu.toml'
VERSION = re.compile(r'[0-9]+\.[0-9]+\.[0-9]+')
REFUSED = 'PLUGIN_ENGINE_REQUIREMENT'
UNKNOWN = 'PLUGIN_REFERENCE_UNKNOWN'
FEATURES = re.compile(r'requires role Builder with engine features \[([^\]]*)\]')
PASSED = ('built', 'refused')


class Problem(Exception):
    """A result that must stop the catalog change."""


class Failed(Problem):
    """oyzu exited with an error."""

    def __init__(self, code, message):
        super().__init__(message)
        self.code = code


def number(version):
    return tuple(map(int, version.split('.')))


def releases(catalog):
    return {(f'{package["publisher"]}/{package["name"]}', release['version']): release
            for package in catalog.get('packages', []) for release in package.get('releases', [])}


def not_offered(catalog):
    """Releases oyzu never selects: withdrawn, or marked unsupported."""
    marked = {key for key, release in releases(catalog).items()
              if release.get('qualification', {}).get('support', {}).get('status') == 'unsupported'}
    return marked | {(row['package'], row['version']) for row in catalog.get('withdrawals', [])}


def unbuilt(old, new):
    """Changed names and detectors. A sample names its plugin and its release, so no build tries them."""
    result = []
    for section, name in (('references', 'reference'), ('detections', 'id')):
        # A description changes nothing that oyzu selects or runs.
        before, after = ({row[name]: {key: value for key, value in row.items() if key != 'description'}
                          for row in catalog.get(section, [])} for catalog in (old, new))
        result += [f'{section} {key}' for key in sorted(set(before) | set(after)) if before.get(key) != after.get(key)]
    return result


def newer(document):
    """{(package, version): first oyzu version} from config/plugins-newer-oyzu.toml."""
    result = {}
    for row in document.get('plugins', []):
        key = row.get('package'), row.get('version')
        if (set(row) != {'package', 'version', 'oyzu'} or key in result
                or not VERSION.fullmatch(str(row['oyzu']))):
            raise Problem(f'{NEWER}: each entry needs one package, version and oyzu version: {row}')
        result[key] = row['oyzu']
    return result


def plan(old, new, old_newer, new_newer):
    """{package: (releases to try, versions people may not be offered any more)}."""
    before, after = releases(old), releases(new)
    unknown = sorted(set(new_newer) - set(after))
    if unknown:
        raise Problem(f'{NEWER} names a release {CATALOG} does not list: {" ".join(unknown[0])}')

    def facts(release):
        # Only `unsupported` changes what oyzu selects, see not_offered.
        return {key: value for key, value in (release or {}).items() if key != 'qualification'}

    result = {}
    for key, release in after.items():
        if key not in not_offered(new) and (facts(release) != facts(before.get(key))
                                            or old_newer.get(key) != new_newer.get(key)
                                            or key in not_offered(old)):
            result.setdefault(key[0], ([], set()))[0].append(release)
    # A bound sample doesn't use the entry, and a changed entry can turn people away from its release.
    changed = {key for key in set(before) & set(after) - not_offered(new) if facts(before[key]) != facts(after[key])}
    for package, version in (set(before) - set(after)) | (not_offered(new) - not_offered(old)) | changed:
        result.setdefault(package, ([], set()))[1].add(version)
    return dict(sorted(result.items()))


def error(result):
    """The reason in oyzu's JSON result, which lists failed steps as diagnostics."""
    try:
        value = json.loads(result.stdout)
    except ValueError:
        value = {}
    messages = [row.get('message') for row in value.get('diagnostics') or [] if row.get('severity') == 'error']
    messages.append(value.get('error'))
    message = next((text for text in messages if isinstance(text, str) and text), None)
    if message is None:
        lines = [line for line in (result.stderr or result.stdout).splitlines() if line.strip()]
        message = lines[-1] if lines else f'exit {result.returncode}'
    found = re.search(r'\bPLUGIN_[A-Z_]+\b', message)
    return Failed(found.group() if found else '', message)


class Oyzu:
    def __init__(self, cli, work, timeout):
        self.cli, self.work, self.timeout = cli, work, timeout
        found = VERSION.search(subprocess.run([cli, '--version'], check=True, capture_output=True,
                                              text=True, timeout=60).stdout)
        if not found:
            raise Problem('oyzu --version names no version')
        self.version = found.group()

    def home(self, directory, binding=''):
        """A new user's machine: nothing of the runner's settings or tokens."""
        keep = ('PATH', 'LANG', 'HTTPS_PROXY', 'HTTP_PROXY', 'NO_PROXY', 'https_proxy', 'http_proxy',
                'no_proxy', 'SSL_CERT_FILE', 'SSL_CERT_DIR')
        env = {name: os.environ[name] for name in keep if name in os.environ}
        for name in ('home', 'config', 'data', 'cache', 'state', 'tmp'):
            (directory / name).mkdir()
        env.update(HOME=str(directory / 'home'), XDG_CONFIG_HOME=str(directory / 'config'),
                   XDG_DATA_HOME=str(directory / 'data'), XDG_CACHE_HOME=str(directory / 'cache'),
                   XDG_STATE_HOME=str(directory / 'state'), TMPDIR=str(directory / 'tmp'),
                   OYZU_USER_CONFIG=str(directory / 'user.toml'), NO_COLOR='1',
                   GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL=os.devnull,
                   GIT_AUTHOR_NAME='sample', GIT_AUTHOR_EMAIL='sample@example.invalid',
                   GIT_COMMITTER_NAME='sample', GIT_COMMITTER_EMAIL='sample@example.invalid')
        # The install script turns previews on for a new user.
        (directory / 'user.toml').write_text('[plugins]\npreview = true\n' + binding, encoding='utf-8')
        return env

    def call(self, repo, env, *args):
        try:
            result = subprocess.run([self.cli, '-C', str(repo), '--json', *args], env=env, text=True,
                                    capture_output=True, timeout=self.timeout)
        except subprocess.TimeoutExpired:
            raise Problem(f'oyzu {args[0]} did not finish in {self.timeout} seconds') from None
        if result.returncode:
            raise error(result)
        return json.loads(result.stdout)

    def temporary(self):
        return tempfile.TemporaryDirectory(dir=self.work, ignore_cleanup_errors=True)

    def offered(self, reference):
        """The published releases this oyzu may select, the one it picks first."""
        with self.temporary() as directory:
            env = self.home(Path(directory))
            try:
                found = self.call(directory, env, 'plugins', 'versions', reference, '--refresh')
            except Failed as failed:
                if failed.code == UNKNOWN:
                    return []
                raise
        if found['coverage']['unavailable'] is not None:
            raise Problem('the published catalog could not be read')
        rows = [row for row in found['versions'] if row['eligible']]
        rows.sort(key=lambda row: 'adoption-candidate' not in row['labels'])
        return [(row['version'], row['release']) for row in rows]

    def build(self, name, reference, binding=None):
        """Build the sample and return the release digest oyzu locked."""
        with self.temporary() as directory:
            directory = Path(directory)
            env = self.home(directory, '' if binding is None else
                            f'[plugins.packages]\n{json.dumps(reference)} = {{ oci = {json.dumps(binding)} }}\n')
            repo = directory / 'repo'
            shutil.copytree(SAMPLES / name, repo)
            (repo / 'build.yaml').write_text(f'builds:\n  sample:\n    uses: {reference}\n', encoding='utf-8')
            for args in (['init', '-q'], ['add', '.'], ['commit', '-q', '-m', 'sample']):
                subprocess.run(['git', *args], cwd=repo, env=env, check=True, capture_output=True, timeout=60)
            result = self.call(repo, env, 'build', '--no-cache')
            if result.get('status') != 'succeeded' or not result.get('artifacts'):
                raise Problem('the build reported success but made nothing')
            lock = tomllib.loads((repo / 'oyzu.lock').read_text(encoding='utf-8'))
            locked = [row['release'] for row in lock.get('plugin', []) if row['reference'] == reference]
            if len(locked) != 1:
                raise Problem(f'oyzu.lock does not record one release for {reference}')
            return locked[0]


def route(release):
    for row in release.get('routes', []):
        if row['type'] == 'oci' and row['reference'].endswith('@' + release['root_digest']):
            return row['reference']
    raise Problem('the entry has no OCI route to its root digest')


def try_release(oyzu, name, reference, package, release, first):
    """`built` or `refused`, or a Problem saying what to change."""
    label = f'{package} {release["version"]}'
    waiting = first is not None and number(oyzu.version) < number(first)
    try:
        locked = oyzu.build(name, reference, route(release))
    except Failed as failed:
        if failed.code != REFUSED:
            raise
        if not waiting:
            raise Problem(f'oyzu {oyzu.version} refuses {label}. If it is meant for a newer oyzu, list it in '
                          f'{NEWER}. {failed}') from None
        # The catalog entry decides who is offered the release, so it must name
        # the features the package itself is refused for.
        listed = [feature for role in release['roles'] if role['role'] == 'builder' for feature in role['features']]
        told = FEATURES.search(str(failed))
        if not told or sorted(told.group(1).split(', ')) != sorted(listed):
            raise Problem(f'{label} is refused, but its catalog entry lists other features than the package, '
                          f'so oyzu {oyzu.version} could still pick it. {failed}') from None
        return 'refused', f'needs oyzu {first}'
    if locked != release['root_digest']:
        raise Problem(f'oyzu.lock records {locked}, not {release["root_digest"]}')
    if waiting:
        raise Problem(f'oyzu {oyzu.version} builds with {label}, so remove it from {NEWER}')
    return 'built', ''


def builder(package, releases):
    """The sample name and reference of a builder package, or None."""
    name = package.partition('/')[2]
    profiles = [profile['name'] for release in releases for profile in release['profiles']
                if profile['role'] == 'builder']
    if not profiles:
        return None
    if not (SAMPLES / name).is_dir():
        raise Problem(f'add a sample project for {package} in .github/samples/{name}')
    return name, f'{name}/{profiles[-1] if "app" not in profiles else "app"}'


def check(oyzu, planned, known, first, everything=False):
    """Rows of (release, status, detail). Every status outside PASSED needs a reader.

    `everything` also builds with what people get for each package that has no
    refused, withdrawn or removed release.
    """
    rows = []

    def attempt(label, action):
        try:
            rows.append((label, *action()))
        except (Problem, OSError, ValueError, KeyError, subprocess.SubprocessError) as problem:
            rows.append((label, 'failed', str(problem)))
        print(f'{rows[-1][1]}: {label} {rows[-1][2]}', flush=True)
        return rows[-1][1]

    for package, (changed, gone) in planned.items():
        try:
            found = builder(package, [release for (owner, _), release in known.items() if owner == package])
        except Problem as problem:
            rows.append((package, 'failed', str(problem)))
            continue
        if found is None:
            rows.append((package, 'not checked', 'only builders can build a sample'))
            continue
        name, reference = found
        moved = set(gone)
        for release in changed:
            label = f'{package} {release["version"]}'
            if not any(row['os'] == 'linux' and row['arch'] == 'amd64' for row in release['platforms']):
                rows.append((label, 'not checked', 'has no Linux x64 build'))
                continue
            key = package, release['version']
            if attempt(label, lambda: try_release(oyzu, name, reference, package, release, first.get(key))) == 'refused':
                moved.add(release['version'])
        if moved or everything:
            attempt(f'{package} for today\'s oyzu', lambda: fallback(oyzu, name, reference, moved))
    return rows


def fallback(oyzu, name, reference, moved):
    """Build with what people get when the `moved` versions are not on offer."""
    offered = oyzu.offered(reference)
    left = [row for row in offered if row[0] not in moved]
    if not left:
        return 'none left', f'oyzu {oyzu.version} has no release of this plugin to use'
    version, release = left[0]
    # Let oyzu choose when the published catalog already gives this answer.
    bound = None if left[0] == offered[0] else f'ghcr.io/oyzuai/plugins/{name}@{release}'
    locked = oyzu.build(name, reference, bound)
    if locked != release:
        raise Problem(f'expected {version} ({release}), but oyzu picked {locked}')
    return 'built', f'uses {version}'


def report(version, rows):
    lines = [f'### Plugins with public oyzu {version}', '', '| Release | Result | Detail |', '| --- | --- | --- |']
    lines += ['| ' + ' | '.join(' '.join(cell.replace('|', '\\|').split()) for cell in row) + ' |' for row in rows]
    return '\n'.join(lines) + '\n'


def at(base, path):
    """A TOML file as it is on the base branch; empty when it is not there."""
    listed = subprocess.run(['git', 'ls-tree', '--name-only', base, '--', path], check=True,
                            capture_output=True, text=True).stdout.strip()
    if not listed:
        return {}
    return tomllib.loads(subprocess.run(['git', 'show', f'{base}:{path}'], check=True,
                                        capture_output=True, text=True).stdout)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('command', choices=['list', 'check', 'every'])
    parser.add_argument('--base', default='origin/main', help='branch to compare with (default: origin/main)')
    parser.add_argument('--cli', help='the public oyzu executable')
    parser.add_argument('--timeout', type=int, default=900, help='seconds for one build (default: 900)')
    parser.add_argument('--summary', type=Path)
    args = parser.parse_args()
    new = tomllib.loads(Path(CATALOG).read_text(encoding='utf-8'))
    try:
        first = newer(tomllib.loads(Path(NEWER).read_text(encoding='utf-8')))
        old = at(args.base, CATALOG)
        planned = plan(old, new, newer(at(args.base, NEWER)), first)
        names = unbuilt(old, new)
    except Problem as problem:
        print(problem, file=sys.stderr)
        return 1
    if args.command == 'list':
        for package, (changed, gone) in planned.items():
            print(package, *(release['version'] for release in changed), *(f'-{version}' for version in sorted(gone)))
        for name in names:
            print(name)
        return 0
    if not args.cli:
        parser.error(f'{args.command} needs --cli')
    known = {**releases(old), **releases(new)}
    with tempfile.TemporaryDirectory(prefix='public-oyzu-', ignore_cleanup_errors=True) as work:
        oyzu = Oyzu(str(Path(args.cli).resolve(strict=True)), work, args.timeout)
        if args.command == 'every':
            planned = {package: planned.get(package, ([], set())) for package in sorted({owner for owner, _ in known})}
        rows = check(oyzu, planned, known, first, everything=args.command == 'every')
        rows += [(name, 'not checked', 'no sample tries this change') for name in names]
        text = report(oyzu.version, rows)
    print(text)
    if args.summary:
        with args.summary.open('a', encoding='utf-8') as summary:
            summary.write(text)
    for label, status, detail in rows:
        if status == 'failed':
            print(f'::error title=Public oyzu::{label}: {" ".join(detail.split())}')
        elif status not in PASSED:
            print(f'::warning title=Public oyzu::{label}: {status}, {detail}')
    return int(any(status == 'failed' for _, status, _ in rows))


if __name__ == '__main__':
    raise SystemExit(main())
