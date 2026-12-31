"""Runs the plugin inside REAPER, measures it and checks what comes out of it.

daw_test.py --reaper <executable> --package <OS zip> --work <folder> --format VST3|CLAP|AU
            --block 128 --rate 48000 base=<folder with the plugin files> new=<folder ...>

Each version gets a REAPER settings folder and a home folder of its own, so neither the user's REAPER
nor their plugin settings are read or changed. session.lua drives REAPER. The checks fail the run when
"new" fails one that "base" passes, or fails one that has no counterpart. Only numbers are printed:
the recordings, projects and boot snapshots stay in the work folder.
"""
import argparse
import ctypes
import json
import os
import pathlib
import shutil
import subprocess
import sys
import threading
import time
import wave

import numpy as np
import psutil

HERE = pathlib.Path(__file__).resolve().parent
SLOT = 5
PATCHES = [0, 7, 19, 40, 77, 101]
# What two recordings of one sound may differ by, on average over the bands, in dB.
SPECTRUM_MARGIN = 3.0
TIMING_MARGIN_MS = 5.0
# How much more CPU the new version may take, in percent of a core: shared CI machines vary that much.
CPU_FACTOR, CPU_MARGIN = 1.3, 8.0


# A shared CI machine can stall long enough for a dropout in either version. These are reported, and the
# length of the gaps is compared, but one gap does not fail the run.
GAP_MARGIN_MS = 30.0
LUCK = {"no gaps in held chords", "a repeated note is heard at the same time", "editor open: no gaps", "four instances: all sound, no gaps"}


def names(kind, version_dir):
    if kind == "VST3":
        return "VST3i:VXT Emulator (Zerosize Audio)", version_dir / "VXT Emulator.vst3"
    if kind == "CLAP":
        return "CLAPi:VXT Emulator (Zerosize Audio)", version_dir / "VXT Emulator.clap"
    return "AUi:Zerosize Audio: VXT Emulator", version_dir / "VXT Emulator.component"


def write_settings(folder, args, plugins):
    folder.mkdir(parents=True)
    if args.scan_cache:  # saves scanning the plugins that are installed on a user's machine again
        for file in args.scan_cache.glob("reaper-*.ini"):
            shutil.copy(file, folder)
    vst = plugins if args.format == "VST3" else ""
    clap = plugins if args.format == "CLAP" else ""
    lines = [
        "[audioconfig]", "mode=4", f"dummy_blocksize={args.block}", f"dummy_srate={args.rate}",
        "[REAPER]",
        "linux_audio_mode=2", f"linux_audio_bsize={args.block}", f"linux_audio_srate={args.rate}",
        "coreaudioindevnew=<none>", "coreaudiooutdevnew=<none>",
        f"coreaudiobs={args.block}", "coreaudiobsuse=1", f"coreaudiosrate={args.rate}", "coreaudiosrateuse=1",
        f"dummy_blocksize={args.block}", f"dummy_srate={args.rate}",
        *(f"{key}={vst}" for key in ("vstpath", "vstpath64", "vstpath_arm64")),
        *(f"clap_path_{key}={clap}" for key in ("macos-aarch64", "macos-x86_64", "win64", "linux-x86_64")),
        "verchk=0", "errnowarn=0", "saveundostatesproj=0", "autosaveint=0", "autosavemode=0", "newprojdo=0",
        "audiocloseinactive=0", "audioclosestop=0", "defsplash=0", "tooltips=0", "showlastundo=0",
    ]
    (folder / "reaper.ini").write_text("\n".join(lines) + "\n", encoding="utf-8")


def install_audio_unit(component, folder=pathlib.Path("~/Library/Audio/Plug-Ins/Components").expanduser()):
    """macOS finds Audio Units only in its own folders. A copy that this script did not put there stays."""
    target, mark = folder / component.name, folder / ".daw-test"
    if target.exists():
        if not mark.exists():
            sys.exit(f"{target} is already installed; use --installed-au to test that copy")
        shutil.rmtree(target)
    folder.mkdir(parents=True, exist_ok=True)
    mark.touch()
    subprocess.run(["cp", "-R", component, target], check=True)
    subprocess.run(["killall", "-9", "AudioComponentRegistrar"], check=False, stderr=subprocess.DEVNULL)
    subprocess.run(["auval", "-v", "aumu", "Vsxt", "VXTe"], check=True, stdout=subprocess.DEVNULL, timeout=600)


