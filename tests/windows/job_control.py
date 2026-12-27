"""Windows black-box tests. Run: python tests/windows/job_control.py PATH_TO_FLASH_SH [-v]

No image-name kills. Each case uses a fresh cwd and holds handles to its own
processes. Failed assertions are made before teardown; cleanup is not an EOF.
"""
import ctypes
import json
import os
from pathlib import Path
import shlex
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest

if os.name != 'nt':
    raise unittest.SkipTest('Windows process and pipe tests')

import _winapi as win
from job_child import job_pids

HERE = Path(__file__).resolve().parent


def environment(home):
    env = dict(HOME=str(home), LANG='C.UTF-8', LC_ALL='C.UTF-8', TZ='UTC', TERM='dumb')
    for key in ('SystemRoot', 'WINDIR', 'TEMP', 'TMP', 'USERPROFILE', 'COMSPEC', 'OS', 'PATHEXT'):
        if key in os.environ:
            env[key] = os.environ[key]
    env.setdefault('OS', 'Windows_NT')
    env.setdefault('COMSPEC', str(Path(env['SystemRoot']) / 'System32' / 'cmd.exe'))
    env.setdefault('PATHEXT', '.COM;.EXE;.BAT;.CMD')
    env['PATH'] = os.environ['PATH']
    return env


def frame(script, work, env, ms):
    def field(text):
        raw = str(text).encode('utf-8')
        return struct.pack('<I', len(raw)) + raw
    return (b'FSH1' + struct.pack('<Q', ms) + field(work) + field(script)
            + struct.pack('<I', len(env)) + b''.join(field(k) + field(v) for k, v in env.items()))


HELPER = [sys.executable, '-I', '-S', str(HERE / 'job_child.py')]
FAST_MS = 300  # after the handshake, excluding startup; catches a fixed 400 ms drain
SUBSTITUTION = 'v=$(%s); rc=$?; printf "%%s\\n" "$v"; exit "$rc"'
clock = time.perf_counter


def child(*args):
    # Keep argv[0] a plain word: a quoted command name makes `cmd &` a
    # thread job with a synthetic $!, not a direct OS child.
    return shlex.join([Path(sys.executable).name, *HELPER[1:], *args])


def signalled(handle, ms=0):
    return win.WaitForSingleObject(handle, ms) == win.WAIT_OBJECT_0


def handle_count(process):
    n = ctypes.c_ulong()
    if not ctypes.windll.kernel32.GetProcessHandleCount(ctypes.c_void_p(int(process)), ctypes.byref(n)):
        raise ctypes.WinError()
    return n.value


def close_process(handle):
    try:
        if not signalled(handle, 250):
            try:
                win.TerminateProcess(handle, 1)
            except PermissionError:
                # KILL_ON_JOB_CLOSE may already be terminating the process.
                if not signalled(handle, 1000):
                    raise
            if not signalled(handle, 3000):
                raise TimeoutError('fixture process did not stop')
    finally:
        win.CloseHandle(handle)


class Observed:
    """Watch the process, stdout and stderr independently, including in standby."""
    def __init__(self, p, standby):
        self.p = p
        self.start = clock()
        self.at = {}
        self.data = {}
        self.ready = threading.Event()
        self.threads = []
        for key, stream in [('out', p.stdout), ('err', p.stderr), ('shell', None)]:
            def watch(key=key, stream=stream):
                if stream is None:
                    p.wait()
                else:
                    if standby and key == 'out':
                        self.data['ready'] = stream.read(4)
                        self.ready.set()
                    self.data[key] = stream.read()
                self.at[key] = clock()
            t = threading.Thread(target=watch, daemon=True)
            t.start()
            self.threads.append(t)

    def result(self, seconds=8):
        deadline = clock() + seconds
        for t in self.threads:
            t.join(max(0, deadline - clock()))
            if t.is_alive():
                raise TimeoutError(f'no exit/EOF, events so far: {self.at}')
        return self.p.returncode, self.data['out'], self.data['err']

    def close(self):
        if self.p.poll() is None:
            self.p.kill()
        self.result(5)
        for f in (self.p.stdin, self.p.stdout, self.p.stderr):
            if f and not f.closed:
                f.close()


