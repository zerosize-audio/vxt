# NIH-plug: egui support

This provides an adapter to create [egui](https://github.com/emilk/egui) based
GUIs with NIH-plug through
[egui-baseview](https://github.com/BillyDM/egui-baseview).

Consider using [`nih_plug_iced`](../nih_plug_iced) or
[`nih_plug_vizia`](../nih_plug_vizia) instead.

## Local patch: host-forwarded keys

This patch gives each editor a keyboard bridge and implements the new `on_key_down` and `on_key_up` hooks. When a host forwards a key through VST3 `onKeyDown` or `onKeyUp` and the GUI wants the keyboard, the key is translated into egui events and handed to the window, so typing into a field works in hosts that do not send keys to the view. Keys the GUI does not want are declined, so the host keeps them.

## Local patch: egui 0.37

The update closure takes the frame's root `Ui`, and a granted resize is sent to egui in its zoomed points.