def instructions(pid):
    """The instructions a process has executed so far, on macOS (0 elsewhere, and on a virtual machine that
    does not count them). Unlike CPU time they do not depend on the clock speed or the kind of core."""
    if sys.platform != "darwin":
        return 0
    usage = (ctypes.c_uint64 * 64)()  # rusage_info_v4: a 16-byte id, then 64-bit counters
    if ctypes.CDLL("/usr/lib/libproc.dylib").proc_pid_rusage(pid, 4, usage) != 0:
        return 0
    return usage[2 + 29]


class Session:
    """One REAPER run: its events with their arrival times, and its CPU time over the run."""

    def __init__(self, version, plugins, args):
        self.version, self.events, self.cpu = version, [], []
        self.dir = args.work / f"{args.format}-{version}"
        if args.again:
            self.plugin = plugins / "-"
            self.events = [(0.0, *line.partition("\t")[::2]) for line in (self.dir / "events.txt").read_text(encoding="utf-8").splitlines()]
            self.cpu = []
            self.onsets, self.load, self.steady = {}, {}, False
            self.peak_memory, self.exit, self.finished = 0, 0, bool(self.of("done"))
            return
        self.dir.mkdir(parents=True)
        self.name, self.plugin = names(args.format, plugins)
        if args.format != "AU" and not self.plugin.exists():
            sys.exit(f"{self.plugin} is missing")
        if args.format == "AU" and not args.installed_au:
            install_audio_unit(self.plugin)
        settings = self.dir / "reaper"
        write_settings(settings, args, plugins)
        job = self.dir / "job.lua"
        job.write_text(
            f"return {{ out = {json.dumps(self.dir.as_posix())}, fx = {json.dumps(self.name)}, rate = {args.rate}, "
            f"editor = {str(not args.no_editor).lower()}, speed_only = {str(args.pairs > 0).lower()}, patches = {{ {', '.join(map(str, PATCHES * 2))} }} }}\n",
            encoding="utf-8")
        home = self.dir / "home"
        for sub in ("Library/Application Support", "AppData/Roaming", ".local/share"):
            (home / sub).mkdir(parents=True)
        env = os.environ | {
            "VXT_DAW_JOB": str(job), "VXT_PACKAGE": str(args.package.resolve()),
            "APPDATA": str(home / "AppData/Roaming"), "XDG_DATA_HOME": str(home / ".local/share"),
        }
        if sys.platform == "darwin":
            env["HOME"] = str(home)
        self.run([args.reaper, "-newinst", "-nosplash", "-noactivate", "-ignoreerrors",
                  "-cfgfile", str(settings / "reaper.ini"), "-new", str(HERE / "session.lua")], env, args.timeout)

    def run(self, command, env, limit):
        with (self.dir / "reaper.log").open("wb") as log:
            process = subprocess.Popen(command, env=env, stdout=log, stderr=log)
        watched, path, read = psutil.Process(process.pid), self.dir / "events.txt", 0
        start = time.monotonic()
        self.peak_memory = 0
        while process.poll() is None:
            now = time.monotonic() - start
            try:
                used = watched.cpu_times()
                self.cpu.append((now, used.user + used.system, instructions(process.pid)))
                self.peak_memory = max(self.peak_memory, watched.memory_info().rss)
            except psutil.Error:
                pass
            if path.exists():
                lines = path.read_text(encoding="utf-8", errors="replace").splitlines(keepends=True)
                for line in (l for l in lines[read:] if l.endswith("\n")):
                    read += 1
                    event, _, value = line.rstrip("\n").partition("\t")
                    self.events.append((now, event, value))
                    print(f"  [{self.version} {now:6.1f}s] {event} {value.replace(str(self.dir.as_posix()), '')}", flush=True)
            # Only the first start of the synth is long; after any other event the next one comes soon.
            patience = limit if self.events and self.events[-1][2].startswith("insert_seconds") else 150
            silent = now - (self.events[-1][0] if self.events else 0)
            if self.of("error") or now > limit or silent > patience:
                self.hung = not self.of("error")
                if sys.platform == "darwin" and not self.of("error"):  # where it hangs
                    stack = subprocess.run(["sample", str(process.pid), "1"], capture_output=True, text=True, check=False).stdout
                    print("\n".join(line[:200] for line in stack.partition("Call graph:")[2].splitlines()[:45]))
                process.kill()
                break
            time.sleep(0.05)
        self.onsets, self.load, self.steady = {}, {}, False
        self.exit = process.wait()
        self.finished = bool(self.of("done")) and self.exit == 0
        if not self.finished:
            print("  what REAPER printed last:")
            for line in (self.dir / "reaper.log").read_text(errors="replace").splitlines()[-25:]:
                print("   ", line[:300])

    def of(self, event):
        return [value for _, name, value in self.events if name == event]

    def measures(self):
        return {k: float(v) for k, v in (m.split("|") for m in self.of("measure"))}

    def cpu_percent(self, phase, column=1, scale=100):
        """The CPU used in a phase, in percent of one core; or with `column` 2 its instructions per second."""
        at = {(name, value): t for t, name, value in self.events if name in ("begin", "end")}
        if not self.cpu or ("begin", phase) not in at or ("end", phase) not in at:
            return None
        samples = np.array(self.cpu, dtype=float)
        times, used = samples[:, 0], samples[:, column]
        start, stop = at["begin", phase], at["end", phase]
        return float(np.interp(stop, times, used) - np.interp(start, times, used)) / (stop - start) * scale

    def audio(self, name):
        """The recordings of one step: {track: (project time of the first frame, rate, frames)}."""
        found = {}
        for entry in self.of("audio"):
            step, track, position, file = entry.split("|", 3)
            if step == name and pathlib.Path(file).exists():
                found[int(track)] = (float(position), *read_wav(file))
        return found


