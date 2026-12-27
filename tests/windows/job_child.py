"""Short-lived, private children for job_control.py. All paths are per-test."""
import ctypes
import json
import msvcrt
import os
from pathlib import Path
import subprocess
import sys
import time


def wait_for(name, seconds=8):
    end = time.monotonic() + seconds
    while not Path(name).exists():
        if time.monotonic() >= end:
            raise TimeoutError(name)
        time.sleep(0.005)


def emit(fd, data):
    msvcrt.setmode(fd, os.O_BINARY)
    while data:
        data = data[os.write(fd, data):]


class JobPids(ctypes.Structure):
    _fields_ = [('assigned', ctypes.c_ulong), ('count', ctypes.c_ulong),
                ('pids', ctypes.c_size_t * 8)]


def job_pids(job=None):
    # JobObjectBasicProcessIdList. NULL selects the caller's innermost Job.
    info = JobPids()
    if not ctypes.windll.kernel32.QueryInformationJobObject(
            ctypes.c_void_p(job), 3, ctypes.byref(info), ctypes.sizeof(info), None):
        raise ctypes.WinError()
    return info.pids[:info.count]


def root(streams):
    # Keep both PIDs alive until the observer has opened real process handles.
    leaf = None
    if streams != 'none':
        leaf = subprocess.Popen(
            [sys.executable, '-I', '-S', __file__, 'leaf', streams],
            stdin=subprocess.DEVNULL,
            stdout=None if 'out' in streams else subprocess.DEVNULL,
            stderr=None if 'err' in streams else subprocess.DEVNULL,
        )
        wait_for('leaf.ready')
    emit(1, b'root-out\n')
    emit(2, b'root-err\n')
    Path('pids.tmp').write_text(json.dumps([os.getpid(), leaf.pid if leaf else None]))
    Path('pids.tmp').replace('pids')
    wait_for('release')
    return 23


def main(action, *args):
    if action == 'root':
        return root(*args)
    if action == 'leaf':
        # Prove the selected writer(s) work, then keep them open without writing.
        for fd, stream in [(1, 'out'), (2, 'err')]:
            if stream in args[0]:
                emit(fd, b'leaf-' + stream.encode() + b'\n')
        Path('leaf.ready').touch()
        wait_for('release')
        time.sleep(1.5)  # bounded natural EOF on an unfixed shell
    elif action == 'large':
        for fd in [1, 2]:
            emit(fd, bytes(range(256)) * 2048 + bytes([fd]))
        return 17
    elif action == 'peer':
        Path('peer.ready').write_text(str(os.getpid()))
        wait_for('peer.release')
        emit(1, b'peer\n')
        return 13
    elif action == 'fast':
        wait_for('peer.ready')
        emit(1, args[0].encode())
    elif action == 'producer':
        wait_for('consumer.ready')
        emit(1, b'out\n')
        emit(2, b'err\n')
    elif action == 'consumer':
        Path('consumer.ready').touch()
        emit(1, sys.stdin.buffer.read() + b'peer\n')
        return 13
    elif action == 'mark':
        Path(args[0]).touch()
    elif action == 'membership':
        first = job_pids()
        Path('sampled').touch()
        wait_for('resumed')
        time.sleep(0.2)
        Path('membership').write_text(json.dumps([os.getpid(), first, job_pids()]))
    elif action == 'event':
        # A recycled handle number is not proof of inheritance. The controller
        # checks whether its own private kernel event actually changed state.
        ctypes.windll.kernel32.SetEvent(ctypes.c_void_p(int(args[0])))
        emit(1, b'probed\n')
    elif action == 'echo':
        emit(1, b'out\n')
        emit(2, b'err\n')
    elif action == 'argv':
        emit(1, json.dumps([args, os.getcwd(), os.getenv('PROBE')]).encode())
    elif action == 'console':
        mode = ctypes.c_ulong()
        for fd in (0, 1, 2):
            h = ctypes.c_void_p(msvcrt.get_osfhandle(fd))
            if not ctypes.windll.kernel32.GetConsoleMode(h, ctypes.byref(mode)):
                return 10 + fd
        Path('console.ok').touch()
    elif action == 'ctrl':
        # The test shell owns a NEW console. Never broadcast on a shared one.
        pids = (ctypes.c_ulong * 3)()
        k = ctypes.windll.kernel32
        count = k.GetConsoleProcessList(pids, len(pids))
        if count != 2 or set(pids[:count]) != {os.getpid(), os.getppid()}:
            raise RuntimeError('not an isolated two-process console')
        emit(1, b'before\n')
        if not k.GenerateConsoleCtrlEvent(int(args[0]), 0):
            raise ctypes.WinError()
        time.sleep(3)
    else:
        raise ValueError(action)
    return 0


if __name__ == '__main__':
    sys.exit(main(*sys.argv[1:]))
