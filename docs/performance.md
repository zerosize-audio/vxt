# Performance

How much CPU the emulator uses, measured with the engine's soak runner, and how to repeat the
measurements on your own machine.

## Many instances on one Mac

Each instance runs as its own process, the way a plugin instance runs its own emulation thread in a
host. Every instance boots from the same snapshot, pulls audio in 512-frame blocks at 44.1 kHz,
warms up for 10 s and then spends 30 s in each case:

- Idle: audio pulled, no notes.
- Playing: a four-note chord, on for a second and off for a second, the root moving each time.
- Editor open: the same playing, with the synth's state published and read as the editor does.

Machine: Apple M4 Max (10 performance and 4 efficiency cores, 36 GB), with other work running on it
during the runs (load average 3–9). CPU is a share of one core: 100 % is one core busy all the time.

The hand-written JIT, the default from 0.2.5:

| Instances | Idle, each | Playing, each | Playing, all together | Editor open, each | Instances with dropouts |
|---:|---:|---:|---:|---:|---:|
| 1 | 22.5 % | 28.9 % | 0.29 cores | 29.7 % | 0 of 1 |
| 10 | 6.0 % | 8.6 % | 0.86 cores | 9.3 % | 0 of 10 |
| 20 | 6.2 % | 9.2 % | 1.84 cores | 9.6 % | 0 of 20 |
| 40 | 6.8 % | 10.1 % | 4.05 cores | 10.6 % | 0 of 40 |

Cranelift (`SH4_JIT_BACKEND=cranelift`), measured right after:

| Instances | Idle, each | Playing, each | Playing, all together | Editor open, each | Instances with dropouts |
|---:|---:|---:|---:|---:|---:|
| 1 | 20.7 % | 29.1 % | 0.29 cores | 30.2 % | 0 of 1 |
| 10 | 6.8 % | 9.7 % | 0.97 cores | 10.4 % | 0 of 10 |
| 20 | 7.0 % | 10.4 % | 2.09 cores | 10.9 % | 0 of 20 |
| 40 | 8.0 % | 11.7 % | 4.68 cores | 12.0 % | 0 of 40 |

Forty instances playing at once take about 4 of the 14 cores, and none of them drops a frame. Each
instance holds about 280 MB of memory (most of it the emulated machine's RAM), so 40 need about
11 GB.

## Why one instance costs more than each of forty

One instance uses close to 30 % of a core, while each of forty uses about 10 %. The emulator does the
same work in both cases, on a slower core. A single light thread that wakes every few
milliseconds gets a performance core at a low clock speed, or an efficiency core, and the same work
then takes about three times as long. Under the load of many instances the performance cores run at
full speed.

Instances playing on the hand-written JIT, same machine:

| Instances | 1 | 2 | 5 | 10 | 20 | 40 |
|---|---:|---:|---:|---:|---:|---:|
| Playing, each | 23–29 % | 13.1 % | 9.8 % | 8.6 % | 9.2 % | 10.1 % |

Forced onto the efficiency cores (`taskpolicy -b`), one instance needs 36 % playing and 41 % with the
editor open, and falls slightly behind. On a machine with nothing else to do, the CPU meter of a host
with one VXT in it therefore reads high, but it is not close to running out of time.

## The SETUP page's CPU readout

SETUP → ENGINE → CPU is the share of real time the emulation thread spends emulating: the time
inside each emulation chunk, divided by the time that passed. It tracks the process's CPU time within
about a point (27.8 % against 28.9 % for one instance, 9.0 % against 10.1 % for each of forty). It
counts the emulation thread only, not the JIT's compile threads or the screens, and when the thread
waits for a core in the middle of a chunk, that wait counts too, so on a crowded machine it reads a
little above the CPU time. At 100 % the emulator can no longer keep up and audio drops out.

## The JIT on one core

`jit_bench` runs the emulator flat out on the same snapshot while chords play and reports the
fastest of several runs, in milliseconds of CPU per emulated second (lower is faster). Block timing
is what the plugin runs. Regions joins hot blocks into larger pieces of code. Exact timing advances
the emulated clock after every instruction.

| Machine | Code generator | Block timing | Regions | Exact timing |
|---|---|---:|---:|---:|
| Apple M4 Max | hand-written | 63.0 | 65.5 | 84.3 |
| Apple M4 Max | Cranelift | 69.6 | 75.9 | 136.1 |
| Linux, AMD EPYC 7763 | hand-written | 200 | 206 | 272 |
| Linux, AMD EPYC 7763 | Cranelift | 202 | 212 | 369 |
| Windows, AMD EPYC 9V74 | hand-written | 153 | 158 | 202 |
| Windows, AMD EPYC 9V74 | Cranelift | 164 | 176 | 327 |

The Linux and Windows rows come from GitHub's runners, with both code generators run in turn on the
same machine (the `cpu-profile` workflow). The Apple rows come from a local run.

## Measuring it yourself

Build the soak runner, then give the script the OS package, a work directory outside the repository
(it holds boot snapshots of the OS) and the instance counts:

```sh
cd crates/plugin
cargo build --release --features profiling --example cpu_soak
cd ../..
scripts/soak-instances.sh path/to/VSYNTHXTv202.zip path/to/work "1 10 20 40"
SH4_JIT_BACKEND=cranelift scripts/soak-instances.sh path/to/VSYNTHXTv202.zip path/to/work-cranelift "1 10 20 40"
```

It prints one table row per count, as above. The runner is a `profiling` build, which adds a few
counters a release build doesn't have, so its figures are slightly high. Close other work before
measuring: a busy machine raises every figure.
