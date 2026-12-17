#!/usr/bin/env python3
"""Exercise the actual one-shot FSHR/FSH1 exchange, not only pre-buffered input."""
from concurrent.futures import ThreadPoolExecutor, TimeoutError
import json
from pathlib import Path
import subprocess
import sys
import tempfile

from run import environment, frame


def main():
    flash = str(Path(sys.argv[1]).resolve())
    results = {}
    with tempfile.TemporaryDirectory(prefix='fsh-standby-') as tmp:
        base = Path(tmp)
        work = base / '中文 path'
        work.mkdir()
        home = base / 'home'
        home.mkdir()
        env = environment(home)
        worker = dict(env, EDGE_PARENT='old', EDGE_REMOVE='old')
        child = dict(env, EDGE_PARENT='新值', EDGE_CHILD='a b=c')
        checks = [
            ('env-cwd', 'printf "%s|%s|%s" "$EDGE_PARENT" "$EDGE_CHILD" "${EDGE_REMOVE-unset}"; echo here > spot',
             0, '新值|a b=c'.encode() + b'|unset', b'', 3000),
            ('empty-stdin', 'read -r x; echo rc=$?; cat', 0, b'rc=1\n', b'', 3000),
            ('streams-exit', 'echo out; echo err >&2; exit 7', 7, b'out\n', b'err\n', 3000),
            ('long-frame', '#' + 'x' * 70000 + '\necho done', 0, b'done\n', b'', 3000),
            ('timeout', 'echo before; sleep 2; echo wrong > after', 124, b'before\n', None, 350),
        ]
        for name, script, rc, out, err, ms in checks:
            with ThreadPoolExecutor(1) as pool, subprocess.Popen(
                [flash, '--standby'], cwd=base, env=worker, stdin=subprocess.PIPE,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0,
            ) as p:
                try:
                    # Wait for the worker *before* sending anything, just like the plugin.
                    ready = pool.submit(p.stdout.read, 4).result(timeout=5)
                    stdout, stderr = p.communicate(frame(script, work, child, ms), timeout=8)
                except (TimeoutError, subprocess.TimeoutExpired):
                    p.kill()
                    p.communicate()
                    results[name] = False
                    continue
                ok = (ready == b'FSHR' and p.returncode == rc and stdout == out
                      and (stderr == err if err is not None else b'timed out' in stderr))
                if name == 'env-cwd':
                    spot = work / 'spot'
                    ok = ok and spot.is_file() and spot.read_bytes() == b'here\n'
                if name == 'timeout':
                    ok = ok and not (work / 'after').exists()
                results[name] = ok
                if not ok:
                    print(name, ready, p.returncode, stdout[:200], stderr[:200], file=sys.stderr)
    print(json.dumps(results))
    return int(not all(results.values()))


if __name__ == '__main__':
    sys.exit(main())
