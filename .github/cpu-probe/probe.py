"""Run a command and report its CPU use: the whole process and each thread, sampled every 2 s.

    python probe.py <label> <command> [args...]

Prints one `sample` line per interval (process CPU as % of one core, busiest threads with their
names where the OS gives them) and a `summary` line at the end: wall time, CPU seconds and the
average share of one core, plus each thread's average over the run. Needs `psutil`.
"""

import subprocess
import sys
import time

import psutil

INTERVAL = 2.0
MIN_PERCENT = 3.0


def thread_names(pid):
    """Thread id -> name, where the platform exposes names."""
    names = {}
    if sys.platform.startswith("linux"):
        import os

        for tid in os.listdir(f"/proc/{pid}/task"):
            try:
                with open(f"/proc/{pid}/task/{tid}/comm") as f:
                    names[int(tid)] = f.read().strip()
            except OSError:
                pass
    elif sys.platform == "win32":
        import ctypes
        from ctypes import wintypes

        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.OpenThread.restype = wintypes.HANDLE
        k32.OpenThread.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
        k32.GetThreadDescription.argtypes = [wintypes.HANDLE, ctypes.POINTER(ctypes.c_wchar_p)]
        k32.GetThreadDescription.restype = ctypes.c_long
        k32.LocalFree.argtypes = [ctypes.c_void_p]
        k32.CloseHandle.argtypes = [wintypes.HANDLE]
        for t in psutil.Process(pid).threads():
            h = k32.OpenThread(0x0800, False, t.id)  # THREAD_QUERY_LIMITED_INFORMATION
            if not h:
                continue
            desc = ctypes.c_wchar_p()
            if k32.GetThreadDescription(h, ctypes.byref(desc)) >= 0 and desc.value:
                names[t.id] = desc.value
                k32.LocalFree(ctypes.cast(desc, ctypes.c_void_p))
            k32.CloseHandle(h)
    return names


def main():
    label, cmd = sys.argv[1], sys.argv[2:]
    child = subprocess.Popen(cmd)
    proc = psutil.Process(child.pid)
    start = time.monotonic()
    names = {}
    first = {}  # thread id -> cpu seconds when first seen
    last = {}  # thread id -> cpu seconds at the latest sample
    prev_threads = {}
    prev_total = 0.0
    prev_t = start
    total = 0.0
    while child.poll() is None:
        time.sleep(INTERVAL)
        try:
            times = proc.cpu_times()
        except (psutil.NoSuchProcess, OSError):
            break
        try:
            # macOS refuses another process's thread list without root: process totals only there.
            threads = {t.id: t.user_time + t.system_time for t in proc.threads()}
            names.update(thread_names(child.pid))
        except (psutil.NoSuchProcess, psutil.AccessDenied, OSError):
            threads = {}
        now = time.monotonic()
        total = times.user + times.system
        dt = now - prev_t
        rows = []
        for tid, cpu in threads.items():
            first.setdefault(tid, 0.0)
            last[tid] = cpu
            pct = (cpu - prev_threads.get(tid, 0.0)) / dt * 100
            if pct >= MIN_PERCENT:
                rows.append((pct, names.get(tid, f"tid{tid}")))
        rows.sort(reverse=True)
        listed = " ".join(f"{n.replace(' ', '_')}={p:.0f}%" for p, n in rows[:12])
        print(f"[{label}] sample t={now - start:6.1f}s cpu={(total - prev_total) / dt * 100:5.0f}% {listed}", flush=True)
        prev_threads, prev_total, prev_t = threads, total, now
    child.wait()
    wall = time.monotonic() - start
    per_thread = sorted(((last[t] - first[t]) / wall * 100, names.get(t, f"tid{t}")) for t in last)[::-1]
    listed = " ".join(f"{n.replace(' ', '_')}={p:.1f}%" for p, n in per_thread if p >= 0.5)
    print(
        f"[{label}] summary wall={wall:.1f}s cpu={total:.1f}s avg={total / wall * 100:.1f}% of a core; "
        f"threads: {listed}; exit={child.returncode}",
        flush=True,
    )
    sys.exit(child.returncode)


if __name__ == "__main__":
    main()
