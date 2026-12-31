# egui-baseview
![Test](https://github.com/BillyDM/egui-baseview/workflows/Rust/badge.svg)
[![License](https://img.shields.io/crates/l/egui-baseview.svg)](https://github.com/BillyDM/egui-baseview/blob/main/LICENSE)

A [`baseview`](https://github.com/RustAudio/baseview) backend for [`egui`](https://github.com/emilk/egui).

<div align="center">
    <img src="screenshot.png">
</div>

## Audio Plugins

This backend is officially supported by [`nih-plug`](https://github.com/robbert-vdh/nih-plug). The nih-plug example plugin can be found [here](https://github.com/robbert-vdh/nih-plug/tree/master/plugins/examples/gain_gui_egui).

There is also an (outdated) vst2 example plugin [here](https://github.com/DGriffin91/egui_baseview_test_vst2).

## Prerequisites

### Linux

Install dependencies, e.g.,

```sh
sudo apt-get install libx11-dev libxcursor-dev libxcb-dri2-0-dev libxcb-icccm4-dev libx11-xcb-dev mesa-common-dev libgl1-mesa-dev libglu1-mesa-dev
```

## Local patch: keyboard focus in hosts

In REAPER on macOS, baseview's `mouseDown:` never makes the view the first responder, so after a click a text field got no keystrokes and no caret. This patch claims focus on macOS when a text field becomes active, and it lets keys that no text field takes (Space for the host's transport, Escape for our menus) reach the host, while text-field keys stay captured. It also adds a `KeyboardBridge`, so a host that forwards keys through VST3 `onKeyDown` can hand them to egui, and a bridged Command+V pastes the clipboard. On macOS the Command key is now egui's `command` and `mac_cmd`, as egui expects.

## Local patch: egui 0.37

The update closure takes the frame's root `Ui`, and frames run through `Context::run_ui`. `InnerSize` is read in egui's zoomed points, texture changes are never dropped, and modifier keys are sent as events. On Linux the window takes the keyboard when a text field becomes active. The `wgpu` renderer is not built: its `wgpu` version does not match `egui-wgpu` 0.37.
