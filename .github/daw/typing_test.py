"""Types into the plugin's editor inside REAPER on Windows, with real mouse and key input (issue #15).

typing_test.py --reaper <executable> --package <OS zip> --work <folder> --format VST3|CLAP
               released=<folder with the plugin files> new=<folder ...>

typing.lua runs in REAPER and reports the transport and the plugin's Output level. "released" shows that
the test sees the fault; only a failure of "new" fails the run. Only numbers and window classes are printed.
"""
import argparse
import base64
import binascii
import ctypes
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import time
from ctypes import wintypes as w

from daw_test import names, write_settings

HERE = pathlib.Path(__file__).resolve().parent
user = ctypes.WinDLL("user32", use_last_error=True)
user.SetProcessDpiAwarenessContext.argtypes = [ctypes.c_void_p]
user.SetProcessDpiAwarenessContext(ctypes.c_void_p(-4))
ENUM = ctypes.WINFUNCTYPE(w.BOOL, w.HWND, w.LPARAM)

# Places on the editor's 1280 x 960 canvas.
OUT = {"released": (1068, 30), "new": (1124, 30)}
FILTER_TAB, TVF, CUTOFF = (421, 925), (55, 238), (140, 352)
VK = {" ": 0x20, "-": 0xBD, ".": 0xBE, "enter": 0x0D, "escape": 0x1B}


class KeyInput(ctypes.Structure):
    _fields_ = [("vk", w.WORD), ("scan", w.WORD), ("flags", w.DWORD), ("time", w.DWORD), ("extra", ctypes.c_size_t)]


class MouseInput(ctypes.Structure):
    _fields_ = [("x", w.LONG), ("y", w.LONG), ("data", w.DWORD), ("flags", w.DWORD), ("time", w.DWORD), ("extra", ctypes.c_size_t)]


class Either(ctypes.Union):
    _fields_ = [("key", KeyInput), ("mouse", MouseInput)]


class Input(ctypes.Structure):
    _fields_ = [("type", w.DWORD), ("u", Either)]


class ThreadInfo(ctypes.Structure):
    _fields_ = [("size", w.DWORD), ("flags", w.DWORD), *((n, w.HWND) for n in ("active", "focus", "capture", "menu", "move", "caret")), ("rect", w.RECT)]


def send(item):
    if user.SendInput(1, ctypes.byref(item), ctypes.sizeof(Input)) != 1:
        raise ctypes.WinError(ctypes.get_last_error())


def press(*keys):
    for key in keys:
        vk = VK.get(key) or ord(key)
        for flags in (0, 2):
            send(Input(1, Either(key=KeyInput(vk, user.MapVirtualKeyW(vk, 0), flags, 0, 0))))
            time.sleep(0.04)
        time.sleep(0.06)


def class_of(hwnd):
    text = ctypes.create_unicode_buffer(200)
    user.GetClassNameW(hwnd, text, 200)
    return re.sub(r"[-_ ]*[0-9a-fA-F]{8}-.*", "", text.value)


def title_of(hwnd):
    text = ctypes.create_unicode_buffer(4000)
    user.SendMessageTimeoutW(hwnd, 0x000D, 4000, text, 2, 500, None)
    return text.value


def windows(enumerate_, *args):
    found = []
    enumerate_(*args, ENUM(lambda hwnd, _: found.append(hwnd) or True), 0)
    return found


def focus():
    info = ThreadInfo(size=ctypes.sizeof(ThreadInfo))
    user.GetGUIThreadInfo(0, ctypes.byref(info))
    return class_of(info.focus) if info.focus else "none"


