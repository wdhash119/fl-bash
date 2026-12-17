#!/usr/bin/env python3
"""Black-box differential tests for flash-sh. No third-party dependencies."""
import argparse
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import struct
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor


HERE = Path(__file__).resolve().parent
WIN = os.name == 'nt'
SUITES = {'base': ('cases.txt',), 'extended': ('extended.txt',)}
# Keep the published 908-case baseline stable.
SUITES['all'] = SUITES['base'] + SUITES['extended']
SUITES['incremental'] = ('incremental.txt',)
SUITES['saturation'] = ('saturation.txt',)
SUITES['stream-io'] = ('stream-io.txt',)
SUITES['applet-data'] = ('applet-data.txt',)
SUITES['launch-env'] = ('launch-env.txt',)
SUITES['filesystem'] = ('filesystem.txt',)
SUITES['module-grammar'] = ('module-grammar.txt',)
SUITES['module-arith'] = ('module-arith.txt',)
SUITES['module-awk-sed'] = ('module-awk-sed.txt',)
SUITES['module-datetime'] = ('module-datetime.txt',)


def cases(suite='base'):
    seen = set()
    for filename in SUITES[suite]:
        source = (HERE / filename).read_text(encoding='utf-8')
        for section in re.split(r'^### ', source, flags=re.M)[1:]:
            header, script = section.split('\n', 1)
            name, *argv = shlex.split(header)
            if name in seen or not script.strip():
                raise ValueError(f'{filename}: {header}')
            seen.add(name)
            yield name, script.rstrip('\n') + '\n', argv


def environment(home):
    env = dict(HOME=str(home), LANG='C.UTF-8', LC_ALL='C.UTF-8', TZ='UTC', TERM='dumb')
    if WIN:
        for key in ('SystemRoot', 'WINDIR', 'TEMP', 'TMP', 'USERPROFILE', 'COMSPEC', 'OS', 'PATHEXT'):
            if key in os.environ:
                env[key] = os.environ[key]
        env.setdefault('OS', 'Windows_NT')
        env.setdefault('COMSPEC', str(Path(env['SystemRoot']) / 'System32' / 'cmd.exe'))
        env.setdefault('PATHEXT', '.COM;.EXE;.BAT;.CMD')
        env['PATH'] = os.environ['PATH']
    else:
        env['PATH'] = '/usr/local/bin:/usr/bin:/bin'
    return env


def frame(script, work, env, ms):
    def field(text):
        raw = str(text).encode('utf-8')
        return struct.pack('<I', len(raw)) + raw
    return (b'FSH1' + struct.pack('<Q', ms) + field(work) + field(script)
            + struct.pack('<I', len(env)) + b''.join(field(k) + field(v) for k, v in env.items()))


def text(raw):
    # Compare bytes before decoding. Preserve NUL, CR, and non-UTF-8 in the report.
    try:
        return raw.decode('utf-8')
    except UnicodeDecodeError:
        return {'hex': raw.hex()}


def files(work):
    result = {}
    for path in sorted(work.rglob('*')):
        key = path.relative_to(work).as_posix()
        if path.is_symlink():
            result[key] = ('link', os.readlink(path))
        elif path.is_dir():
            result[key] = ('dir', '')
        elif path.is_file():
            result[key] = ('file', path.read_bytes().hex())
    return result


def execute(shell, mode, case, timeout, no_inproc=False, path_prefix=None):
    _, script, argv = case
    with tempfile.TemporaryDirectory(prefix='fsh-edge-') as tmp:
        home, work = Path(tmp) / 'home', Path(tmp) / 'work'
        home.mkdir()
        work.mkdir()
        env = environment(home)
        if path_prefix is not None:
            env['PATH'] = str(path_prefix) + os.pathsep + env['PATH']
        if no_inproc:
            env['FLASH_SH_NO_INPROC'] = '1'
        payload = b''
        if argv:
            args = argv
            if '{stdin}' in argv:
                args = [a for a in argv if a != '{stdin}']
                payload = script.encode()
            elif 'case.sh' in argv:
                (work / 'case.sh').write_bytes(script.encode())
        elif mode == 'file':
            (work / 'case.sh').write_bytes(script.encode())
            args = ['case.sh']
        elif mode == 'standby':
            args = ['--standby']
            payload = frame(script, work, env, int(timeout * 1000))
        else:
            args = ['-c', script, 'flash-sh']
        try:
            p = subprocess.run([shell, *args], cwd=tmp if mode == 'standby' else work,
                               env=env, input=payload, capture_output=True, timeout=timeout + 1)
        except subprocess.TimeoutExpired:
            return dict(rc='timeout', out=b'', err=b'', files={})
        out, rc = p.stdout, p.returncode
        if mode == 'standby':
            if out.startswith(b'FSHR'):
                out = out[4:]
            else:
                rc = 'no FSHR: %s' % rc
        tree = files(work)
        if tree.get('case.sh') == ('file', script.encode().hex()):
            tree.pop('case.sh')
        return dict(rc=rc, out=out, err=p.stderr, files=tree)