class WindowsJobs(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix='flash-job-')
        self.addCleanup(tmp.cleanup)
        self.cwd = Path(tmp.name)
        self.env = environment(self.cwd)
        self.env['PATH'] = str(Path(sys.executable).parent) + os.pathsep + self.env['PATH']

    def start(self, script, *, options=(), standby=None, env=None, argv=None, **kwargs):
        args = ['--standby'] if standby is not None else [*options, '-c', script]
        p = subprocess.Popen(argv or [FLASH, *args], cwd=self.cwd, env=env or self.env,
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                             stderr=subprocess.PIPE, **kwargs)
        run = Observed(p, standby is not None)
        self.addCleanup(run.close)
        if standby is not None:
            self.assertTrue(run.ready.wait(5), 'missing standby handshake')
            self.assertEqual(run.data['ready'], b'FSHR')
            p.stdin.write(frame(script, self.cwd, self.env, standby))
            p.stdin.close()
        return run

    def marker(self, run, name):
        path = self.cwd / name
        deadline = clock() + 5
        while not path.exists():
            if clock() > deadline or run.p.poll() is not None:
                self.fail(f'missing {name}: {run.p.returncode}, {run.data.get("err")!r}')
            time.sleep(0.005)
        return path

    def actors(self, run):
        handles = []
        for pid in json.loads(self.marker(run, 'pids').read_text()):
            if pid is None:
                handles.append(None)
                continue
            # SYNCHRONIZE | PROCESS_TERMINATE; pin the object before releasing the root.
            h = win.OpenProcess(0x100001, False, pid)
            self.addCleanup(close_process, h)
            self.assertFalse(signalled(h))
            handles.append(h)
        return handles

    def scope(self, streams, script='%s', *, hold_shell=False, **kwargs):
        run = self.start(script % child('root', streams), **kwargs)
        root, leaf = self.actors(run)
        (self.cwd / 'release').touch()
        self.assertTrue(signalled(root, 4000), 'root did not exit')
        run.at['root'] = clock()
        alive = leaf is not None and not signalled(leaf, FAST_MS)
        if hold_shell:
            self.marker(run, 'next')
            self.assertIsNone(run.p.poll())
            run.p.stdin.write(b'ok\n')
            run.p.stdin.close()
        result = run.result()
        ms = {k: round((v - run.start) * 1000, 1) for k, v in run.at.items()}
        delay = max(ms[k] for k in ('out', 'err', 'shell')) - ms['root']
        print(f'\n{self._testMethodName}: root={ms["root"]} shell={ms["shell"]} '
              f'EOF(out/err)={ms["out"]}/{ms["err"]} ms; '
              f'leaf@{FAST_MS}ms={"n/a" if leaf is None else "alive" if alive else "gone"}',
              flush=True)
        out = (b'leaf-out\n' if 'out' in streams else b'') + b'root-out\n'
        err = (b'leaf-err\n' if 'err' in streams else b'') + b'root-err\n'
        self.assertEqual(result, (23, out, err))
        if hold_shell:
            self.assertFalse(alive, 'foreground descendant survived while shell awaited next input')
            return  # the harness deliberately delayed shell exit / external EOF
        self.assertFalse(alive, f'descendant alive after root exit; exit/EOF lag {delay:.1f} ms')
        self.assertLess(delay, FAST_MS, 'unexpected fixed drain delay')

    def test_normal_exit(self):
        self.scope('none')

    def test_large_binary_both_streams(self):
        rc, out, err = self.start(child('large')).result()
        self.assertEqual(rc, 17)
        for fd, data in enumerate([out, err], 1):
            self.assertEqual(data, bytes(range(256)) * 2048 + bytes([fd]))

    def test_external_stdout(self):
        self.scope('out')

    def test_external_stderr(self):
        self.scope('err')

    def test_external_both(self):
        self.scope('out-err')

    def test_substitution(self):
        self.scope('out', SUBSTITUTION)

    def test_pipeline(self):
        self.scope('out', 'set -o pipefail; %s | cat')

    def test_timeout_pipeline(self):
        self.scope('out', 'set -o pipefail; timeout 5 %s | cat')

    def test_foreground_scope_before_script_exit(self):
        # Top-level exit would mask the leak via KILL_ON_JOB_CLOSE. Keep the
        # interpreter alive on stdin after it has reaped the foreground command.
        self.scope('out-err', '%s; rc=$?; echo ready > next; read ack; exit "$rc"', hold_shell=True)

    def test_keep_descendants_opt_out(self):
        # Opt-out switch FLASH_SH_KEEP_DESCENDANTS=1 allows a foreground helper's
        # spawned descendant to remain alive until the outer shell exits.
        env = dict(self.env, FLASH_SH_KEEP_DESCENDANTS='1')
        run = self.start(child('root', 'out-err') + '; rc=$?; echo ready > next; read ack; exit "$rc"', env=env)
        root, leaf = self.actors(run)
        (self.cwd / 'release').touch()
        self.assertTrue(signalled(root, 4000))
        self.marker(run, 'next')
        self.assertIsNone(run.p.poll())
        self.assertFalse(signalled(leaf, 150), 'descendant was reaped despite FLASH_SH_KEEP_DESCENDANTS=1')
        run.p.stdin.write(b'ok\n')
        run.p.stdin.close()
        self.assertEqual(run.result(), (23, b'leaf-out\nroot-out\n', b'leaf-err\nroot-err\n'))
        self.assertTrue(signalled(leaf, 1000))

    def test_background_wait(self):
        run = self.start(child('peer') + ' & p=$!; ' + child('echo') +
                         '; echo "$p" > bg.pid; kill -0 "$p" || exit 91; echo go > peer.release; wait "$p"')
        self.assertEqual(run.result(), (13, b'out\npeer\n', b'err\n'))
        self.assertEqual(int((self.cwd / 'bg.pid').read_text()), int((self.cwd / 'peer.ready').read_text()))

        # An expanded command name uses the background thread path. Waiting
        # for its root must not reap its descendants while the shell is alive.
        exe, args = child('root', 'out-err').split(' ', 1)
        run = self.start(f'tool={exe}; "$tool" {args} & p=$!; wait "$p"; '
                         'rc=$?; echo done > next; read ack; exit "$rc"')
        root, leaf = self.actors(run)
        (self.cwd / 'release').touch()
        self.assertTrue(signalled(root, 4000))
        self.marker(run, 'next')
        self.assertIsNone(run.p.poll())
        self.assertFalse(signalled(leaf, 100), 'background descendant reaped by wait')
        run.p.stdin.close()
        self.assertEqual(run.result(), (23, b'leaf-out\nroot-out\n', b'leaf-err\nroot-err\n'))
        self.assertTrue(signalled(leaf, 1000))

    def test_disown_view(self):
        run = self.start(child('peer') + ' > peer.log & p=$!; disown; jobs; ' + child('echo') +
                         '; kill -0 "$p" || exit 91; echo go > peer.release')
        self.assertEqual(run.result(), (0, b'out\n', b'err\n'))

    def test_sibling_pipeline(self):
        # The two external processes overlap; the consumer needs EOF to finish.
        run = self.start(child('producer') + ' | ' + child('consumer'))
        self.assertEqual(run.result(), (13, b'out\npeer\n', b'err\n'))

    def test_nested_shell(self):
        inner = shlex.join([FLASH, '-c', child('echo') + '; exit 9'])
        run = self.start(child('peer') + ' & p=$!; ' + inner +
                         '; rc=$?; echo go > peer.release; wait "$p"; echo "$rc:$?"')
        self.assertEqual(run.result(), (0, b'out\npeer\n9:13\n', b'err\n'))

    def probe_inheritance(self, applet=False):
        # Hand exactly one extra inheritable object to flash-sh. A positive
        # control verifies that the launcher and the child agree on its identity.
        k = ctypes.windll.kernel32
        k.CreateEventW.restype = ctypes.c_void_p
        event = k.CreateEventW(None, True, False, None)
        if not event:
            raise ctypes.WinError()
        self.addCleanup(win.CloseHandle, event)
        os.set_handle_inheritable(event, True)
        info = subprocess.STARTUPINFO(lpAttributeList={'handle_list': [event]})
        probe = HELPER + ['event', str(event)]
        control = self.start(None, argv=probe, startupinfo=info)
        self.assertEqual(control.result(), (0, b'probed\n', b''))
        self.assertTrue(signalled(event), 'positive inheritance control failed')
        self.assertTrue(k.ResetEvent(ctypes.c_void_p(event)))
        if applet:
            run = self.start(None, argv=[FLASH, 'env', *probe], startupinfo=info,
                             env=dict(self.env, FLASH_SH_APPLET='1'))
        else:
            run = self.start(shlex.join(probe), startupinfo=info)
        self.assertEqual(run.result(), (0, b'probed\n', b''))
        self.assertFalse(signalled(event), 'non-stdio event inherited by external program')

    def test_unrelated_handle(self):
        self.probe_inheritance()

    def test_env_applet_handle(self):
        self.probe_inheritance(applet=True)

    def test_parallel_pipe_isolation(self):
        # Each reader must get its own EOF even though the slow peer is
        # deliberately still alive. Do not rely on total wall-clock duration.
        commands = ['(v=$(' + child('peer') + '); echo "$v" > slow) &']
        for i in range(6):
            commands.append('(v=$(' + child('fast', str(i)) + f'); echo "$v" > fast{i}) &')
        run = self.start('\n'.join(commands) + '\nwait')
        self.marker(run, 'peer.ready')
        for i in range(6):
            self.marker(run, f'fast{i}')
        self.assertFalse((self.cwd / 'slow').exists())
        (self.cwd / 'peer.release').touch()
        self.assertEqual(run.result(), (0, b'', b''))
        self.assertEqual((self.cwd / 'slow').read_bytes(), b'peer\n')
        for i in range(6):
            self.assertEqual((self.cwd / f'fast{i}').read_bytes(), f'{i}\n'.encode())

    def test_merged_stdio(self):
        self.assertEqual(self.start(child('echo') + ' 2>&1').result(), (0, b'out\nerr\n', b''))

    def test_missing_and_invalid_stdio(self):
        # Popen normally repairs missing handles. Use CreateProcess directly
        # for the outer launch; successful execution is observed via a file.
        for value in [0, ctypes.c_void_p(-1).value]:
            with self.subTest(handle=value):
                info = subprocess.STARTUPINFO()
                info.dwFlags = subprocess.STARTF_USESTDHANDLES
                info.hStdInput = info.hStdOutput = info.hStdError = value
                marker = self.cwd / f'ok-{value}'
                line = subprocess.list2cmdline([FLASH, '-c', child('mark', marker.name)])
                hp, ht, _, _ = win.CreateProcess(FLASH, line, None, None, False,
                                                 subprocess.CREATE_NO_WINDOW, self.env,
                                                 str(self.cwd), info)
                win.CloseHandle(ht)
                self.addCleanup(close_process, hp)
                self.assertTrue(signalled(hp, 5000))
                self.assertEqual(win.GetExitCodeProcess(hp), 0)
                self.assertTrue(marker.exists())

    def test_console_stdio(self):
        with subprocess.Popen([FLASH, '-c', child('console')], cwd=self.cwd, env=self.env,
                              creationflags=subprocess.CREATE_NEW_CONSOLE, startupinfo=hidden()) as p:
            try:
                self.assertEqual(p.wait(5), 0)
            finally:
                if p.poll() is None:
                    p.kill()
        self.assertTrue((self.cwd / 'console.ok').exists())

    def test_failed_spawn_handles(self):
        # An existing invalid image reaches CreateProcess; a missing name
        # would fail earlier in shell resolution and exercise no handles.
        (self.cwd / 'invalid.exe').write_bytes(b'not a Windows executable')
        failure = './invalid.exe 2>/dev/null; [[ $? == 126 ]] || exit 92'
        run = self.start(f'{failure}; echo warm > warm; read a; '
                         f'for ((i=0;i<64;i++)); do {failure}; done; '
                         'echo done > done; read b')
        counts = []
        for marker in ['warm', 'done']:
            self.marker(run, marker)
            counts.append(handle_count(run.p._handle))
            run.p.stdin.write(b'ok\n')
            run.p.stdin.flush()
        self.assertEqual(run.result(), (0, b'', b''))
        self.assertLessEqual(counts[1] - counts[0], 2, f'handle counts: {counts}')

    def test_native_args_env_cwd(self):
        args = ['', '空 格', 'a"b', 'tail \\', 'x=y', 'a&b', 'a\tb', '🪟', r'a\\"b', 'two \\\\', '']
        work = self.cwd / '中文 dir'
        work.mkdir()
        run = self.start("cd '中文 dir'; PROBE='中文 x=y' " + child('argv', *args))
        rc, out, err = run.result()
        self.assertEqual((rc, err), (0, b''))
        self.assertEqual(json.loads(out), [args, str(work), '中文 x=y'])
        # Exercise the env applet's own bare-name resolution and env_clear.
        run = self.start('env -i PATH=' + shlex.quote(str(Path(sys.executable).parent)) +
                         ' ' + child('argv', *args), env=dict(self.env, PROBE='must not leak', FLASH_SH_NO_INPROC='1'))
        rc, out, err = run.result()
        self.assertEqual((rc, err), (0, b''))
        self.assertEqual(json.loads(out), [args, str(self.cwd), None])

    def test_pathext_batch_and_shebang(self):
        self.env['PATH'] = str(self.cwd) + os.pathsep + self.env['PATH']
        self.env['PATHEXT'] = '.EXE;.CMD;.BAT'
        for ext in ('cmd', 'bat'):
            (self.cwd / f'job{ext}.{ext}').write_bytes(b'@echo %~1\r\n@exit /b 19\r\n')
            self.assertEqual(self.start(f'job{ext} "a b"').result(), (19, b'a b\r\n', b''))
            self.assertEqual(self.start(f'job{ext} "%PATH%"').result(), (19, b'%PATH%\r\n', b''))
        (self.cwd / 'job.sh').write_bytes(b'#!/bin/bash\necho "sh:$1"\n')
        self.assertEqual(self.start('./job.sh "a b"').result(), (0, b'sh:a b\n', b''))

    def test_applet_spawn_paths(self):
        (self.cwd / 'file').touch()
        for script, text in [
            ("awk 'BEGIN {print system(\"echo system\")}'", 'system\n0'),
            ("awk 'BEGIN {\"echo awk\" | getline v; print v}'", 'awk'),
            ("awk 'BEGIN {print \"pipe\" | \"cat\"}'", 'pipe'),
            ("echo input | sed 'e echo sed'", 'sed\ninput'),
            (r'find file -exec echo found {} \;', 'found file'),
            ('echo argument | xargs echo', 'argument'),
            ('env PROBE=env printenv PROBE', 'env'),
        ]:
            with self.subTest(script=script):
                run = self.start(script, env=dict(self.env, FLASH_SH_NO_INPROC='1'))
                self.assertEqual(run.result(), (0, (text + '\n').encode(), b''))

    def test_cli_timeout(self):
        run = self.start(child('root', 'out-err'), options=['--timeout', '1.5'])
        handles = self.actors(run)
        rc, out, err = run.result()
        self.assertEqual((rc, out), (124, b'leaf-out\nroot-out\n'))
        self.assertIn(b'timed out', err)
        self.assertTrue(all(signalled(h, 1000) for h in handles))

    def test_explicit_124(self):
        self.assertEqual(self.start('exit 124', options=['--timeout', '3']).result(),
                         (124, b'', b''))

    def test_builtin_timeout(self):
        for flags, code in [('', 124), ('--preserve-status', 143), ('-s KILL', 137),
                            ('-k 0.2', 124)]:
            with self.subTest(flags=flags):
                self.assertEqual(self.start(f'timeout {flags} 0.2 sleep 4').result(),
                                 (code, b'', b''))

    def test_builtin_timeout_tree(self):
        # A still-running shell rules out cleanup by the outer Job at exit.
        run = self.start('timeout 1.5 ' + child('root', 'out-err') +
                         '; rc=$?; echo done > next; read ack; exit "$rc"')
        handles = self.actors(run)
        self.marker(run, 'next')
        self.assertTrue(all(signalled(h, 1000) for h in handles))
        self.assertIsNone(run.p.poll())
        run.p.stdin.close()
        self.assertEqual(run.result(), (124, b'leaf-out\nroot-out\n', b'leaf-err\nroot-err\n'))

    def test_timeout_admission(self):
        # Let the OS schedule the child before the parent gets another turn.
        # Only pause our own shell's original thread, never the child. A
        # JOB_LIST launch or a suspended-then-assigned child is safe either way.
        k = ctypes.windll.kernel32
        k.CreateJobObjectW.restype = ctypes.c_void_p
        job = k.CreateJobObjectW(None, None)
        if not job:
            raise ctypes.WinError()
        self.addCleanup(win.CloseHandle, job)
        # Extra exported variables give the parent real launch buffers to
        # release, widening the scheduling window without changing the binary.
        env = dict(self.env)
        env.update({f'PAD_{i}': '1' for i in range(40000)})
        script = 'echo ready > shell.ready; while [[ ! -e launch ]]; do :; done; timeout 5 '
        line = subprocess.list2cmdline([FLASH, '-c', script + child('membership')])
        hp, ht, pid, _ = win.CreateProcess(FLASH, line, None, None, False,
                                           subprocess.CREATE_NO_WINDOW | 4,  # CREATE_SUSPENDED
                                           env, str(self.cwd), subprocess.STARTUPINFO())
        self.addCleanup(close_process, hp)
        self.addCleanup(win.CloseHandle, ht)
        if not k.AssignProcessToJobObject(ctypes.c_void_p(job), ctypes.c_void_p(hp)):
            raise ctypes.WinError()
        thread = ctypes.c_void_p(ht)
        self.assertEqual(k.ResumeThread(thread), 1)
        deadline = clock() + 4
        while not (self.cwd / 'shell.ready').exists():
            if clock() > deadline or signalled(hp):
                self.fail('shell not ready')
            time.sleep(0.005)
        # Ignore any console host that is already in the test's outer Job.
        before = set(job_pids(job))
        (self.cwd / 'launch').touch()
        while not set(job_pids(job)) - before:
            if clock() > deadline or signalled(hp):
                self.fail('timeout did not create the probe')
            time.sleep(0.0005)
        # A drop in transient launch handles is just a scheduling hint.
        # Only the child's own membership samples determine the result.
        peak = handle_count(hp)
        deadline = clock() + 0.1
        while clock() < deadline:
            count = handle_count(hp)
            if peak - count >= 3:
                break
            peak = max(peak, count)
            time.sleep(0)  # yield; a timer tick can skip the entire admission window
        self.assertEqual(k.SuspendThread(thread), 0)
        try:
            deadline = clock() + 0.8
            while clock() < deadline and not (self.cwd / 'sampled').exists():
                time.sleep(0.005)
            early = (self.cwd / 'sampled').exists()
        finally:
            self.assertEqual(k.ResumeThread(thread), 1)
            (self.cwd / 'resumed').touch()
        self.assertTrue(signalled(hp, 7000))
        self.assertEqual(win.GetExitCodeProcess(hp), 0)
        probe, first, later = json.loads((self.cwd / 'membership').read_text())
        print(f'\ntimeout: {early=} shell={pid}, probe={probe}, first={first}, later={later}', flush=True)
        self.assertIn(probe, first)
        self.assertIn(probe, later)
        self.assertNotIn(pid, later, 'timeout never acquired a private job')
        self.assertNotIn(pid, first, 'probe ran before timeout job assignment')

    def test_kill_on_close(self):
        run = self.start(child('root', 'out-err'))
        handles = self.actors(run)
        run.p.kill()
        run.result()
        self.assertTrue(all(signalled(h, 1000) for h in handles))

    def test_ctrl_events(self):
        for event in ('0', '1'):
            with self.subTest(event=event):
                run = self.start(child('ctrl', event) + '; echo not-reached',
                                 creationflags=subprocess.CREATE_NEW_CONSOLE,
                                 startupinfo=hidden())
                self.assertEqual(run.result(), (130, b'before\n', b''))

    def test_standby_scope(self):
        self.scope('out-err', standby=5000)

    def test_standby_substitution(self):
        self.scope('out', SUBSTITUTION, standby=5000)

    def test_standby_timeout(self):
        rc, out, err = self.start('echo before; sleep 4; echo wrong', standby=350).result()
        self.assertEqual((rc, out), (124, b'before\n'))
        self.assertIn(b'timed out', err)

    def test_standby_one_shot(self):
        self.env['PROBE'] = '传入值'
        worker = dict(self.env, PROBE='stale', OLD='stale')
        script = 'read x; echo "$?:$PROBE:${OLD-unset}"; echo err >&2; exit 7'
        self.assertEqual(self.start(script, standby=0, env=worker).result(),
                         (7, '1:传入值:unset\n'.encode(), b'err\n'))


def hidden():
    info = subprocess.STARTUPINFO()
    info.dwFlags |= subprocess.STARTF_USESHOWWINDOW
    info.wShowWindow = subprocess.SW_HIDE
    return info


if __name__ == '__main__':
    FLASH = str(Path(sys.argv.pop(1)).resolve(strict=True))
    unittest.main()