class Session:
    def __init__(self, version, plugins, args):
        self.version, self.results = version, []
        self.dir = args.work / f"{args.format}-{version}"
        self.dir.mkdir(parents=True)
        name, file = names(args.format, plugins)
        if not file.exists():
            sys.exit(f"{file} is missing")
        if args.startup_script:  # REAPER 5: where its users have the plugin
            shared = pathlib.Path(os.environ["CommonProgramFiles"]) / "VST3" / file.name
            shutil.rmtree(shared, ignore_errors=True)
            shutil.copytree(file, shared) if file.is_dir() else shutil.copy(file, shared)
        args.scan_cache, args.block, args.rate = None, 512, 48000
        write_settings(self.dir / "reaper", args, plugins)
        job = self.dir / "job.lua"
        job.write_text(f"return {{ out = {json.dumps(self.dir.as_posix())}, fx = {json.dumps(name)} }}\n", encoding="utf-8")
        home = self.dir / "home"
        home.mkdir()
        env = os.environ | {"VXT_DAW_JOB": str(job), "VXT_PACKAGE": str(args.package.resolve()), "APPDATA": str(home)}
        script = ["-newinst", "-ignoreerrors", str(HERE / "typing.lua")]
        if args.startup_script:
            (self.dir / "reaper/Scripts").mkdir()
            shutil.copy(HERE / "typing.lua", self.dir / "reaper/Scripts/__startup.lua")
            script = []
        self.process = subprocess.Popen(
            [args.reaper, "-nosplash", "-cfgfile", str(self.dir / "reaper/reaper.ini"), "-new", *script], env=env,
            stderr=open(self.dir / "stderr.txt", "wb"))

    def events(self):
        path = self.dir / "events.txt"
        lines = path.read_text(encoding="utf-8", errors="replace").splitlines(keepends=True) if path.exists() else []
        return [line.rstrip("\n").partition("\t")[::2] for line in lines if line.endswith("\n")]

    def wait(self, event, seconds, count=1):
        stop = time.monotonic() + seconds
        while time.monotonic() < stop:
            events = self.events()
            if [e for e in events if e[0] == "error"]:
                raise RuntimeError(events[-1])
            if len([e for e in events if e[0] == event]) >= count:
                return
            if not events and time.monotonic() > stop - seconds + 120:
                raise RuntimeError("REAPER does not run the script")
            if self.process.poll() is not None:
                raise RuntimeError(f"REAPER ended with {self.process.returncode}")
            self.dialogs()
            time.sleep(0.2)
        raise RuntimeError(f"no {event} in {seconds} s")

    def own(self):
        pid = w.DWORD()
        for hwnd in windows(user.EnumWindows):
            user.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
            if pid.value == self.process.pid and user.IsWindowVisible(hwnd):
                yield hwnd

    def dialogs(self):
        """Close the evaluation reminder, as a user does: with its own button."""
        for hwnd in self.own():
            for button in windows(user.EnumChildWindows, hwnd):
                if "valuating" in title_of(button) and user.IsWindowEnabled(button):
                    user.PostMessageW(button, 0x00F5, 0, 0)

    def ask(self, what):
        count = len([e for e in self.events() if e[0] == "did"])
        part = self.dir / "ask.part"
        part.write_text(what)
        part.rename(self.dir / "ask")
        self.wait("did", 30, count + 1)

    def state(self):
        """The transport and the Output level, as they are after what was pressed has had its effect."""
        time.sleep(1.5)
        playing, _, output = [v for e, v in self.events() if e == "state"][-1].partition("|")
        return playing == "1", float(re.match(r"[-+\d.]+", output)[0])

    def check(self, what, passed, note=""):
        self.results.append((what, bool(passed)))
        print(f"  {'ok  ' if passed else 'FAIL'} {what}{'  [' + note + ']' if note else ''}", flush=True)

    def click(self, at, times=1):
        rect = w.RECT()
        user.GetWindowRect(self.editor, ctypes.byref(rect))
        scale = (rect.right - rect.left) / 1280
        user.SetCursorPos(rect.left + round(at[0] * scale), rect.top + round(at[1] * scale))
        time.sleep(0.4)
        for _ in range(times):
            for flags in (2, 4):
                send(Input(0, Either(mouse=MouseInput(0, 0, 0, flags, 0, 0))))
                time.sleep(0.03)
        time.sleep(0.7)

    def space_plays(self, when):
        self.ask("stop")
        press(" ")
        started = self.state()[0]
        self.check(f"Space starts playback {when}", started, f"focus: {focus()}")
        self.ask("stop")

    def saved_patch(self, name):
        """The edited patch in the plugin's saved state. The plugin reads it a second or more after an edit."""
        time.sleep(8)
        self.ask(name)
        data = b""
        for line in (self.dir / name).read_bytes().splitlines():
            try:
                data += base64.b64decode(line.strip(), validate=True)
            except binascii.Error:
                pass
        found = re.search(rb'"preset":"\\"([A-Za-z0-9+/=]*)\\""', data)
        return base64.b64decode(found[1]) if found else None

    def find_editor(self):
        time.sleep(2)
        self.editor = None
        for window in self.own():
            children = windows(user.EnumChildWindows, window)
            editors = [c for c in children if class_of(c).startswith("Baseview") or "needs OpenGL" in title_of(c)]
            if editors:
                self.editor, self.window = editors[0], window

    def run_without_graphics(self):
        """The editor cannot be drawn: its window says so, twice, and REAPER and the sound go on."""
        self.wait("ready", 800)
        for time_ in ("first", "second"):
            self.find_editor()
            said = [title_of(self.editor)] if self.editor else []
            self.check(f"the window says what is missing, the {time_} time", any("needs OpenGL 3.2" in t for t in said), repr(said))
            self.click((640, 480), 2)
            self.space_plays("with the window open")
            press(" ")
            time.sleep(4)
            self.ask("peak")
            peak = float([v for e, v in self.events() if e == "peak"][-1])
            self.check("the synth sounds with the window open", peak > 0.03, f"peak {peak:.2f}")
            self.ask("stop")
            self.ask("close")
            self.find_editor()
            self.check("the window closes", self.editor is None and self.process.poll() is None)
            self.ask("open")
        self.ask_quit()

    def run(self):
        self.wait("ready", 800)
        self.find_editor()
        user.SetWindowPos(self.window, 0, 0, 0, 0, 0, 1 | 4)
        time.sleep(1)
        rect = w.RECT()
        user.GetWindowRect(self.editor, ctypes.byref(rect))
        print(f"  editor {rect.right - rect.left} x {rect.bottom - rect.top} at {rect.left}, {rect.top}; "
              f"screen {user.GetSystemMetrics(0)} x {user.GetSystemMetrics(1)}")

        self.click((925, 30))  # an empty place, so the window is in front
        self.space_plays("before typing")

        out = OUT[self.version]
        self.click(out, 2)
        press("-", "6", " ")
        playing, _ = self.state()
        self.check("Space in the field does not start playback", not playing, f"focus: {focus()}")
        self.ask("stop")
        press("enter")
        _, level = self.state()
        self.check("a typed level is taken", level == -6.0, f"Output {level}")
        self.space_plays("after Enter")

        before = self.state()[1]
        self.click(out, 2)
        press("3")
        press("escape")
        self.check("Escape leaves the level", self.state()[1] == before)
        self.space_plays("after Escape")

        if self.version == "new":
            self.click(FILTER_TAB)
            self.click(TVF)
            patches = []
            for i, value in enumerate(("37", "90", "37")):
                self.click(CUTOFF, 2)
                press(*value, "enter")
                patches.append(self.saved_patch(f"state{i}"))
            first, second, third = patches
            if None in patches or len(first) != len(second):
                self.check("a typed cutoff is in the patch", False, "no patch in the saved state")
            else:
                changed = [(a, b) for a, b in zip(first, second) if a != b]
                self.check("a typed cutoff changes the patch", changed, f"{len(changed)} bytes: " + ", ".join(f"{a:02x}>{b:02x}" for a, b in changed[:4]))
                self.check("the first cutoff typed again gives the first patch", first == third)

        self.click(out, 2)
        press("3")
        self.ask("close")
        time.sleep(1)
        self.check("REAPER lives when the editor closes with a field open", self.process.poll() is None)
        self.space_plays("after the editor closed")
        self.ask_quit()

    def report(self):
        """What is known about a session that ended early."""
        for line in (self.dir / "stderr.txt").read_text(errors="replace").splitlines()[:12]:
            print("  stderr:", line[:300])
        for file in (self.dir / "reaper").glob("reaper-vstplugins*.ini"):
            print("  plugin list:", file.name, [line[:120] for line in file.read_text(errors="replace").splitlines() if "VXT" in line])
        if self.process.poll() is not None:
            time.sleep(5)
            query = "Get-WinEvent -FilterHashtable @{LogName='Application';ProviderName='Application Error'} -MaxEvents 1 | % { $_.Message }"
            found = subprocess.run(["powershell", "-NoProfile", "-Command", query], capture_output=True, text=True, errors="replace", check=False)
            for line in found.stdout.splitlines():
                if re.search("module|code|offset", line, re.I):
                    print("  crash:", line.strip()[:200])

    def ask_quit(self):
        (self.dir / "ask").write_text("quit")
        self.wait("done", 30)
        time.sleep(2)
        self.check("REAPER lives after the plugin is removed", self.process.poll() is None)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--reaper", required=True)
    parser.add_argument("--package", type=pathlib.Path, required=True)
    parser.add_argument("--work", type=pathlib.Path, required=True)
    parser.add_argument("--format", required=True)
    parser.add_argument("--no-graphics", action="store_true", help="this machine has no OpenGL driver")
    parser.add_argument("--startup-script", action="store_true", help="for REAPER 5, which takes no script on its command line")
    parser.add_argument("versions", nargs="+")
    args = parser.parse_args()
    failed = False
    for version, _, folder in (v.partition("=") for v in args.versions):
        print(f"{version}:", flush=True)
        session = Session(version, pathlib.Path(folder).resolve(), args)
        try:
            session.run_without_graphics() if args.no_graphics else session.run()
        except Exception as error:  # pylint: disable=broad-except
            session.check("the session ran to its end", False, str(error))
            print("  windows:", [(class_of(h), title_of(h)[:60], [title_of(c) for c in windows(user.EnumChildWindows, h)][:6]) for h in session.own()], [e for e in session.events() if e[0] != "state"][-5:])
            session.report()
        finally:
            session.process.kill()
            session.process.wait()
        failed |= version == "new" and not all(passed for _, passed in session.results)
    sys.exit(failed)


main()
