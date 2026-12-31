# nih_plug, vendored

nih-plug's `nih_plug` crate at rev `de421011f41a6d10fc8c7a6084e4f4dee0143683`, with one fix: the CLAP
and VST3 wrappers stop at the number of buses the host passed when they collect auxiliary inputs and
outputs. Upstream compares with `>` (and the VST3 input loop with the output count), so a host that
passes fewer input buses than the layout declares made the wrapper read past the host's bus array
and crash in `process`. The `[workspace]` and `[profile]` sections are removed and
`nih_plug_derive` comes from the same git rev, and `src/lib.rs` starts with `#![allow(warnings)]`, so
its upstream warnings stay capped as they were when the crate came from git. Everything else is unchanged.

Also vendored: the `Editor` trait gets optional `on_key_down` and `on_key_up` hooks, and the VST3 view passes `IPlugView::onKeyDown` and `onKeyUp` to them instead of returning "not implemented". Some hosts, REAPER among them, send keys this way rather than to the editor's native view, so without it a plug-in's text fields never see typed keys. An editor that does not use the hooks answers "not consumed", as before.

Also vendored: `ProcessContext::process_mode()` returns the mode the host renders in now (realtime, buffered or offline). The CLAP wrapper reads it from the render extension, which a host can set at any time, not only at `initialize`, so a plug-in must check it per block. The VST3 wrapper takes it from `setup_processing`, and the `BufferConfig` it stores there now carries that mode too (it used to carry the previous one). The standalone wrapper always answers realtime.