def compare(ref, got):
    diff = [k for k in ('rc', 'out', 'files') if ref[k] != got[k]]
    if not isinstance(ref['rc'], int) or not isinstance(got['rc'], int):
        diff.append('execution')
    if bool(ref['err']) != bool(got['err']):
        diff.append('stderr-presence')
    elif ref['err'] != got['err']:
        diff.append('stderr-text')
    return diff


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('flash', type=Path)
    p.add_argument('--ref', default=r'C:\Program Files\Git\bin\bash.exe' if WIN else '/bin/bash')
    p.add_argument('--ref-path-prefix', type=Path,
                   help='prepend a tool directory to the reference PATH only')
    p.add_argument('--modes', nargs='+', choices=['file', 'c', 'standby', 'cli'],
                   default=['file', 'c', 'standby', 'cli'])
    p.add_argument('--suite', choices=SUITES, default='base',
                   help='case set to run (default: base)')
    p.add_argument('--only', default='', help='substring of case ID')
    p.add_argument('--jobs', type=int, default=4)
    p.add_argument('--timeout', type=float, default=6)
    p.add_argument('--json', type=Path)
    p.add_argument('--no-inproc', action='store_true')
    a = p.parse_args()
    if a.jobs < 1 or not 0 < a.timeout <= 600:
        p.error('jobs must be positive and timeout must be in (0,600]')
    ref, flash = shutil.which(a.ref), str(a.flash.resolve())
    if not ref or not Path(flash).is_file():
        p.error('reference or candidate not found')
    ref = os.path.abspath(ref)
    if a.ref_path_prefix is not None:
        a.ref_path_prefix = a.ref_path_prefix.resolve()
        if not a.ref_path_prefix.is_dir() or os.pathsep in str(a.ref_path_prefix):
            p.error('--ref-path-prefix must name one existing directory')
    if os.path.samefile(ref, flash):
        p.error('reference and candidate must be different executables')
    todo = [c for c in cases(a.suite) if a.only in c[0] and any((m == 'cli') == bool(c[2]) for m in a.modes)]
    if not todo:
        p.error('no matching cases')

    def run_case(case):
        name, script, args = case
        results, refs = {}, {}
        for mode in a.modes:
            if (mode == 'cli') != bool(args):
                continue
            refmode = 'c' if mode == 'standby' else mode
            if refmode not in refs:
                refs[refmode] = execute(ref, refmode, case, a.timeout, path_prefix=a.ref_path_prefix)
            expected = refs[refmode]
            actual = execute(flash, mode, case, a.timeout, a.no_inproc)
            diff = compare(expected, actual)
            results[mode] = dict(diff=diff, bash=expected, flash=actual)
        return dict(id=name, script=script, argv=args, modes=results)

    with ThreadPoolExecutor(a.jobs) as pool:
        rows = list(pool.map(run_case, todo))
    failures = 0
    for mode in a.modes:
        tests = [r for r in rows if mode in r['modes']]
        if not tests:
            continue
        bad = wording = 0
        for row in tests:
            diff = row['modes'][mode]['diff']
            if diff == ['stderr-text']:
                wording += 1
            elif diff:
                print(mode, row['id'], ','.join(diff))
                bad += 1
        failures += bad
        print(f'{mode}: {len(tests)} tests, {bad} differences, {wording} stderr-text only')
    if a.json:
        def version(cmd):
            return text(subprocess.check_output([cmd, '--version'])).splitlines()[0]
        report = dict(platform=sys.platform, bash=version(ref), flash=version(flash),
                      suite=a.suite, no_inproc=a.no_inproc, cases=rows)
        a.json.write_text(json.dumps(report, ensure_ascii=False, indent=2, default=text) + '\n', encoding='utf-8')
    return int(bool(failures))


if __name__ == '__main__':
    sys.exit(main())