def read_wav(path):
    with wave.open(str(path)) as f:
        width, channels, rate = f.getsampwidth(), f.getnchannels(), f.getframerate()
        raw = np.frombuffer(f.readframes(f.getnframes()), dtype=np.uint8)
    if width != 3:
        raise ValueError(f"{8 * width}-bit recording, expected 24")
    raw = raw[: len(raw) // (3 * channels) * 3 * channels].reshape(-1, 3).astype(np.int32)
    values = (raw[:, 0] << 8 | raw[:, 1] << 16 | raw[:, 2] << 24) >> 8
    return rate, (values / 2.0**23).reshape(-1, channels)


def cut(audio, start, stop):
    position, rate, frames = audio
    return frames[max(0, round((start - position) * rate)): max(0, round((stop - position) * rate))]


def level_db(frames):
    return 10 * np.log10(np.mean(frames**2) + 1e-20) if len(frames) else -200.0


def onset_ms(audio, at):
    """When a note that is written at `at` is heard, in ms after it: the level's rise over what was there.
    None for a sound that swells: where it starts is then a matter of taste, and changes from note to note."""
    _, rate, _ = audio
    step = rate // 1000
    window = np.abs(cut(audio, at - 0.1, at + 0.5)).max(axis=1)
    envelope = window[: len(window) // step * step].reshape(-1, step).max(axis=1)
    if len(envelope) < 550:
        return None
    before, peak = envelope[:80].max(), envelope[100:].max()
    if peak < 4 * before + 1e-4:
        return None
    first, risen = (int(np.argmax(envelope > before * over + part * (peak - before))) for over, part in ((1.3, 0.05), (1.0, 0.2)))
    return float(risen) - 100 if risen - first <= 4 else None


def gaps(audio, start, stop):
    """Stretches of digital silence of 0.2 ms or more: what a dropout leaves. The emulated synth is never
    that quiet, since its converters' noise stays at about -76 dB between notes too."""
    _, rate, _ = audio
    part = cut(audio, start, stop)
    if len(part) == 0:
        return 0, 0.0
    quiet = np.concatenate([[False], np.abs(part).max(axis=1) < 2**-22, [False]])
    edges = np.flatnonzero(quiet[1:] != quiet[:-1]).reshape(-1, 2)
    runs = edges[:, 1] - edges[:, 0]
    runs = runs[runs >= rate // 5000]
    return len(runs), float(runs.sum() / rate * 1000)


def spectrum(frames, rate):
    """The level per third of an octave, in dB."""
    if len(frames) < 4096:
        return None
    size = 4096
    blocks = [frames[i: i + size].mean(axis=1) * np.hanning(size) for i in range(0, len(frames) - size + 1, size // 2)]
    power = np.mean([np.abs(np.fft.rfft(b)) ** 2 for b in blocks], axis=0)
    frequency = np.fft.rfftfreq(size, 1 / rate)
    edges = 60 * 2 ** (np.arange(26) / 3)
    return np.array([10 * np.log10(power[(frequency >= a) & (frequency < b)].sum() + 1e-12) for a, b in zip(edges, edges[1:])])


def distance(a, b):
    """The mean difference of two spectra in dB, over the bands within 50 dB of the loudest."""
    if a is None or b is None:
        return None
    used = np.maximum(a, b) > max(a.max(), b.max()) - 50
    return float(np.abs(a - b)[used].mean())


def chord(audio, slot):
    return spectrum(cut(audio, slot * SLOT + 3.1, slot * SLOT + 4.4), audio[1])


def closest(mine, others):
    """The smallest distance between any two recordings of one patch. Many patches move at random, so two
    passes differ; a real change of the sound shows in every pair."""
    pairs = [distance(a, b) for a in mine for b in others]
    return min((d for d in pairs if d is not None), default=99.0)


def total_gaps(session, name, slots):
    count, ms = 0, 0.0
    for audio in session.audio(name).values():
        for slot in range(slots):
            n, t = gaps(audio, slot * SLOT + 3.2, slot * SLOT + 4.4)
            count, ms = count + n, ms + t
    return count, ms


def hung(session):
    return getattr(session, "hung", False)


# The version under test must pass these, also where the released one fails them.
MUST = {f"{export}: no gaps" for export in ("export at full speed", "export while the project loads")}


class Report:
    def __init__(self):
        self.rows, self.checks = [], []

    def value(self, name, text):
        self.rows.append((name, text))

    def check(self, name, passed, text):
        self.checks.append((name, bool(passed), text))


def analyse(session, args):
    """The checks one version must pass by itself, and its measurements."""
    report, slots = Report(), len(PATCHES) * 2
    measures = session.measures()
    ending = "yes" if session.finished else f"exit {session.exit}, {'; '.join(session.of('error')) or ('hangs' if hung(session) else 'crashed')} at: {(session.of('step') or ['start'])[-1]}"
    if not args.no_editor:  # the last step, and the only one that needs a graphics driver
        report.check("every step up to the editor works", "editor" in session.of("step"), "yes" if "editor" in session.of("step") else ending)
        ending = ending if session.audio("editor") or session.finished else f"no: {ending}"
    report.check("the editor opens, REAPER exits normally", session.finished, ending)
    if args.format == "VST3":  # REAPER tells the file of a VST only
        inside = [session.plugin.parent.as_posix() in f.replace("\\", "/") for f in session.of("fx_file")]
        report.check("REAPER loaded the build under test", inside and all(inside), f"{sum(inside)}/{len(inside)}")

    play = session.audio("play").get(0)
    if play:
        levels = [level_db(cut(play, s * SLOT + 3.1, s * SLOT + 4.4)) for s in range(slots)]
        report.check("every patch sounds", min(levels) > -55, f"quietest {min(levels):.0f} dB")
        n, ms = total_gaps(session, "play", slots)
        report.check("no gaps in held chords", n == 0, f"{n} ({ms:.0f} ms)")
        n, ms = gaps(play, 0.2, slots * SLOT - 0.2)
        session.gap_ms = ms
        report.value("gaps in all, patch changes included", f"{n} ({ms:.0f} ms)")
        times = [[onset_ms(play, s * SLOT + at) for at in (1, 2)] for s in range(slots)]
        session.onsets = {(s, k): t for s, pair in enumerate(times) for k, t in enumerate(pair) if t is not None}
        half = len(PATCHES)
        spread = [abs(t - session.onsets[s + half, k]) for (s, k), t in session.onsets.items() if (s + half, k) in session.onsets]
        if spread:
            dropped = " after a dropout" if n and max(spread) > TIMING_MARGIN_MS else ""
            session.steady = max(spread) <= TIMING_MARGIN_MS
            report.check("a repeated note is heard at the same time", session.steady, f"within {max(spread):.0f} ms{dropped}, {len(spread)} notes")
        if spread:
            report.value("note heard after its written time (median)", f"{np.median(list(session.onsets.values())):.0f} ms")
        session.chords = [chord(play, s) for s in range(slots)]
        session.exports = {}
        apart = [distance(a, b) or 0 for i, a in enumerate(session.chords[:half]) for b in session.chords[:i]]
        report.check("patch changes over MIDI arrive", np.median(apart) > 4, f"patches {np.median(apart):.0f} dB apart")
        for name, limit in (("render_realtime", "export at real-time speed"), ("render_fast", "export at full speed"), ("render_at_once", "export while the project loads")):
            made = session.audio(name).get(0)
            if not made:
                report.check(f"{limit}: no gaps", False, "no file")
                continue
            n, ms = total_gaps(session, name, half)
            session.exports[limit] = [chord(made, s) for s in range(half)]
            each = [closest([c], session.chords[s::half]) for s, c in enumerate(session.exports[limit])]
            worst = max(each)
            report.value(f"{limit}: dB apart, patch by patch", ", ".join(f"{d:.1f}" for d in each))
            report.check(f"{limit}: no gaps", n == 0, f"{n} ({ms:.0f} ms)")
            report.check(f"{limit}: same sound", worst <= SPECTRUM_MARGIN, f"{worst:.1f} dB apart")
            if name == "render_realtime":
                continue
            late = [onset_ms(made, s * SLOT + at) for s in range(half) for at in (1, 2)]
            heard = [t for t in late if t is not None]
            spread = max(heard) - min(heard) if heard else 0
            report.value(f"{limit}: notes", f"{len(heard)}/{len(late)} heard, {np.median(heard) if heard else 0:.0f} ms after their written time, spread {spread:.0f} ms")
    else:
        report.check("every patch sounds", False, "no recording")

    before, after = session.audio("before_save").get(0), session.audio("after_reopen").get(0)
    if before and after:
        apart = distance(*(spectrum(cut(a, 501.1, 502.9), a[1]) for a in (before, after)))
        report.check("a reopened project sounds the same", apart is not None and apart <= SPECTRUM_MARGIN, f"{apart:.1f} dB apart")
    else:
        report.check("a reopened project sounds the same", False, "no recording")

    four = session.audio("four")
    if four:
        n, ms = total_gaps(session, "four", 4)
        quiet = min(level_db(cut(a, 3.1, 4.4)) for a in four.values())
        report.check("four instances: all sound, no gaps", len(four) == 4 and n == 0 and quiet > -55, f"{len(four)} sound, {n} gaps ({ms:.0f} ms)")
    if not args.no_editor and session.audio("editor"):
        n, ms = total_gaps(session, "editor", 4)
        report.check("editor open: no gaps", n == 0, f"{n} ({ms:.0f} ms)")

    base = session.cpu_percent("without_plugin")
    session.load = {}
    for phase, text in (("idle", "CPU, idle"), ("play", "CPU, playing"), ("editor", "CPU, playing with the editor open"), ("four", "CPU, four instances playing")):
        used = session.cpu_percent(phase)
        if used is not None:
            session.load[text] = used - (base or 0)
            work = (session.cpu_percent(phase, 2, 1e-9) or 0) - (session.cpu_percent("without_plugin", 2, 1e-9) or 0)
            report.value(text, f"{session.load[text]:.0f}%" + (f" ({work:.2f} billion instructions/s)" if work > 0 else ""))
    for key, text in (("insert_seconds", "insert the plugin"), ("first_sound_seconds", "first ever start to first sound"), ("reopen_seconds", "reopened project to first sound")):
        if key in measures:
            report.value(text, f"{measures[key]:.1f} s")
    if "render_fast_speed" in measures:
        report.value("export at full speed", f"{measures['render_fast_speed']:.1f}x real time")
    report.value("peak memory of REAPER", f"{session.peak_memory / 2**20:.0f} MB")
    return report


def compare(base, new):
    """The checks of one version against the other: (name, passed, text)."""
    if not (hasattr(base, "chords") and hasattr(new, "chords")):
        return [("same sound as the released version", False, "a recording is missing")]
    half = len(PATCHES)
    worst = max(closest(new.chords[s::half], base.chords[s::half]) for s in range(half))
    # Where an export differs from the live recording, this tells which of the two is the odd one.
    print(f"\n{new.dir.parent.name}: dB apart, patch by patch")
    live = [base.chords[s::half] for s in range(half)]
    rows = {"new live, its two passes": [closest([new.chords[s]], [new.chords[s + half]]) for s in range(half)],
            "base live, its two passes": [closest([base.chords[s]], [base.chords[s + half]]) for s in range(half)],
            "new live and base live": [closest(new.chords[s::half], live[s]) for s in range(half)]}
    for name, made in new.exports.items():
        rows[f"new {name} and base live"] = [closest([c], live[s]) for s, c in enumerate(made)]
        others = [m for other, m in new.exports.items() if other != name]
        rows[f"new {name} and the other exports"] = [closest([c], [m[s] for m in others]) for s, c in enumerate(made)]
    for name, each in rows.items():
        print(f"  {name}: {', '.join(f'{d:.1f}' for d in each)}")
    late = [abs(t - base.onsets[k]) for k, t in new.onsets.items() if k in base.onsets]
    # A dropout makes the plugin add delay for the rest of the session: then the two do not compare.
    timing = [] if not (late and base.steady and new.steady) else [
        ("notes come at the same time as in the released version", max(late) <= TIMING_MARGIN_MS, f"within {max(late):.0f} ms, {len(late)} notes")]
    return [
        ("same sound as the released version", worst <= SPECTRUM_MARGIN, f"at most {worst:.1f} dB apart"),
        *timing,
    ]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--reaper", required=True)
    parser.add_argument("--package", type=pathlib.Path, required=True)
    parser.add_argument("--work", type=pathlib.Path, required=True)
    parser.add_argument("--format", choices=["VST3", "CLAP", "AU"], default="VST3")
    parser.add_argument("--block", type=int, default=128)
    parser.add_argument("--rate", type=int, default=48000)
    parser.add_argument("--timeout", type=int, default=900)
    parser.add_argument("--scan-cache", type=pathlib.Path)
    parser.add_argument("--installed-au", action="store_true")
    parser.add_argument("--no-editor", action="store_true")
    parser.add_argument("--pairs", type=int, default=0, help="only compare gaps and CPU, in this many short sessions per version")
    parser.add_argument("--again", action="store_true", help="only analyse the recordings that are in the work folder")
    parser.add_argument("versions", nargs="+", help="base=<folder> new=<folder>")
    args = parser.parse_args()
    args.work = args.work.resolve()

    if args.pairs:
        sys.exit(0 if speed(args) else 1)
    failed = run_all(args, 1)
    if failed and not args.again:
        print("Once more: what fails by chance does not fail twice.\n", flush=True)
        failed = [name for name in run_all(args, 2) if name in failed]
    print(f"Failed: {', '.join(failed) if failed else 'nothing'}")
    sys.exit(1 if failed else 0)


def speed(args):
    """Gaps and CPU while playing. One session says little, since both change from run to run, and more so on
    a shared machine: so several per version, taking turns at going first, and the medians decide."""
    folders = dict(entry.split("=", 1) for entry in args.versions)
    results, complete = {v: [] for v in folders}, True
    for i in range(args.pairs):
        for version in list(folders)[:: -1 if i % 2 else 1]:
            session = Session(f"{version}{i + 1}", pathlib.Path(folders[version]).resolve(), args)
            analyse(session, args)
            if not hasattr(session, "gap_ms") or "CPU, playing" not in session.load:
                complete = False
                continue
            results[version].append({"gaps (ms)": session.gap_ms, **{f"{k} (%)": v for k, v in session.load.items()},
                                     "first sound (s)": session.measures()["first_sound_seconds"]})
    lines = [f"### Speed: {args.format}, {args.block} frames, {args.rate} Hz, {args.pairs} sessions each, taking turns", "",
             "| | " + " | ".join(f"{v}: each | {v}: median" for v in folders) + " |", "|---|" + "---|---|" * len(folders)]
    passed, medians = complete, {}
    for name in next((r[0] for r in results.values() if r), {}):
        cells = []
        for v, rows in results.items():
            each = [row[name] for row in rows]
            medians[v, name] = float(np.median(each)) if each else float("nan")
            cells.append(f"{', '.join(f'{x:.0f}' for x in each)} | **{medians[v, name]:.0f}**")
        lines.append(f"| {name} | " + " | ".join(cells) + " |")
    lines.append("")
    if complete and {"base", "new"} <= folders.keys():
        for name in results["base"][0]:
            old, new = medians["base", name], medians["new", name]
            limit = old + GAP_MARGIN_MS if name.startswith("gaps") else CPU_FACTOR * old + CPU_MARGIN
            passed &= new <= limit
            lines.append(f"- {'ok' if new <= limit else '**FAILED**'}: {name}: {old:.0f} -> {new:.0f}, limit {limit:.0f}")
    if not complete:
        lines.append("- **FAILED**: a session did not finish")
    text = "\n".join(lines) + "\n"
    print("\n" + text)
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a", encoding="utf-8") as f:
            f.write(text + "\n")
    return passed


def run_all(args, attempt):
    """One session with each version; returns the checks that the new one fails and the released one does not."""
    if attempt > 1:
        args.work = args.work / f"attempt{attempt}"
    sessions, reports = {}, {}
    for entry in args.versions:
        version, _, folder = entry.partition("=")
        print(f"{version}: {args.format}, {args.block} frames at {args.rate} Hz", flush=True)
        sessions[version] = Session(version, pathlib.Path(folder).resolve(), args)
        reports[version] = analyse(sessions[version], args)

    versions = list(sessions)
    lines = [f"### {args.format}, {args.block} frames, {args.rate} Hz", "", "| | " + " | ".join(versions) + " |", "|---|" + "---|" * len(versions)]
    checks = {v: {n: (p, t) for n, p, t in reports[v].checks} for v in versions}
    values = {v: dict(reports[v].rows) for v in versions}
    failed = []
    for name in dict.fromkeys(n for v in versions for n in checks[v]):
        cells = [checks[v].get(name) for v in versions]
        lines.append(f"| {name} | " + " | ".join("-" if c is None else ("ok, " if c[0] else "**FAILED**, ") + c[1] for c in cells) + " |")
        if "new" in checks and name in checks["new"] and not checks["new"][name][0]:
            shared = "base" in checks and name in checks["base"] and not checks["base"][name][0]
            failed += [] if name not in MUST and (shared or name in LUCK) else [name]
    for name in dict.fromkeys(n for v in versions for n in values[v]):
        lines.append(f"| {name} | " + " | ".join(values[v].get(name, "-") for v in versions) + " |")
    lines.append("")
    if "base" in sessions and "new" in sessions:
        for name, passed, text in compare(sessions["base"], sessions["new"]):
            lines.append(f"- {'ok' if passed else '**FAILED**'}: {name} ({text})")
            failed += [] if passed else [name]
    lines.append(f"- {'New failures: ' + ', '.join(failed) if failed else 'No new failures'}")
    text = "\n".join(lines) + "\n"
    print("\n" + text)
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a", encoding="utf-8") as f:
            f.write(text + "\n")
    return failed


if __name__ == "__main__":
    main()
