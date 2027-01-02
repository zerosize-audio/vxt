//! Native OpenGL 3.2 Core hidden-line background for the HD editor: the V-Synth XT model
//! (`assets/xt_cad.glb`) drawn as architectural CAD lines behind the egui faceplate.
//!
//! The layers, back to front:
//! - a `#0A0A0A` depth occluder that hides the lines behind the front of the model (the same colour
//!   is the clear colour and the fog colour)
//! - a faint X-ray hint through the chassis body and side cheeks
//! - welded crease lines and GPU view-dependent 1 px silhouettes for the knobs, the chrome handles
//!   and the pill buttons
//! - a dot-matrix floor with datum rules and rotating dimension witness lines
//! - `#FF5A1F` accents: the lit pill rims and MIDI LED pulse with the tempo, the filter cutoff slice
//!   runs across E5-E8, and a focus bracket frames the hardware of the active page, tilted 28 degrees
//!   to lie flush with the desktop faceplate

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::many_single_char_names,
    clippy::similar_names,
    clippy::too_many_lines
)]

use std::collections::HashMap;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use egui::{PaintCallback, Rect};
use egui_glow::{self, glow};

// --------------------------------------------------------------------------- palette & constants

const XT_GLB: &[u8] = include_bytes!("../../assets/xt_cad.glb");

/// An sRGB colour from its 8-bit channels, as the `[f32; 3]` the shaders take.
const fn rgb(r: u8, g: u8, b: u8) -> [f32; 3] {
    [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0]
}

// The `theme.rs` tokens this background draws with.
/// Clear colour, fog colour and the hidden-line occluder fill.
const VOID: [f32; 3] = rgb(0x0A, 0x0A, 0x0A);
/// Controls: knobs, pill buttons, XLR and phones jacks, switches.
const INK: [f32; 3] = rgb(0xED, 0xED, 0xED);
/// Primary chassis: faceplate, rails, deck, side cheeks, chrome handles, LCD bezel and glass.
const INK_PRIMARY: [f32; 3] = rgb(0xC8, 0xC8, 0xC8);
/// Secondary hardware detail: rear I/O, screws, feet, side pivot bolts.
const INK_DETAIL: [f32; 3] = rgb(0x76, 0x76, 0x76);
/// Dimension witness lines and the chassis X-ray hint.
const INK_MUTED: [f32; 3] = rgb(0x4E, 0x4E, 0x4E);
/// Orthogonal datum rules and registration crosshairs on the floor.
const HAIRLINE_HI: [f32; 3] = rgb(0x3A, 0x3A, 0x3A);
/// Floor dot-matrix.
const INK_SEC: [f32; 3] = rgb(0x8A, 0x8A, 0x8A);
/// Lit accents, the cutoff slice and the focus bracket.
const ACCENT: [f32; 3] = rgb(0xFF, 0x5A, 0x1F);

const FOG_DENSITY: f32 = 0.015;
/// The least time between two steps of the moving scene: two of the window's 15 ms ticks.
const FRAME_TIME: Duration = Duration::from_millis(30);

/// The model is authored in metres. Scaled by 17.2 it spans 482 x 171 x 192 mm of chassis, so the
/// footprint below is 8.29 x 3.30 world units.
const MODEL_SCALE: f32 = 17.2;
const BOX_W: f32 = 0.482 * MODEL_SCALE;
const BOX_D: f32 = 0.192 * MODEL_SCALE;
const FLOOR_Y: f32 = -1.78;
/// The desktop faceplate's 28 degree tilt.
const PANEL_TILT_RAD: f32 = -28.0 * std::f32::consts::PI / 180.0;
/// The cutoff slice travels across E5-E8 between these x positions.
const CUTOFF_X_MIN: f32 = 1.62;
const CUTOFF_X_MAX: f32 = 3.16;

/// The editor page the background frames. `Card` is the PC CARD / V-CARD slot (VC-1 and VC-2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BgView {
    Home,
    Patches,
    Osc,
    Filter,
    Amp,
    Fx,
    Matrix,
    Setup,
    Card,
}

impl BgView {
    /// Every view, in declaration order.
    pub const ALL: [Self; 9] = [
        Self::Home,
        Self::Patches,
        Self::Osc,
        Self::Filter,
        Self::Amp,
        Self::Fx,
        Self::Matrix,
        Self::Setup,
        Self::Card,
    ];
}

/// Live parameters, damped each frame. The defaults are the reference renderer's.
#[derive(Debug, Clone, Copy)]
pub struct BgParams {
    /// Filter cutoff, 0..1. Moves the cutoff slice on the FILTER page.
    pub cutoff: f32,
    pub resonance: f32,
    /// Kept in the parameter set for the editor's feed. The reference renderer does not use it for
    /// motion, so the animation does not read it.
    pub tzfm: f32,
    /// Scales the hover amplitude, 0..1.
    pub energy: f32,
    /// Scales the drift speed, 0..1.
    pub speed: f32,
    /// Tempo for the accent pulse.
    pub bpm: f32,
    pub pointer_parallax: bool,
}

impl Default for BgParams {
    fn default() -> Self {
        Self {
            cutoff: 0.64,
            resonance: 0.34,
            tzfm: 0.55,
            energy: 0.6,
            speed: 0.6,
            bpm: 120.0,
            pointer_parallax: true,
        }
    }
}

/// How opaque the model's main lines are unless the user changes it. The setting is this
/// opacity, and the other parts keep their proportion to it.
pub const DEFAULT_OPACITY: f32 = IntensityValues::subtle().primary_alpha;

#[derive(Debug, Clone, Copy)]
#[allow(
    clippy::struct_field_names,
    reason = "each field is the opacity of one layer, so the shared postfix names the quantity"
)]
struct IntensityValues {
    primary_alpha: f32,
    control_alpha: f32,
    detail_alpha: f32,
    xray_alpha: f32,
    floor_alpha: f32,
    accent_alpha: f32,
}

impl IntensityValues {
    const fn off() -> Self {
        Self {
            primary_alpha: 0.0,
            control_alpha: 0.0,
            detail_alpha: 0.0,
            xray_alpha: 0.0,
            floor_alpha: 0.0,
            accent_alpha: 0.0,
        }
    }

    /// The ON profile: the handover's subtle opacities scaled by [`DIM`], so the model is barely
    /// visible and the `#EDEDED` controls and labels over it stay clear.
    const fn subtle() -> Self {
        /// How much of the handover's subtle profile is drawn.
        const DIM: f32 = 0.2;
        Self {
            primary_alpha: 0.24 * DIM,
            control_alpha: 0.32 * DIM,
            detail_alpha: 0.14 * DIM,
            xray_alpha: 0.04 * DIM,
            floor_alpha: 0.16 * DIM,
            accent_alpha: 0.56 * DIM,
        }
    }

    const fn for_enabled(enabled: bool) -> Self {
        if enabled { Self::subtle() } else { Self::off() }
    }

    fn approach(self, target: Self, t: f32) -> Self {
        Self {
            primary_alpha: lerp(self.primary_alpha, target.primary_alpha, t),
            control_alpha: lerp(self.control_alpha, target.control_alpha, t),
            detail_alpha: lerp(self.detail_alpha, target.detail_alpha, t),
            xray_alpha: lerp(self.xray_alpha, target.xray_alpha, t),
            floor_alpha: lerp(self.floor_alpha, target.floor_alpha, t),
            accent_alpha: lerp(self.accent_alpha, target.accent_alpha, t),
        }
    }
}

/// A callout box around hardware: centre, size and the tilt about X.
#[derive(Debug, Clone, Copy)]
struct FocusBox {
    x: f32,
    y: f32,
    z: f32,
    w: f32,
    h: f32,
    d: f32,
    tilt_x: f32,
}

/// Focus box the damped state starts from when the view has none.
const DEFAULT_FOCUS: FocusBox = FocusBox {
    x: 0.0,
    y: 0.0,
    z: 0.0,
    w: 2.0,
    h: 0.5,
    d: 0.4,
    tilt_x: PANEL_TILT_RAD,
};

#[derive(Debug, Clone, Copy)]
struct ViewPreset {
    cam_pos: [f32; 3],
    look_at: [f32; 3],
    base_yaw: f32,
    sway_amp: f32,
    spin_speed: f32,
    cutoff_alpha: f32,
    hover_tilt_x: f32,
    focus_box: Option<FocusBox>,
}

/// Camera and hardware-focus presets for each page. The values are the reference renderer's
/// `VIEW_PRESETS`, in the model's own units.
const fn view_preset(view: BgView) -> ViewPreset {
    match view {
        BgView::Home => ViewPreset {
            cam_pos: [9.8, 7.6, 22.8],
            look_at: [0.0, -0.1, 0.0],
            base_yaw: -0.18,
            sway_amp: 0.32,
            spin_speed: 0.06,
            cutoff_alpha: 0.0,
            hover_tilt_x: 0.04,
            focus_box: None,
        },
        BgView::Patches => ViewPreset {
            cam_pos: [3.2, 4.6, 12.8],
            look_at: [0.42, -0.22, 0.88],
            base_yaw: 0.0,
            sway_amp: 0.04,
            spin_speed: 0.045,
            cutoff_alpha: 0.0,
            hover_tilt_x: 0.015,
            focus_box: Some(FocusBox {
                x: 0.34,
                y: -0.23,
                z: 0.90,
                w: 3.75,
                h: 1.85,
                d: 0.42,
                tilt_x: PANEL_TILT_RAD,
            }),
        },
        BgView::Osc => ViewPreset {
            cam_pos: [6.4, 4.8, 9.6],
            look_at: [2.38, 0.98, 0.36],
            base_yaw: 0.0,
            sway_amp: 0.045,
            spin_speed: 0.05,
            cutoff_alpha: 0.0,
            hover_tilt_x: 0.015,
            focus_box: Some(FocusBox {
                x: 2.39,
                y: 0.99,
                z: 0.36,
                w: 1.72,
                h: 0.42,
                d: 0.42,
                tilt_x: PANEL_TILT_RAD,
            }),
        },
        BgView::Filter => ViewPreset {
            cam_pos: [5.4, 4.0, 9.8],
            look_at: [2.38, 0.61, 0.55],
            base_yaw: 0.0,
            sway_amp: 0.04,
            spin_speed: 0.045,
            cutoff_alpha: 0.95,
            hover_tilt_x: 0.015,
            focus_box: Some(FocusBox {
                x: 2.39,
                y: 0.61,
                z: 0.55,
                w: 1.72,
                h: 0.42,
                d: 0.42,
                tilt_x: PANEL_TILT_RAD,
            }),
        },
        BgView::Amp => ViewPreset {
            cam_pos: [-6.8, 4.6, 10.2],
            look_at: [-2.35, 0.72, 0.48],
            base_yaw: 0.0,
            sway_amp: 0.045,
            spin_speed: 0.05,
            cutoff_alpha: 0.0,
            hover_tilt_x: 0.015,
            focus_box: Some(FocusBox {
                x: -2.17,
                y: 0.99,
                z: 0.35,
                w: 1.05,
                h: 0.46,
                d: 0.42,
                tilt_x: PANEL_TILT_RAD,
            }),
        },
        BgView::Fx => ViewPreset {
            cam_pos: [-5.8, 3.6, -13.2],
            look_at: [-0.82, -0.88, -1.48],
            base_yaw: 0.0,
            sway_amp: 0.045,
            spin_speed: 0.05,
            cutoff_alpha: 0.0,
            hover_tilt_x: -0.01,
            focus_box: Some(FocusBox {
                x: -0.83,
                y: -0.95,
                z: -1.49,
                w: 4.95,
                h: 0.56,
                d: 0.40,
                tilt_x: 0.0,
            }),
        },
        BgView::Matrix => ViewPreset {
            cam_pos: [-6.0, 5.2, 10.6],
            look_at: [-2.12, -0.12, 0.82],
            base_yaw: 0.0,
            sway_amp: 0.04,
            spin_speed: 0.045,
            cutoff_alpha: 0.0,
            hover_tilt_x: 0.015,
            focus_box: Some(FocusBox {
                x: -2.10,
                y: -0.13,
                z: 0.83,
                w: 1.48,
                h: 1.62,
                d: 0.36,
                tilt_x: PANEL_TILT_RAD,
            }),
        },
        BgView::Setup => ViewPreset {
            cam_pos: [5.4, 3.4, -13.2],
            look_at: [0.78, -0.90, -1.48],
            base_yaw: 0.0,
            sway_amp: 0.04,
            spin_speed: 0.04,
            cutoff_alpha: 0.0,
            hover_tilt_x: -0.01,
            focus_box: Some(FocusBox {
                x: 0.77,
                y: -0.95,
                z: -1.49,
                w: 4.15,
                h: 0.58,
                d: 0.40,
                tilt_x: 0.0,
            }),
        },
        BgView::Card => ViewPreset {
            cam_pos: [6.2, 3.2, 9.6],
            look_at: [2.37, 0.14, 0.70],
            base_yaw: 0.0,
            sway_amp: 0.04,
            spin_speed: 0.045,
            cutoff_alpha: 0.0,
            hover_tilt_x: 0.01,
            focus_box: Some(FocusBox {
                x: 2.37,
                y: 0.15,
                z: 0.71,
                w: 1.42,
                h: 0.34,
                d: 0.32,
                tilt_x: PANEL_TILT_RAD,
            }),
        },
    }
}

#[inline]
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn lerp_focus(a: FocusBox, b: FocusBox, t: f32) -> FocusBox {
    FocusBox {
        x: lerp(a.x, b.x, t),
        y: lerp(a.y, b.y, t),
        z: lerp(a.z, b.z, t),
        w: lerp(a.w, b.w, t),
        h: lerp(a.h, b.h, t),
        d: lerp(a.d, b.d, t),
        tilt_x: lerp(a.tilt_x, b.tilt_x, t),
    }
}

// --------------------------------------------------------------------------- minimal 3D math

/// Column-major 4×4 matrix matching OpenGL / Three.js conventions.
type Mat4 = [f32; 16];

#[cfg(test)]
const MAT4_IDENTITY: Mat4 = [
    1.0, 0.0, 0.0, 0.0, //
    0.0, 1.0, 0.0, 0.0, //
    0.0, 0.0, 1.0, 0.0, //
    0.0, 0.0, 0.0, 1.0,
];

fn mat4_mul(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut out = [0.0_f32; 16];
    for col in 0..4 {
        for row in 0..4 {
            out[col * 4 + row] = a[row] * b[col * 4]
                + a[4 + row] * b[col * 4 + 1]
                + a[8 + row] * b[col * 4 + 2]
                + a[12 + row] * b[col * 4 + 3];
        }
    }
    out
}

fn mat4_translate(x: f32, y: f32, z: f32) -> Mat4 {
    [
        1.0, 0.0, 0.0, 0.0, //
        0.0, 1.0, 0.0, 0.0, //
        0.0, 0.0, 1.0, 0.0, //
        x, y, z, 1.0,
    ]
}

fn mat4_rot_x(rad: f32) -> Mat4 {
    let (s, c) = rad.sin_cos();
    [
        1.0, 0.0, 0.0, 0.0, //
        0.0, c, s, 0.0, //
        0.0, -s, c, 0.0, //
        0.0, 0.0, 0.0, 1.0,
    ]
}

fn mat4_rot_y(rad: f32) -> Mat4 {
    let (s, c) = rad.sin_cos();
    [
        c, 0.0, -s, 0.0, //
        0.0, 1.0, 0.0, 0.0, //
        s, 0.0, c, 0.0, //
        0.0, 0.0, 0.0, 1.0,
    ]
}

fn mat4_rot_z(rad: f32) -> Mat4 {
    let (s, c) = rad.sin_cos();
    [
        c, s, 0.0, 0.0, //
        -s, c, 0.0, 0.0, //
        0.0, 0.0, 1.0, 0.0, //
        0.0, 0.0, 0.0, 1.0,
    ]
}

fn vec3_sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn vec3_cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn vec3_dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn vec3_normalize(v: [f32; 3]) -> [f32; 3] {
    let len = vec3_dot(v, v).sqrt();
    if len > 1e-12 {
        [v[0] / len, v[1] / len, v[2] / len]
    } else {
        [0.0, 0.0, 0.0]
    }
}

fn mat4_perspective(fov_deg: f32, aspect: f32, near: f32, far: f32) -> Mat4 {
    let f = 1.0 / (fov_deg.to_radians() * 0.5).tan();
    let nf = 1.0 / (near - far);
    [
        f / aspect.max(1e-4),
        0.0,
        0.0,
        0.0,
        0.0,
        f,
        0.0,
        0.0,
        0.0,
        0.0,
        (far + near) * nf,
        -1.0,
        0.0,
        0.0,
        2.0 * far * near * nf,
        0.0,
    ]
}

fn mat4_look_at(eye: [f32; 3], target: [f32; 3], up: [f32; 3]) -> Mat4 {
    let f = vec3_normalize(vec3_sub(target, eye));
    let s = vec3_normalize(vec3_cross(f, up));
    let u = vec3_cross(s, f);
    [
        s[0],
        u[0],
        -f[0],
        0.0,
        s[1],
        u[1],
        -f[1],
        0.0,
        s[2],
        u[2],
        -f[2],
        0.0,
        -vec3_dot(s, eye),
        -vec3_dot(u, eye),
        vec3_dot(f, eye),
        1.0,
    ]
}

// --------------------------------------------------------------------------- GLB & edge extractor

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct PosVertex([f32; 3]);

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct SilVertex {
    pos: [f32; 3],
    mid: [f32; 3],
    n_a: [f32; 3],
    n_b: [f32; 3],
}

/// Everything the background draws, built once from the embedded model.
struct BgGeometry {
    occluder_verts: Vec<PosVertex>,
    occluder_indices: Vec<u32>,
    lit_verts: Vec<PosVertex>,
    lit_indices: Vec<u32>,
    primary_creases: Vec<PosVertex>,
    control_creases: Vec<PosVertex>,
    detail_creases: Vec<PosVertex>,
    xray_creases: Vec<PosVertex>,
    primary_sils: Vec<SilVertex>,
    control_sils: Vec<SilVertex>,
    detail_sils: Vec<SilVertex>,
    floor_dots: Vec<PosVertex>,
    floor_rules: Vec<PosVertex>,
    dim_lines: Vec<PosVertex>,
}

/// Chassis faceplate, rails, deck, handles and screen: drawn in the primary ink.
fn is_primary_mesh(name: &str) -> bool {
    matches!(
        name,
        "chassis_body"
            | "chrome_handles"
            | "front_faceplate"
            | "front_silver_rails"
            | "top_silver_deck"
            | "side_cheeks"
            | "rack_ears"
            | "lcd_bezel"
            | "lcd_glass"
            | "lcd_screen"
    )
}

/// Knobs, buttons, jacks and switches: drawn in the control ink.
fn is_control_mesh(name: &str) -> bool {
    matches!(
        name,
        "knobs_black"
            | "knob_pointers"
            | "pill_buttons"
            | "front_xlr_body"
            | "front_pccard_slot"
            | "front_power_switch"
            | "front_phones_jack"
    )
}

/// The lit accents: flat `#FF5A1F`, pulsing with the tempo.
fn is_lit_accent(name: &str) -> bool {
    matches!(name, "pill_rims_lit" | "front_led_midi_lit")
}

/// Chassis meshes that also get the faint X-ray pass.
fn is_xray_mesh(name: &str) -> bool {
    matches!(name, "chassis_body" | "side_cheeks")
}

/// Meshes that hide nothing: the LCD glass sits over the screen and must not occlude it.
fn skip_occlude(name: &str) -> bool {
    matches!(name, "lcd_glass" | "front_leds_off")
}

/// Meshes with no crease or silhouette lines.
fn skip_edges(name: &str) -> bool {
    matches!(name, "front_leds_off" | "rear_upper_plate")
}

/// Crease angle in degrees: chassis 18, chrome handles 26, knobs 24, other controls 20, detail 24.
fn crease_threshold_deg(name: &str) -> f32 {
    match name {
        "chrome_handles" => 26.0,
        "knobs_black" => 24.0,
        _ if is_primary_mesh(name) => 18.0,
        _ if is_control_mesh(name) => 20.0,
        _ => 24.0,
    }
}

struct RawMesh {
    name: String,
    positions: Vec<[f32; 3]>,
    indices: Vec<u32>,
}

fn parse_glb(bytes: &[u8]) -> Vec<RawMesh> {
    assert!(bytes.len() >= 20 && &bytes[0..4] == b"glTF", "invalid GLB");
    let json_len = u32::from_le_bytes(bytes[12..16].try_into().expect("4 bytes")) as usize;
    assert_eq!(&bytes[16..20], b"JSON", "missing GLB JSON chunk");
    let json_end = 20 + json_len;
    let doc: serde_json::Value =
        serde_json::from_slice(&bytes[20..json_end]).expect("valid GLB JSON");

    let bin_header = json_end;
    let bin_len = u32::from_le_bytes(
        bytes[bin_header..bin_header + 4]
            .try_into()
            .expect("4 bytes"),
    ) as usize;
    assert_eq!(&bytes[bin_header + 4..bin_header + 8], b"BIN\0");
    let bin = &bytes[bin_header + 8..bin_header + 8 + bin_len];

    let accessors = doc["accessors"].as_array().expect("accessors");
    let buffer_views = doc["bufferViews"].as_array().expect("bufferViews");
    let meshes = doc["meshes"].as_array().expect("meshes");
    let nodes = doc["nodes"].as_array().expect("nodes");

    let accessor_slice = |idx: usize| -> (&[u8], usize, u64) {
        let acc = &accessors[idx];
        let bv_idx = acc["bufferView"].as_u64().expect("bufferView") as usize;
        let bv = &buffer_views[bv_idx];
        let bv_offset = bv["byteOffset"].as_u64().unwrap_or(0) as usize;
        let acc_offset = acc["byteOffset"].as_u64().unwrap_or(0) as usize;
        let count = acc["count"].as_u64().expect("count") as usize;
        let comp_type = acc["componentType"].as_u64().expect("componentType");
        (&bin[bv_offset + acc_offset..], count, comp_type)
    };

    let mut out = Vec::with_capacity(nodes.len());
    for node in nodes {
        let Some(mesh_idx) = node["mesh"].as_u64() else {
            continue;
        };
        let name = node["name"].as_str().unwrap_or("").to_owned();
        let prim = &meshes[mesh_idx as usize]["primitives"][0];
        let pos_idx = prim["attributes"]["POSITION"].as_u64().expect("POSITION") as usize;
        let (pos_bytes, pos_count, pos_type) = accessor_slice(pos_idx);
        assert_eq!(pos_type, 5126, "expected f32 POSITION");
        let mut positions = Vec::with_capacity(pos_count);
        for i in 0..pos_count {
            let b = &pos_bytes[i * 12..i * 12 + 12];
            positions.push([
                f32::from_le_bytes(b[0..4].try_into().expect("4")),
                f32::from_le_bytes(b[4..8].try_into().expect("4")),
                f32::from_le_bytes(b[8..12].try_into().expect("4")),
            ]);
        }

        let indices = if let Some(idx_acc) = prim["indices"].as_u64() {
            let (idx_bytes, idx_count, idx_type) = accessor_slice(idx_acc as usize);
            let mut indices = Vec::with_capacity(idx_count);
            match idx_type {
                5123 => {
                    for i in 0..idx_count {
                        let b = &idx_bytes[i * 2..i * 2 + 2];
                        indices.push(u32::from(u16::from_le_bytes([b[0], b[1]])));
                    }
                }
                5125 => {
                    for i in 0..idx_count {
                        let b = &idx_bytes[i * 4..i * 4 + 4];
                        indices.push(u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
                    }
                }
                other => panic!("unsupported index component type {other}"),
            }
            indices
        } else {
            (0..pos_count as u32).collect()
        };

        out.push(RawMesh {
            name,
            positions,
            indices,
        });
    }
    out
}

#[derive(Clone, Copy)]
struct EdgeRec {
    a: usize,
    b: usize,
    n1: [f32; 3],
    n2: [f32; 3],
    count: u32,
}

/// Welded architectural edge extractor.
///
/// Welds vertices at 0.01 mm (`1e5` quantization in metres), splits edges into sharp creases
/// (`> threshold_deg` + open seams) and smooth curved-surface edges (`dot < 0.9997`) with
/// per-edge midpoint and adjacent face normals, then bakes the centred model scale transform.
fn extract_blueprint_edges(
    positions: &[[f32; 3]],
    indices: &[u32],
    threshold_deg: f32,
    center: [f32; 3],
    creases_out: &mut Vec<PosVertex>,
    sils_out: &mut Vec<SilVertex>,
    xray_out: Option<&mut Vec<PosVertex>>,
) {
    const QUANT: f64 = 1e5;
    let mut vert_map: HashMap<(i64, i64, i64), usize> = HashMap::with_capacity(positions.len());
    let mut unique_pos: Vec<[f32; 3]> = Vec::with_capacity(positions.len());
    let mut welded_ids: Vec<usize> = Vec::with_capacity(positions.len());

    for &p in positions {
        let key = (
            (f64::from(p[0]) * QUANT).round() as i64,
            (f64::from(p[1]) * QUANT).round() as i64,
            (f64::from(p[2]) * QUANT).round() as i64,
        );
        let id = *vert_map.entry(key).or_insert_with(|| {
            let id = unique_pos.len();
            unique_pos.push(p);
            id
        });
        welded_ids.push(id);
    }

    let tri_count = indices.len() / 3;
    let mut edges: HashMap<(usize, usize), EdgeRec> = HashMap::with_capacity(tri_count * 2);

    for t in 0..tri_count {
        let w0 = welded_ids[indices[t * 3] as usize];
        let w1 = welded_ids[indices[t * 3 + 1] as usize];
        let w2 = welded_ids[indices[t * 3 + 2] as usize];
        if w0 == w1 || w1 == w2 || w2 == w0 {
            continue;
        }
        let v0 = unique_pos[w0];
        let v1 = unique_pos[w1];
        let v2 = unique_pos[w2];
        let e1 = vec3_sub(v1, v0);
        let e2 = vec3_sub(v2, v0);
        let n_raw = vec3_cross(e1, e2);
        let len_sq = vec3_dot(n_raw, n_raw);
        if len_sq < 1e-18 {
            continue;
        }
        let inv_len = len_sq.sqrt().recip();
        let n = [n_raw[0] * inv_len, n_raw[1] * inv_len, n_raw[2] * inv_len];

        for (u, v) in [(w0, w1), (w1, w2), (w2, w0)] {
            let (a, b) = if u < v { (u, v) } else { (v, u) };
            edges
                .entry((a, b))
                .and_modify(|rec| {
                    if rec.count == 1 {
                        rec.n2 = n;
                    }
                    rec.count += 1;
                })
                .or_insert(EdgeRec {
                    a,
                    b,
                    n1: n,
                    n2: [0.0; 3],
                    count: 1,
                });
        }
    }

    let cos_thresh = threshold_deg.to_radians().cos();
    let coplanar_eps = 0.9997_f32;
    let scale_pt = |p: [f32; 3]| -> [f32; 3] {
        [
            (p[0] - center[0]) * MODEL_SCALE,
            (p[1] - center[1]) * MODEL_SCALE,
            (p[2] - center[2]) * MODEL_SCALE,
        ]
    };

    let mut xray = xray_out;
    for rec in edges.values() {
        let a = scale_pt(unique_pos[rec.a]);
        let b = scale_pt(unique_pos[rec.b]);

        if rec.count != 2 {
            creases_out.push(PosVertex(a));
            creases_out.push(PosVertex(b));
            if let Some(xr) = xray.as_deref_mut() {
                xr.push(PosVertex(a));
                xr.push(PosVertex(b));
            }
            continue;
        }

        let dot = vec3_dot(rec.n1, rec.n2);
        if dot <= cos_thresh {
            creases_out.push(PosVertex(a));
            creases_out.push(PosVertex(b));
            if let Some(xr) = xray.as_deref_mut() {
                xr.push(PosVertex(a));
                xr.push(PosVertex(b));
            }
        } else if dot < coplanar_eps {
            let mid = [
                (a[0] + b[0]) * 0.5,
                (a[1] + b[1]) * 0.5,
                (a[2] + b[2]) * 0.5,
            ];
            sils_out.push(SilVertex {
                pos: a,
                mid,
                n_a: rec.n1,
                n_b: rec.n2,
            });
            sils_out.push(SilVertex {
                pos: b,
                mid,
                n_a: rec.n1,
                n_b: rec.n2,
            });
        }
    }
}

fn append_mesh(
    verts: &mut Vec<PosVertex>,
    indices: &mut Vec<u32>,
    raw_pos: &[[f32; 3]],
    raw_idx: &[u32],
    center: [f32; 3],
) {
    let base = verts.len() as u32;
    verts.extend(raw_pos.iter().map(|p| {
        PosVertex([
            (p[0] - center[0]) * MODEL_SCALE,
            (p[1] - center[1]) * MODEL_SCALE,
            (p[2] - center[2]) * MODEL_SCALE,
        ])
    }));
    indices.extend(raw_idx.iter().map(|&i| base + i));
}

fn push_seg(out: &mut Vec<PosVertex>, a: [f32; 3], b: [f32; 3]) {
    out.push(PosVertex(a));
    out.push(PosVertex(b));
}

fn build_geometry() -> BgGeometry {
    let raw_meshes = parse_glb(XT_GLB);

    let mut bmin = [f32::INFINITY; 3];
    let mut bmax = [f32::NEG_INFINITY; 3];
    for m in &raw_meshes {
        for p in &m.positions {
            for k in 0..3 {
                bmin[k] = bmin[k].min(p[k]);
                bmax[k] = bmax[k].max(p[k]);
            }
        }
    }
    let center = [
        (bmin[0] + bmax[0]) * 0.5,
        (bmin[1] + bmax[1]) * 0.5,
        (bmin[2] + bmax[2]) * 0.5,
    ];

    let mut occluder_verts = Vec::new();
    let mut occluder_indices = Vec::new();
    let mut lit_verts = Vec::new();
    let mut lit_indices = Vec::new();
    let mut primary_creases = Vec::new();
    let mut control_creases = Vec::new();
    let mut detail_creases = Vec::new();
    let mut xray_creases = Vec::new();
    let mut primary_sils = Vec::new();
    let mut control_sils = Vec::new();
    let mut detail_sils = Vec::new();

    for m in &raw_meshes {
        let name = m.name.as_str();
        if is_lit_accent(name) {
            append_mesh(&mut lit_verts, &mut lit_indices, &m.positions, &m.indices, center);
            continue;
        }
        if !skip_occlude(name) {
            append_mesh(
                &mut occluder_verts,
                &mut occluder_indices,
                &m.positions,
                &m.indices,
                center,
            );
        }
        if skip_edges(name) {
            continue;
        }

        let (creases, sils) = if is_primary_mesh(name) {
            (&mut primary_creases, &mut primary_sils)
        } else if is_control_mesh(name) {
            (&mut control_creases, &mut control_sils)
        } else {
            (&mut detail_creases, &mut detail_sils)
        };
        let xray_target = if is_xray_mesh(name) {
            Some(&mut xray_creases)
        } else {
            None
        };
        extract_blueprint_edges(
            &m.positions,
            &m.indices,
            crease_threshold_deg(name),
            center,
            creases,
            sils,
            xray_target,
        );
    }

    // 1. Dot-matrix on the drafting floor: 25 x 15 over 24 x 14.
    let cols = 25usize;
    let rows = 15usize;
    let span_x = 24.0_f32;
    let span_z = 14.0_f32;
    let mut floor_dots = Vec::with_capacity(cols * rows);
    for r in 0..rows {
        let z = (r as f32 / (rows - 1) as f32 - 0.5) * span_z;
        for c in 0..cols {
            let x = (c as f32 / (cols - 1) as f32 - 0.5) * span_x;
            floor_dots.push(PosVertex([x, FLOOR_Y, z]));
        }
    }

    // 2. Orthogonal datum lines and corner registration crosshairs.
    let mut floor_rules = Vec::with_capacity(18 * 2);
    push_seg(&mut floor_rules, [-12.0, FLOOR_Y, 0.0], [12.0, FLOOR_Y, 0.0]);
    push_seg(&mut floor_rules, [0.0, FLOOR_Y, -7.5], [0.0, FLOOR_Y, 7.5]);
    let cross = 0.24_f32;
    for gx in [-8.0_f32, -4.0, 4.0, 8.0] {
        for gz in [-5.0_f32, 5.0] {
            push_seg(
                &mut floor_rules,
                [gx - cross, FLOOR_Y, gz],
                [gx + cross, FLOOR_Y, gz],
            );
            push_seg(
                &mut floor_rules,
                [gx, FLOOR_Y, gz - cross],
                [gx, FLOOR_Y, gz + cross],
            );
        }
    }

    // 3. Rotating dimension witness lines round the 482 x 192 mm footprint.
    let hw = BOX_W * 0.5;
    let hd = BOX_D * 0.5;
    let dim_gap = 0.62_f32;
    let tick = 0.16_f32;
    let foot_y = FLOOR_Y + 0.01;
    let mut dim_lines = Vec::with_capacity(20);
    push_seg(&mut dim_lines, [-hw, foot_y, -hd], [hw, foot_y, -hd]);
    push_seg(&mut dim_lines, [hw, foot_y, -hd], [hw, foot_y, hd]);
    push_seg(&mut dim_lines, [hw, foot_y, hd], [-hw, foot_y, hd]);
    push_seg(&mut dim_lines, [-hw, foot_y, hd], [-hw, foot_y, -hd]);
    // Width witness line with its two ticks.
    push_seg(
        &mut dim_lines,
        [-hw, foot_y, hd + dim_gap],
        [hw, foot_y, hd + dim_gap],
    );
    push_seg(
        &mut dim_lines,
        [-hw, foot_y, hd + 0.16],
        [-hw, foot_y, hd + dim_gap + tick],
    );
    push_seg(
        &mut dim_lines,
        [hw, foot_y, hd + 0.16],
        [hw, foot_y, hd + dim_gap + tick],
    );
    // Depth witness line with its two ticks.
    push_seg(
        &mut dim_lines,
        [hw + dim_gap, foot_y, -hd],
        [hw + dim_gap, foot_y, hd],
    );
    push_seg(
        &mut dim_lines,
        [hw + 0.16, foot_y, -hd],
        [hw + dim_gap + tick, foot_y, -hd],
    );
    push_seg(
        &mut dim_lines,
        [hw + 0.16, foot_y, hd],
        [hw + dim_gap + tick, foot_y, hd],
    );

    BgGeometry {
        occluder_verts,
        occluder_indices,
        lit_verts,
        lit_indices,
        primary_creases,
        control_creases,
        detail_creases,
        xray_creases,
        primary_sils,
        control_sils,
        detail_sils,
        floor_dots,
        floor_rules,
        dim_lines,
    }
}

fn shared_geometry() -> &'static BgGeometry {
    static GEOM: OnceLock<BgGeometry> = OnceLock::new();
    GEOM.get_or_init(build_geometry)
}

/// The cutoff slice: a square in the x = 0 plane, drawn in model space and placed per frame.
fn build_cutoff_slice_vertices() -> [PosVertex; 8] {
    let h = 0.56_f32;
    let d = 0.48_f32;
    [
        PosVertex([0.0, -h, -d]),
        PosVertex([0.0, h, -d]),
        PosVertex([0.0, h, -d]),
        PosVertex([0.0, h, d]),
        PosVertex([0.0, h, d]),
        PosVertex([0.0, -h, d]),
        PosVertex([0.0, -h, d]),
        PosVertex([0.0, -h, -d]),
    ]
}

/// Twenty-four L-shaped corner brackets round a box of `w` x `h` x `d`, arms pointing inwards.
fn build_focus_bracket_vertices(w: f32, h: f32, d: f32) -> [PosVertex; 48] {
    let hw = w * 0.5;
    let hh = h * 0.5;
    let hd = d * 0.5;
    let arm_x = (hw * 0.42).min(0.24);
    let arm_y = (hh * 0.65).min(0.20);
    let arm_z = (hd * 0.65).min(0.18);
    let mut out = [PosVertex([0.0; 3]); 48];
    let mut idx = 0;
    for sx in [-1.0_f32, 1.0] {
        for sy in [-1.0_f32, 1.0] {
            for sz in [-1.0_f32, 1.0] {
                let x = sx * hw;
                let y = sy * hh;
                let z = sz * hd;
                out[idx] = PosVertex([x, y, z]);
                out[idx + 1] = PosVertex([x - sx * arm_x, y, z]);
                out[idx + 2] = PosVertex([x, y, z]);
                out[idx + 3] = PosVertex([x, y - sy * arm_y, z]);
                out[idx + 4] = PosVertex([x, y, z]);
                out[idx + 5] = PosVertex([x, y, z - sz * arm_z]);
                idx += 6;
            }
        }
    }
    out
}

// --------------------------------------------------------------------------- simulation snapshot

#[derive(Clone, Copy)]
struct FrameSnapshot {
    cam_pos: [f32; 3],
    look_at: [f32; 3],
    turntable_yaw: f32,
    hover_y: f32,
    tilt_x: f32,
    tilt_z: f32,
    /// Where the cutoff slice sits in turntable space.
    cutoff_pos: [f32; 3],
    focus: FocusBox,
    show_model: bool,
    primary_alpha: f32,
    control_alpha: f32,
    detail_alpha: f32,
    xray_alpha: f32,
    floor_alpha: f32,
    lit_accent_alpha: f32,
    cutoff_slice_alpha: f32,
    focus_bracket_alpha: f32,
}

/// CPU-side animation state and GL renderer handle for the XT hidden-line background.
pub struct Bg3d {
    target_params: BgParams,
    params: BgParams,
    target_intensity: IntensityValues,
    intensity: IntensityValues,
    enabled: bool,
    /// The user's opacity over [`DEFAULT_OPACITY`].
    strength: f32,
    view: BgView,
    target_view: ViewPreset,
    current_cam_pos: [f32; 3],
    current_look_at: [f32; 3],
    base_yaw: f32,
    sway_amp: f32,
    spin_speed: f32,
    cutoff_alpha: f32,
    hover_tilt_x: f32,
    focus_alpha: f32,
    focus: FocusBox,
    pointer: [f32; 2],
    pointer_target: [f32; 2],
    time: f32,
    spin_accum: f32,
    last_instant: Option<Instant>,
    /// The callback of the last step (see `realtime_callback`).
    shown: Option<PaintCallback>,
    gl_state: Arc<Mutex<Option<GlScene>>>,
    /// Set when a GL scene cannot be built, so the background is hidden and nothing is retried.
    gl_failed: Arc<AtomicBool>,
}

impl Bg3d {
    /// Creates a background controller initialised to `HOME`.
    #[must_use]
    pub fn new(enabled: bool) -> Self {
        let init_int = IntensityValues::for_enabled(enabled);
        let init_view = view_preset(BgView::Home);
        Self {
            target_params: BgParams::default(),
            params: BgParams::default(),
            target_intensity: init_int,
            intensity: init_int,
            enabled,
            strength: 1.0,
            view: BgView::Home,
            target_view: init_view,
            current_cam_pos: init_view.cam_pos,
            current_look_at: init_view.look_at,
            base_yaw: init_view.base_yaw,
            sway_amp: init_view.sway_amp,
            spin_speed: init_view.spin_speed,
            cutoff_alpha: init_view.cutoff_alpha,
            hover_tilt_x: init_view.hover_tilt_x,
            focus_alpha: if init_view.focus_box.is_some() { 1.0 } else { 0.0 },
            focus: init_view.focus_box.unwrap_or(DEFAULT_FOCUS),
            pointer: [0.0; 2],
            pointer_target: [0.0; 2],
            time: 0.0,
            spin_accum: 0.0,
            last_instant: None,
            shown: None,
            gl_state: Arc::new(Mutex::new(None)),
            gl_failed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Sets the target camera and focus preset for the active page.
    pub fn set_view(&mut self, view: BgView) {
        if self.view != view {
            self.view = view;
            self.target_view = view_preset(view);
        }
    }

    /// Enables or disables the background.
    ///
    /// When disabled, rendering and simulation stop at once (no fade-out frames).
    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.enabled = enabled;
            let iv = IntensityValues::for_enabled(enabled);
            self.target_intensity = iv;
            if !enabled {
                self.intensity = iv;
                self.last_instant = None;
            }
        }
    }

    /// Sets how opaque the model's main lines are, 0..=1; the rest follows in proportion.
    pub fn set_opacity(&mut self, opacity: f32) {
        self.strength = opacity.clamp(0.0, 1.0) / DEFAULT_OPACITY;
    }

    /// Sets target synth parameters (damped per frame).
    pub fn set_params(&mut self, next: BgParams) {
        self.target_params = next;
    }

    /// Sets normalised pointer coordinates in `[-1, 1]` (or `[0, 0]` when the pointer is outside).
    pub fn set_pointer(&mut self, nx: f32, ny: f32) {
        self.pointer_target = [nx.clamp(-1.0, 1.0), ny.clamp(-1.0, 1.0)];
    }

    /// Whether the background is enabled and should render.
    #[must_use]
    pub fn is_visible(&self) -> bool {
        self.enabled && !self.gl_failed.load(Ordering::Relaxed)
    }

    /// Whether continuous per-frame animation repaints are needed.
    #[must_use]
    pub fn needs_repaint(&self) -> bool {
        self.enabled && !self.gl_failed.load(Ordering::Relaxed)
    }

    /// Whether GL resources are still allocated and waiting for `release_callback`.
    #[must_use]
    pub fn has_gl_resources(&self) -> bool {
        self.gl_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Forgets the GL scene of a window that has closed, with no GL call: the window and its
    /// context are gone, and their objects went with the context.
    pub fn forget_gl(&self) {
        let mut guard = self
            .gl_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = None;
    }

    /// Marks the GL scene as failed to build (tests only, the real path sets it from the callback).
    #[cfg(test)]
    fn fail_gl_for_test(&self) {
        self.gl_failed.store(true, Ordering::Relaxed);
    }

    /// One-shot callback that frees GPU resources when the background is turned off.
    #[must_use]
    pub fn release_callback(&self, rect: Rect) -> PaintCallback {
        let gl_state = Arc::clone(&self.gl_state);
        PaintCallback {
            rect,
            callback: Arc::new(egui_glow::CallbackFn::new(move |_info, painter| {
                let gl = painter.gl();
                let mut guard = gl_state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(mut scene) = guard.take()
                    && std::ptr::eq(scene.gl.as_ptr(), Arc::as_ptr(gl))
                {
                    scene.destroy(gl);
                }
            })),
        }
    }

    /// The callback that draws the background in `rect` now. The scene moves about 30 times a second
    /// ([`FRAME_TIME`]); in between this is the callback of the last step, the same `Arc`, so that a
    /// frame in which nothing else changed is known to look the same and is not drawn.
    pub fn realtime_callback(&mut self, rect: Rect) -> PaintCallback {
        let moved = self.last_instant.is_none_or(|at| at.elapsed() >= FRAME_TIME);
        if !moved && let Some(shown) = self.shown.as_ref().filter(|shown| shown.rect == rect) {
            return shown.clone();
        }
        if moved {
            self.step_realtime();
        }
        let callback = self.paint_callback(rect);
        self.shown = Some(callback.clone());
        callback
    }

    /// Advances the simulation by the real time since the last call.
    pub fn step_realtime(&mut self) {
        let now = Instant::now();
        let dt = self.last_instant.map_or(0.016, |prev| {
            now.saturating_duration_since(prev)
                .as_secs_f32()
                .clamp(0.001, 0.05)
        });
        self.last_instant = Some(now);
        self.step(dt);
    }

    /// Advances the damped camera, turntable, hover, pointer parallax and pulse by `dt` seconds.
    pub fn step(&mut self, dt: f32) {
        let dt = dt.clamp(0.001, 0.05);
        let smooth = 1.0 - (-dt * 4.5).exp();

        self.params.cutoff = lerp(self.params.cutoff, self.target_params.cutoff, smooth);
        self.params.resonance = lerp(self.params.resonance, self.target_params.resonance, smooth);
        self.params.tzfm = lerp(self.params.tzfm, self.target_params.tzfm, smooth);
        self.params.energy = lerp(self.params.energy, self.target_params.energy, smooth);
        self.params.speed = lerp(self.params.speed, self.target_params.speed, smooth);
        self.params.bpm = lerp(self.params.bpm, self.target_params.bpm, smooth);
        self.params.pointer_parallax = self.target_params.pointer_parallax;

        self.intensity = self.intensity.approach(self.target_intensity, smooth);

        let view_smooth = 1.0 - (-dt * 2.8).exp();
        let tv = self.target_view;
        for k in 0..3 {
            self.current_cam_pos[k] = lerp(self.current_cam_pos[k], tv.cam_pos[k], view_smooth);
            self.current_look_at[k] = lerp(self.current_look_at[k], tv.look_at[k], view_smooth);
        }

        self.base_yaw = lerp(self.base_yaw, tv.base_yaw, view_smooth);
        self.sway_amp = lerp(self.sway_amp, tv.sway_amp, view_smooth);
        self.spin_speed = lerp(self.spin_speed, tv.spin_speed, view_smooth);
        self.cutoff_alpha = lerp(self.cutoff_alpha, tv.cutoff_alpha, view_smooth);
        self.hover_tilt_x = lerp(self.hover_tilt_x, tv.hover_tilt_x, view_smooth);

        let has_focus = tv.focus_box.is_some();
        self.focus_alpha = lerp(
            self.focus_alpha,
            if has_focus { 1.0 } else { 0.0 },
            view_smooth,
        );
        if let Some(b) = tv.focus_box {
            self.focus = lerp_focus(self.focus, b, view_smooth);
        }

        self.time += dt * (0.55 + self.params.speed * 0.7);
        self.spin_accum += dt * self.spin_speed * (0.55 + self.params.speed * 0.65);

        let ptr_smooth = 1.0 - (-dt * 3.2).exp();
        self.pointer[0] = lerp(self.pointer[0], self.pointer_target[0], ptr_smooth);
        self.pointer[1] = lerp(self.pointer[1], self.pointer_target[1], ptr_smooth);
    }

    fn snapshot(&self) -> FrameSnapshot {
        let has_focus = self.target_view.focus_box.is_some();
        let parallax_scale = if has_focus { 0.42 } else { 1.0 };
        let (px, py) = if self.params.pointer_parallax {
            (
                self.pointer[0] * 1.0 * parallax_scale,
                self.pointer[1] * 0.55 * parallax_scale,
            )
        } else {
            (0.0, 0.0)
        };

        let cam_pos = [
            self.current_cam_pos[0] + px,
            self.current_cam_pos[1] - py,
            self.current_cam_pos[2],
        ];

        let t = self.time;
        let hover_y = (t * 0.72).sin()
            * if has_focus { 0.025 } else { 0.075 }
            * (0.35 + self.params.energy * 0.65);
        let turntable_yaw = self.base_yaw + self.spin_accum.sin() * self.sway_amp;
        let tilt_x = self.hover_tilt_x + (t * 0.52).cos() * if has_focus { 0.008 } else { 0.022 };
        let tilt_z = (t * 0.45).sin() * if has_focus { 0.006 } else { 0.014 };
        let beat_phase = t * (self.params.bpm / 60.0) * std::f32::consts::TAU;
        let led_pulse = 0.78 + 0.22 * (0.5 + 0.5 * beat_phase.sin());

        let cutoff_x = lerp(
            CUTOFF_X_MIN,
            CUTOFF_X_MAX,
            self.params.cutoff.clamp(0.0, 1.0),
        );

        let shown = |alpha: f32| (alpha * self.strength).min(1.0);
        FrameSnapshot {
            cam_pos,
            look_at: self.current_look_at,
            turntable_yaw,
            hover_y,
            tilt_x,
            tilt_z,
            cutoff_pos: [cutoff_x, 0.61 + hover_y, 0.55],
            focus: self.focus,
            show_model: self.intensity.primary_alpha > 0.005,
            primary_alpha: shown(self.intensity.primary_alpha),
            control_alpha: shown(self.intensity.control_alpha),
            detail_alpha: shown(self.intensity.detail_alpha),
            xray_alpha: shown(self.intensity.xray_alpha),
            floor_alpha: shown(self.intensity.floor_alpha),
            lit_accent_alpha: shown(self.intensity.accent_alpha * led_pulse),
            cutoff_slice_alpha: shown(self.intensity.accent_alpha * self.cutoff_alpha * 0.85),
            focus_bracket_alpha: shown(self.intensity.accent_alpha * self.focus_alpha * 0.85),
        }
    }

    /// Creates the `egui::PaintCallback` that renders the background into `rect`.
    #[must_use]
    pub fn paint_callback(&self, rect: Rect) -> PaintCallback {
        let snap = self.snapshot();
        let gl_state = Arc::clone(&self.gl_state);
        let gl_failed = Arc::clone(&self.gl_failed);
        PaintCallback {
            rect,
            callback: Arc::new(egui_glow::CallbackFn::new(move |info, painter| {
                if gl_failed.load(Ordering::Relaxed) {
                    return;
                }
                let gl = painter.gl();
                let mut guard = gl_state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let is_current = guard
                    .as_ref()
                    .is_some_and(|s| std::ptr::eq(s.gl.as_ptr(), Arc::as_ptr(gl)));
                if !is_current {
                    // The previous GL context (if any) was closed when the editor closed;
                    // replace the handle cleanly on the new context.
                    match GlScene::new(gl) {
                        Ok(scene) => *guard = Some(scene),
                        Err(error) => {
                            *guard = None;
                            gl_failed.store(true, Ordering::Relaxed);
                            if cfg!(any(debug_assertions, feature = "profiling")) {
                                nice_plug::nice_log!("3D background disabled: {error}");
                            }
                        }
                    }
                }
                if let Some(scene) = guard.as_mut() {
                    scene.render(gl, &info, painter.intermediate_fbo(), &snap);
                }
            })),
        }
    }
}

// --------------------------------------------------------------------------- OpenGL 3.2 Core

const SOLID_VS: &str = r"#version 150 core
in vec3 aPos;
uniform mat4 uModelView;
uniform mat4 uProj;
uniform float uDepthBias;
out float vFogDepth;
void main() {
    vec4 mvPos = uModelView * vec4(aPos, 1.0);
    vFogDepth = -mvPos.z;
    vec4 clip = uProj * mvPos;
    clip.z -= uDepthBias * clip.w;
    gl_Position = clip;
}
";

const FOG_FS: &str = r"#version 150 core
uniform vec3 uColor;
uniform float uOpacity;
uniform vec3 uFogColor;
uniform float uFogDensity;
in float vFogDepth;
out vec4 fragColor;
void main() {
    float fogFactor = 1.0 - exp(-uFogDensity * uFogDensity * vFogDepth * vFogDepth);
    vec3 col = mix(uColor, uFogColor, clamp(fogFactor, 0.0, 1.0));
    fragColor = vec4(col, uOpacity);
}
";

const SIL_VS: &str = r"#version 150 core
in vec3 aPos;
in vec3 aMid;
in vec3 aNormalA;
in vec3 aNormalB;
uniform mat4 uModel;
uniform mat4 uView;
uniform mat4 uProj;
uniform vec3 uCamPos;
uniform float uDepthBias;
out float vFogDepth;
void main() {
    vec3 worldMid = (uModel * vec4(aMid, 1.0)).xyz;
    mat3 nMat = mat3(uModel);
    vec3 nA = normalize(nMat * aNormalA);
    vec3 nB = normalize(nMat * aNormalB);
    vec3 viewDir = normalize(uCamPos - worldMid);

    float dA = dot(nA, viewDir);
    float dB = dot(nB, viewDir);
    if (dA * dB > 0.0) {
        gl_Position = vec4(2.0, 2.0, 2.0, 1.0);
        vFogDepth = 0.0;
        return;
    }

    vec4 mvPos = uView * (uModel * vec4(aPos, 1.0));
    vFogDepth = -mvPos.z;
    vec4 clip = uProj * mvPos;
    clip.z -= uDepthBias * clip.w;
    gl_Position = clip;
}
";

const DOT_VS: &str = r"#version 150 core
in vec3 aPos;
uniform mat4 uModelView;
uniform mat4 uProj;
uniform float uSize;
uniform float uPixelRatio;
void main() {
    vec4 mvPosition = uModelView * vec4(aPos, 1.0);
    gl_PointSize = uSize * uPixelRatio * (24.0 / max(-mvPosition.z, 1.0));
    gl_Position = uProj * mvPosition;
}
";

const DOT_FS: &str = r"#version 150 core
uniform vec3 uColor;
uniform float uOpacity;
out vec4 fragColor;
void main() {
    float d = length(gl_PointCoord - vec2(0.5));
    float alpha = 1.0 - smoothstep(0.30, 0.50, d);
    if (alpha <= 0.01) discard;
    fragColor = vec4(uColor, alpha * uOpacity);
}
";

struct SolidUniforms {
    model_view: Option<glow::UniformLocation>,
    proj: Option<glow::UniformLocation>,
    depth_bias: Option<glow::UniformLocation>,
    color: Option<glow::UniformLocation>,
    opacity: Option<glow::UniformLocation>,
    fog_color: Option<glow::UniformLocation>,
    fog_density: Option<glow::UniformLocation>,
}

struct SilUniforms {
    model: Option<glow::UniformLocation>,
    view: Option<glow::UniformLocation>,
    proj: Option<glow::UniformLocation>,
    cam_pos: Option<glow::UniformLocation>,
    depth_bias: Option<glow::UniformLocation>,
    color: Option<glow::UniformLocation>,
    opacity: Option<glow::UniformLocation>,
    fog_color: Option<glow::UniformLocation>,
    fog_density: Option<glow::UniformLocation>,
}

struct DotUniforms {
    model_view: Option<glow::UniformLocation>,
    proj: Option<glow::UniformLocation>,
    size: Option<glow::UniformLocation>,
    pixel_ratio: Option<glow::UniformLocation>,
    color: Option<glow::UniformLocation>,
    opacity: Option<glow::UniformLocation>,
}

struct IndexedMesh {
    vao: glow::VertexArray,
    vbo: glow::Buffer,
    ebo: glow::Buffer,
    index_count: i32,
}

impl IndexedMesh {
    unsafe fn destroy(&self, gl: &glow::Context) {
        use glow::HasContext as _;
        unsafe {
            gl.delete_vertex_array(self.vao);
            gl.delete_buffer(self.vbo);
            gl.delete_buffer(self.ebo);
        }
    }
}

struct VertexArrayBuf {
    vao: glow::VertexArray,
    vbo: glow::Buffer,
    vert_count: i32,
}

impl VertexArrayBuf {
    unsafe fn destroy(&self, gl: &glow::Context) {
        use glow::HasContext as _;
        unsafe {
            gl.delete_vertex_array(self.vao);
            gl.delete_buffer(self.vbo);
        }
    }
}

/// The largest offscreen area, in pixels, that gets 4 MSAA samples. Above it the target gets 2:
/// at the largest window scale on a 2x display, 4 samples of colour and depth take about 157 MB.
const MSAA_4X_MAX_PIXELS: i64 = 2_400_000;

struct MsaaTarget {
    fbo: glow::Framebuffer,
    color_rbo: glow::Renderbuffer,
    depth_rbo: glow::Renderbuffer,
    width: i32,
    height: i32,
}

struct GlScene {
    /// The GL context the scene's objects belong to. The `Weak` keeps that context's allocation
    /// reserved, so a later context can never sit at the same address and pass for this one:
    /// compare with `std::ptr::eq(scene.gl.as_ptr(), Arc::as_ptr(gl))`.
    gl: Weak<glow::Context>,
    solid_prog: glow::Program,
    solid_u: SolidUniforms,
    sil_prog: glow::Program,
    sil_u: SilUniforms,
    dot_prog: glow::Program,
    dot_u: DotUniforms,
    occluder: IndexedMesh,
    lit_accent: IndexedMesh,
    primary_creases: VertexArrayBuf,
    control_creases: VertexArrayBuf,
    detail_creases: VertexArrayBuf,
    xray_creases: VertexArrayBuf,
    primary_sils: VertexArrayBuf,
    control_sils: VertexArrayBuf,
    detail_sils: VertexArrayBuf,
    floor_dots: VertexArrayBuf,
    floor_rules: VertexArrayBuf,
    dim_lines: VertexArrayBuf,
    cutoff_slice: VertexArrayBuf,
    focus_bracket: VertexArrayBuf,
    msaa: Option<MsaaTarget>,
    msaa_failed: bool,
}

// `GlScene` is only ever accessed on the UI thread inside `egui_glow::CallbackFn` while
// its GL context is current; `CallbackFn` requires `Send + Sync`.
unsafe impl Send for GlScene {}

unsafe fn slice_as_bytes<T>(slice: &[T]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), std::mem::size_of_val(slice)) }
}

/// The GL objects a scene build has created so far. A finished scene owns its objects; a build
/// that fails deletes every object registered here, so no early `?` can leak one.
#[derive(Default)]
struct Made {
    programs: Vec<glow::Program>,
    shaders: Vec<glow::Shader>,
    buffers: Vec<glow::Buffer>,
    arrays: Vec<glow::VertexArray>,
}

impl Made {
    unsafe fn program(&mut self, gl: &glow::Context) -> Result<glow::Program, String> {
        use glow::HasContext as _;
        let object = unsafe { gl.create_program()? };
        self.programs.push(object);
        Ok(object)
    }

    unsafe fn shader(&mut self, gl: &glow::Context, kind: u32) -> Result<glow::Shader, String> {
        use glow::HasContext as _;
        let object = unsafe { gl.create_shader(kind)? };
        self.shaders.push(object);
        Ok(object)
    }

    unsafe fn buffer(&mut self, gl: &glow::Context) -> Result<glow::Buffer, String> {
        use glow::HasContext as _;
        let object = unsafe { gl.create_buffer()? };
        self.buffers.push(object);
        Ok(object)
    }

    unsafe fn vertex_array(&mut self, gl: &glow::Context) -> Result<glow::VertexArray, String> {
        use glow::HasContext as _;
        let object = unsafe { gl.create_vertex_array()? };
        self.arrays.push(object);
        Ok(object)
    }

    /// Deletes everything registered here. Only for a failed build, on the context it was made on.
    unsafe fn delete(self, gl: &glow::Context) {
        use glow::HasContext as _;
        unsafe {
            for program in self.programs {
                gl.delete_program(program);
            }
            for shader in self.shaders {
                gl.delete_shader(shader);
            }
            for buffer in self.buffers {
                gl.delete_buffer(buffer);
            }
            for array in self.arrays {
                gl.delete_vertex_array(array);
            }
        }
    }
}

unsafe fn compile_program(
    gl: &glow::Context,
    made: &mut Made,
    vs_src: &str,
    fs_src: &str,
    attribs: &[(u32, &str)],
) -> Result<glow::Program, String> {
    use glow::HasContext as _;
    unsafe {
        let program = made.program(gl)?;
        let vs = made.shader(gl, glow::VERTEX_SHADER)?;
        gl.shader_source(vs, vs_src);
        gl.compile_shader(vs);
        if !gl.get_shader_compile_status(vs) {
            return Err(format!("vertex shader error: {}", gl.get_shader_info_log(vs)));
        }
        let fs = made.shader(gl, glow::FRAGMENT_SHADER)?;
        gl.shader_source(fs, fs_src);
        gl.compile_shader(fs);
        if !gl.get_shader_compile_status(fs) {
            return Err(format!("fragment shader error: {}", gl.get_shader_info_log(fs)));
        }
        gl.attach_shader(program, vs);
        gl.attach_shader(program, fs);
        for &(loc, name) in attribs {
            gl.bind_attrib_location(program, loc, name);
        }
        gl.link_program(program);
        if !gl.get_program_link_status(program) {
            return Err(format!("program link error: {}", gl.get_program_info_log(program)));
        }
        gl.detach_shader(program, vs);
        gl.detach_shader(program, fs);
        // The shaders are done once linked; `made` no longer needs to delete them on success.
        gl.delete_shader(vs);
        gl.delete_shader(fs);
        made.shaders.clear();
        Ok(program)
    }
}

unsafe fn upload_indexed(
    gl: &glow::Context,
    made: &mut Made,
    verts: &[PosVertex],
    indices: &[u32],
) -> Result<IndexedMesh, String> {
    use glow::HasContext as _;
    unsafe {
        let vao = made.vertex_array(gl)?;
        let vbo = made.buffer(gl)?;
        let ebo = made.buffer(gl)?;
        gl.bind_vertex_array(Some(vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
        gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, slice_as_bytes(verts), glow::STATIC_DRAW);
        gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(ebo));
        gl.buffer_data_u8_slice(
            glow::ELEMENT_ARRAY_BUFFER,
            slice_as_bytes(indices),
            glow::STATIC_DRAW,
        );
        gl.enable_vertex_attrib_array(0);
        gl.vertex_attrib_pointer_f32(0, 3, glow::FLOAT, false, size_of::<PosVertex>() as i32, 0);
        gl.bind_vertex_array(None);
        gl.bind_buffer(glow::ARRAY_BUFFER, None);
        gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, None);
        Ok(IndexedMesh {
            vao,
            vbo,
            ebo,
            index_count: indices.len() as i32,
        })
    }
}

unsafe fn upload_pos_array(
    gl: &glow::Context,
    made: &mut Made,
    verts: &[PosVertex],
    usage: u32,
) -> Result<VertexArrayBuf, String> {
    use glow::HasContext as _;
    unsafe {
        let vao = made.vertex_array(gl)?;
        let vbo = made.buffer(gl)?;
        gl.bind_vertex_array(Some(vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
        gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, slice_as_bytes(verts), usage);
        gl.enable_vertex_attrib_array(0);
        gl.vertex_attrib_pointer_f32(0, 3, glow::FLOAT, false, size_of::<PosVertex>() as i32, 0);
        gl.bind_vertex_array(None);
        gl.bind_buffer(glow::ARRAY_BUFFER, None);
        Ok(VertexArrayBuf {
            vao,
            vbo,
            vert_count: verts.len() as i32,
        })
    }
}

unsafe fn upload_sil_array(
    gl: &glow::Context,
    made: &mut Made,
    verts: &[SilVertex],
) -> Result<VertexArrayBuf, String> {
    use glow::HasContext as _;
    unsafe {
        let vao = made.vertex_array(gl)?;
        let vbo = made.buffer(gl)?;
        let stride = size_of::<SilVertex>() as i32;
        gl.bind_vertex_array(Some(vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
        gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, slice_as_bytes(verts), glow::STATIC_DRAW);
        for loc in 0..4u32 {
            gl.enable_vertex_attrib_array(loc);
            gl.vertex_attrib_pointer_f32(loc, 3, glow::FLOAT, false, stride, (loc as i32) * 12);
        }
        gl.bind_vertex_array(None);
        gl.bind_buffer(glow::ARRAY_BUFFER, None);
        Ok(VertexArrayBuf {
            vao,
            vbo,
            vert_count: verts.len() as i32,
        })
    }
}

impl GlScene {
    fn destroy(&mut self, gl: &glow::Context) {
        use glow::HasContext as _;
        unsafe {
            if let Some(m) = self.msaa.take() {
                gl.delete_framebuffer(m.fbo);
                gl.delete_renderbuffer(m.color_rbo);
                gl.delete_renderbuffer(m.depth_rbo);
            }
            self.occluder.destroy(gl);
            self.lit_accent.destroy(gl);
            self.primary_creases.destroy(gl);
            self.control_creases.destroy(gl);
            self.detail_creases.destroy(gl);
            self.xray_creases.destroy(gl);
            self.primary_sils.destroy(gl);
            self.control_sils.destroy(gl);
            self.detail_sils.destroy(gl);
            self.floor_dots.destroy(gl);
            self.floor_rules.destroy(gl);
            self.dim_lines.destroy(gl);
            self.cutoff_slice.destroy(gl);
            self.focus_bracket.destroy(gl);
            gl.delete_program(self.solid_prog);
            gl.delete_program(self.sil_prog);
            gl.delete_program(self.dot_prog);
        }
    }

    /// Builds the scene on the current context `gl`. A failed build deletes every object it made.
    fn new(gl: &Arc<glow::Context>) -> Result<Self, String> {
        let mut made = Made::default();
        // SAFETY: only called from a paint callback, where `gl` is the current context.
        match unsafe { Self::build(gl, &mut made) } {
            Ok(scene) => Ok(scene),
            Err(error) => {
                // SAFETY: every object in `made` was created on `gl` by `build`.
                unsafe { made.delete(gl) };
                Err(error)
            }
        }
    }

    /// The body of [`GlScene::new`]: registers each object it creates in `made`.
    unsafe fn build(gl: &Arc<glow::Context>, made: &mut Made) -> Result<Self, String> {
        use glow::HasContext as _;
        let geom = shared_geometry();

        unsafe {
            let solid_prog = compile_program(gl, made, SOLID_VS, FOG_FS, &[(0, "aPos")])?;
            let solid_u = SolidUniforms {
                model_view: gl.get_uniform_location(solid_prog, "uModelView"),
                proj: gl.get_uniform_location(solid_prog, "uProj"),
                depth_bias: gl.get_uniform_location(solid_prog, "uDepthBias"),
                color: gl.get_uniform_location(solid_prog, "uColor"),
                opacity: gl.get_uniform_location(solid_prog, "uOpacity"),
                fog_color: gl.get_uniform_location(solid_prog, "uFogColor"),
                fog_density: gl.get_uniform_location(solid_prog, "uFogDensity"),
            };

            let sil_prog = compile_program(
                gl,
                made,
                SIL_VS,
                FOG_FS,
                &[(0, "aPos"), (1, "aMid"), (2, "aNormalA"), (3, "aNormalB")],
            )?;
            let sil_u = SilUniforms {
                model: gl.get_uniform_location(sil_prog, "uModel"),
                view: gl.get_uniform_location(sil_prog, "uView"),
                proj: gl.get_uniform_location(sil_prog, "uProj"),
                cam_pos: gl.get_uniform_location(sil_prog, "uCamPos"),
                depth_bias: gl.get_uniform_location(sil_prog, "uDepthBias"),
                color: gl.get_uniform_location(sil_prog, "uColor"),
                opacity: gl.get_uniform_location(sil_prog, "uOpacity"),
                fog_color: gl.get_uniform_location(sil_prog, "uFogColor"),
                fog_density: gl.get_uniform_location(sil_prog, "uFogDensity"),
            };

            let dot_prog = compile_program(gl, made, DOT_VS, DOT_FS, &[(0, "aPos")])?;
            let dot_u = DotUniforms {
                model_view: gl.get_uniform_location(dot_prog, "uModelView"),
                proj: gl.get_uniform_location(dot_prog, "uProj"),
                size: gl.get_uniform_location(dot_prog, "uSize"),
                pixel_ratio: gl.get_uniform_location(dot_prog, "uPixelRatio"),
                color: gl.get_uniform_location(dot_prog, "uColor"),
                opacity: gl.get_uniform_location(dot_prog, "uOpacity"),
            };

            let occluder = upload_indexed(gl, made, &geom.occluder_verts, &geom.occluder_indices)?;
            let lit_accent = upload_indexed(gl, made, &geom.lit_verts, &geom.lit_indices)?;

            let primary_creases = upload_pos_array(gl, made, &geom.primary_creases, glow::STATIC_DRAW)?;
            let control_creases = upload_pos_array(gl, made, &geom.control_creases, glow::STATIC_DRAW)?;
            let detail_creases = upload_pos_array(gl, made, &geom.detail_creases, glow::STATIC_DRAW)?;
            let xray_creases = upload_pos_array(gl, made, &geom.xray_creases, glow::STATIC_DRAW)?;

            let primary_sils = upload_sil_array(gl, made, &geom.primary_sils)?;
            let control_sils = upload_sil_array(gl, made, &geom.control_sils)?;
            let detail_sils = upload_sil_array(gl, made, &geom.detail_sils)?;

            let floor_dots = upload_pos_array(gl, made, &geom.floor_dots, glow::STATIC_DRAW)?;
            let floor_rules = upload_pos_array(gl, made, &geom.floor_rules, glow::STATIC_DRAW)?;
            let dim_lines = upload_pos_array(gl, made, &geom.dim_lines, glow::STATIC_DRAW)?;
            let cutoff_slice =
                upload_pos_array(gl, made, &build_cutoff_slice_vertices(), glow::STATIC_DRAW)?;

            let init_bracket = build_focus_bracket_vertices(2.0, 0.5, 1.0);
            let focus_bracket = upload_pos_array(gl, made, &init_bracket, glow::DYNAMIC_DRAW)?;

            Ok(Self {
                gl: Arc::downgrade(gl),
                solid_prog,
                solid_u,
                sil_prog,
                sil_u,
                dot_prog,
                dot_u,
                occluder,
                lit_accent,
                primary_creases,
                control_creases,
                detail_creases,
                xray_creases,
                primary_sils,
                control_sils,
                detail_sils,
                floor_dots,
                floor_rules,
                dim_lines,
                cutoff_slice,
                focus_bracket,
                msaa: None,
                msaa_failed: false,
            })
        }
    }

    unsafe fn ensure_msaa(&mut self, gl: &glow::Context, width: i32, height: i32) {
        use glow::HasContext as _;
        if self.msaa_failed {
            return;
        }
        if let Some(ref m) = self.msaa
            && m.width == width
            && m.height == height
        {
            return;
        }
        unsafe {
            if let Some(old) = self.msaa.take() {
                gl.delete_framebuffer(old.fbo);
                gl.delete_renderbuffer(old.color_rbo);
                gl.delete_renderbuffer(old.depth_rbo);
            }

            let wanted = if i64::from(width) * i64::from(height) <= MSAA_4X_MAX_PIXELS { 4 } else { 2 };
            let max_samples = gl.get_parameter_i32(glow::MAX_SAMPLES).clamp(0, wanted);
            let Ok(fbo) = gl.create_framebuffer() else {
                self.msaa_failed = true;
                return;
            };
            let Ok(color_rbo) = gl.create_renderbuffer() else {
                gl.delete_framebuffer(fbo);
                self.msaa_failed = true;
                return;
            };
            let Ok(depth_rbo) = gl.create_renderbuffer() else {
                gl.delete_renderbuffer(color_rbo);
                gl.delete_framebuffer(fbo);
                self.msaa_failed = true;
                return;
            };

            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));

            let attach = |samples: i32| -> bool {
                gl.bind_renderbuffer(glow::RENDERBUFFER, Some(color_rbo));
                if samples >= 2 {
                    gl.renderbuffer_storage_multisample(
                        glow::RENDERBUFFER,
                        samples,
                        glow::RGBA8,
                        width,
                        height,
                    );
                } else {
                    gl.renderbuffer_storage(glow::RENDERBUFFER, glow::RGBA8, width, height);
                }
                gl.framebuffer_renderbuffer(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::RENDERBUFFER,
                    Some(color_rbo),
                );

                gl.bind_renderbuffer(glow::RENDERBUFFER, Some(depth_rbo));
                if samples >= 2 {
                    gl.renderbuffer_storage_multisample(
                        glow::RENDERBUFFER,
                        samples,
                        glow::DEPTH_COMPONENT24,
                        width,
                        height,
                    );
                } else {
                    gl.renderbuffer_storage(
                        glow::RENDERBUFFER,
                        glow::DEPTH_COMPONENT24,
                        width,
                        height,
                    );
                }
                gl.framebuffer_renderbuffer(
                    glow::FRAMEBUFFER,
                    glow::DEPTH_ATTACHMENT,
                    glow::RENDERBUFFER,
                    Some(depth_rbo),
                );
                gl.check_framebuffer_status(glow::FRAMEBUFFER) == glow::FRAMEBUFFER_COMPLETE
            };

            let ok = (max_samples >= 2 && attach(max_samples)) || attach(0);
            gl.bind_renderbuffer(glow::RENDERBUFFER, None);

            if ok {
                self.msaa = Some(MsaaTarget {
                    fbo,
                    color_rbo,
                    depth_rbo,
                    width,
                    height,
                });
            } else {
                gl.delete_framebuffer(fbo);
                gl.delete_renderbuffer(color_rbo);
                gl.delete_renderbuffer(depth_rbo);
                self.msaa_failed = true;
            }
        }
    }

    fn render(
        &mut self,
        gl: &glow::Context,
        info: &egui::PaintCallbackInfo,
        target_fbo: Option<glow::Framebuffer>,
        snap: &FrameSnapshot,
    ) {
        use glow::HasContext as _;

        let vp = info.viewport_in_pixels();
        if vp.width_px <= 0 || vp.height_px <= 0 {
            return;
        }
        let w = vp.width_px;
        let h = vp.height_px;

        let aspect = w as f32 / h as f32;
        let proj = mat4_perspective(20.0, aspect, 0.5, 160.0);
        let view = mat4_look_at(snap.cam_pos, snap.look_at, [0.0, 1.0, 0.0]);

        let turntable = mat4_rot_y(snap.turntable_yaw);
        let model_local = mat4_mul(
            &mat4_translate(0.0, snap.hover_y, 0.0),
            &mat4_mul(&mat4_rot_x(snap.tilt_x), &mat4_rot_z(snap.tilt_z)),
        );
        let model = mat4_mul(&turntable, &model_local);
        let mv_root = view;
        let mv_turntable = mat4_mul(&view, &turntable);
        let mv_model = mat4_mul(&view, &model);

        unsafe {
            self.ensure_msaa(gl, w, h);
            let use_msaa = self.msaa.is_some();
            if let Some(ref m) = self.msaa {
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(m.fbo));
                gl.disable(glow::SCISSOR_TEST);
                gl.viewport(0, 0, w, h);
            }

            gl.color_mask(true, true, true, true);
            gl.depth_mask(true);
            gl.disable(glow::CULL_FACE);
            gl.enable(glow::DEPTH_TEST);
            gl.depth_func(glow::LESS);

            if use_msaa {
                gl.clear_color(VOID[0], VOID[1], VOID[2], 1.0);
                gl.clear_depth_f64(1.0);
                gl.clear(glow::COLOR_BUFFER_BIT | glow::DEPTH_BUFFER_BIT);
            } else {
                // Drawn straight into egui's framebuffer: clear the colour too, so the occluder
                // is not a dark silhouette over the panel fill.
                gl.clear_color(VOID[0], VOID[1], VOID[2], 1.0);
                gl.clear_depth_f64(1.0);
                gl.clear(glow::COLOR_BUFFER_BIT | glow::DEPTH_BUFFER_BIT);
            }

            // Pass 1 (opaque): matte VOID depth occluder for true hidden-line removal.
            if snap.show_model {
                gl.disable(glow::BLEND);
                gl.enable(glow::POLYGON_OFFSET_FILL);
                gl.polygon_offset(2.0, 2.5);
                self.bind_solid(gl, &mv_model, &proj, 0.0, VOID, 1.0, 0.0);
                gl.bind_vertex_array(Some(self.occluder.vao));
                gl.draw_elements(
                    glow::TRIANGLES,
                    self.occluder.index_count,
                    glow::UNSIGNED_INT,
                    0,
                );
                gl.disable(glow::POLYGON_OFFSET_FILL);
                gl.polygon_offset(0.0, 0.0);
            }

            // Standard non-premultiplied alpha blending for the lines and accents.
            gl.enable(glow::BLEND);
            gl.blend_equation_separate(glow::FUNC_ADD, glow::FUNC_ADD);
            gl.blend_func_separate(
                glow::SRC_ALPHA,
                glow::ONE_MINUS_SRC_ALPHA,
                glow::ONE,
                glow::ONE_MINUS_SRC_ALPHA,
            );
            gl.depth_mask(false);

            // Pass 2: drafting floor dot-matrix, datum rules and the rotating dimension lines.
            if snap.floor_alpha > 0.001 {
                gl.depth_func(glow::LESS);

                let dpr = info.pixels_per_point.clamp(0.5, 4.0);
                gl.enable(glow::PROGRAM_POINT_SIZE);
                gl.use_program(Some(self.dot_prog));
                gl.uniform_matrix_4_f32_slice(self.dot_u.model_view.as_ref(), false, &mv_root);
                gl.uniform_matrix_4_f32_slice(self.dot_u.proj.as_ref(), false, &proj);
                gl.uniform_1_f32(self.dot_u.size.as_ref(), 2.2);
                gl.uniform_1_f32(self.dot_u.pixel_ratio.as_ref(), dpr);
                gl.uniform_3_f32_slice(self.dot_u.color.as_ref(), &INK_SEC);
                gl.uniform_1_f32(self.dot_u.opacity.as_ref(), snap.floor_alpha * 1.15);
                gl.bind_vertex_array(Some(self.floor_dots.vao));
                gl.draw_arrays(glow::POINTS, 0, self.floor_dots.vert_count);
                gl.disable(glow::PROGRAM_POINT_SIZE);

                self.bind_solid(
                    gl,
                    &mv_root,
                    &proj,
                    0.0,
                    HAIRLINE_HI,
                    snap.floor_alpha * 1.3,
                    FOG_DENSITY,
                );
                gl.bind_vertex_array(Some(self.floor_rules.vao));
                gl.draw_arrays(glow::LINES, 0, self.floor_rules.vert_count);

                self.bind_solid(
                    gl,
                    &mv_turntable,
                    &proj,
                    0.0,
                    INK_MUTED,
                    snap.floor_alpha * 1.4,
                    FOG_DENSITY,
                );
                gl.bind_vertex_array(Some(self.dim_lines.vao));
                gl.draw_arrays(glow::LINES, 0, self.dim_lines.vert_count);
            }

            // Pass 3: faint X-ray hint through the chassis body and side cheeks.
            if snap.xray_alpha > 0.001 {
                gl.depth_func(glow::GREATER);
                self.bind_solid(
                    gl,
                    &mv_model,
                    &proj,
                    0.0,
                    INK_MUTED,
                    snap.xray_alpha,
                    FOG_DENSITY,
                );
                gl.bind_vertex_array(Some(self.xray_creases.vao));
                gl.draw_arrays(glow::LINES, 0, self.xray_creases.vert_count);
            }

            // Pass 4: welded creases and GPU view-dependent silhouettes.
            gl.depth_func(glow::LEQUAL);
            if snap.primary_alpha > 0.001 {
                self.bind_solid(
                    gl,
                    &mv_model,
                    &proj,
                    0.0012,
                    INK_PRIMARY,
                    snap.primary_alpha,
                    FOG_DENSITY,
                );
                gl.bind_vertex_array(Some(self.primary_creases.vao));
                gl.draw_arrays(glow::LINES, 0, self.primary_creases.vert_count);
            }
            if snap.control_alpha > 0.001 {
                self.bind_solid(
                    gl,
                    &mv_model,
                    &proj,
                    0.0014,
                    INK,
                    snap.control_alpha,
                    FOG_DENSITY,
                );
                gl.bind_vertex_array(Some(self.control_creases.vao));
                gl.draw_arrays(glow::LINES, 0, self.control_creases.vert_count);
            }
            if snap.detail_alpha > 0.001 {
                self.bind_solid(
                    gl,
                    &mv_model,
                    &proj,
                    0.0011,
                    INK_DETAIL,
                    snap.detail_alpha,
                    FOG_DENSITY,
                );
                gl.bind_vertex_array(Some(self.detail_creases.vao));
                gl.draw_arrays(glow::LINES, 0, self.detail_creases.vert_count);
            }

            // View-dependent silhouettes: the vertical sides of knobs, handles and buttons.
            if snap.primary_alpha > 0.001 && self.primary_sils.vert_count > 0 {
                self.bind_sil(
                    gl,
                    &model,
                    &view,
                    &proj,
                    snap.cam_pos,
                    0.0018,
                    INK_PRIMARY,
                    snap.primary_alpha,
                );
                gl.bind_vertex_array(Some(self.primary_sils.vao));
                gl.draw_arrays(glow::LINES, 0, self.primary_sils.vert_count);
            }
            if snap.control_alpha > 0.001 && self.control_sils.vert_count > 0 {
                self.bind_sil(
                    gl,
                    &model,
                    &view,
                    &proj,
                    snap.cam_pos,
                    0.0020,
                    INK,
                    snap.control_alpha,
                );
                gl.bind_vertex_array(Some(self.control_sils.vao));
                gl.draw_arrays(glow::LINES, 0, self.control_sils.vert_count);
            }
            if snap.detail_alpha > 0.001 && self.detail_sils.vert_count > 0 {
                self.bind_sil(
                    gl,
                    &model,
                    &view,
                    &proj,
                    snap.cam_pos,
                    0.0015,
                    INK_DETAIL,
                    snap.detail_alpha,
                );
                gl.bind_vertex_array(Some(self.detail_sils.vao));
                gl.draw_arrays(glow::LINES, 0, self.detail_sils.vert_count);
            }

            // Pass 5: the filter cutoff slice, flush with the faceplate tilt.
            if snap.cutoff_slice_alpha > 0.01 {
                let slice_mv = mat4_mul(
                    &mv_turntable,
                    &mat4_mul(
                        &mat4_translate(
                            snap.cutoff_pos[0],
                            snap.cutoff_pos[1],
                            snap.cutoff_pos[2],
                        ),
                        &mat4_rot_x(PANEL_TILT_RAD),
                    ),
                );
                self.bind_solid(
                    gl,
                    &slice_mv,
                    &proj,
                    0.0,
                    ACCENT,
                    snap.cutoff_slice_alpha,
                    FOG_DENSITY,
                );
                gl.bind_vertex_array(Some(self.cutoff_slice.vao));
                gl.draw_arrays(glow::LINES, 0, self.cutoff_slice.vert_count);
            }

            // Pass 6: lit pill rims and MIDI LED, pulsing with the tempo.
            if snap.lit_accent_alpha > 0.005 {
                gl.depth_func(glow::LESS);
                gl.enable(glow::POLYGON_OFFSET_FILL);
                gl.polygon_offset(-1.5, -1.5);

                self.bind_solid(
                    gl,
                    &mv_model,
                    &proj,
                    0.0,
                    ACCENT,
                    snap.lit_accent_alpha,
                    FOG_DENSITY,
                );
                gl.bind_vertex_array(Some(self.lit_accent.vao));
                gl.draw_elements(
                    glow::TRIANGLES,
                    self.lit_accent.index_count,
                    glow::UNSIGNED_INT,
                    0,
                );

                gl.disable(glow::POLYGON_OFFSET_FILL);
                gl.polygon_offset(0.0, 0.0);
            }

            // Pass 7: focus bracket round the hardware of the active page.
            if snap.focus_bracket_alpha > 0.01 {
                let verts = build_focus_bracket_vertices(
                    snap.focus.w,
                    snap.focus.h,
                    snap.focus.d,
                );
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.focus_bracket.vbo));
                gl.buffer_sub_data_u8_slice(glow::ARRAY_BUFFER, 0, slice_as_bytes(&verts));

                let focus_mv = mat4_mul(
                    &mv_model,
                    &mat4_mul(
                        &mat4_translate(snap.focus.x, snap.focus.y, snap.focus.z),
                        &mat4_rot_x(snap.focus.tilt_x),
                    ),
                );
                gl.depth_func(glow::LEQUAL);
                self.bind_solid(
                    gl,
                    &focus_mv,
                    &proj,
                    0.0,
                    ACCENT,
                    snap.focus_bracket_alpha,
                    FOG_DENSITY,
                );
                gl.bind_vertex_array(Some(self.focus_bracket.vao));
                gl.draw_arrays(glow::LINES, 0, self.focus_bracket.vert_count);
            }

            // Resolve the MSAA offscreen FBO into egui's active draw framebuffer.
            if let Some(ref m) = self.msaa {
                let clip = info.clip_rect_in_pixels();
                gl.enable(glow::SCISSOR_TEST);
                gl.scissor(
                    clip.left_px,
                    clip.from_bottom_px,
                    clip.width_px,
                    clip.height_px,
                );
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(m.fbo));
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, target_fbo);
                gl.blit_framebuffer(
                    0,
                    0,
                    w,
                    h,
                    vp.left_px,
                    vp.from_bottom_px,
                    vp.left_px + w,
                    vp.from_bottom_px + h,
                    glow::COLOR_BUFFER_BIT,
                    glow::NEAREST,
                );
                gl.bind_framebuffer(glow::FRAMEBUFFER, target_fbo);
            }

            // Restore clean GL state before returning control to egui_glow.
            gl.depth_mask(false);
            gl.depth_func(glow::LESS);
            gl.disable(glow::DEPTH_TEST);
            gl.disable(glow::POLYGON_OFFSET_FILL);
            gl.disable(glow::PROGRAM_POINT_SIZE);
            gl.bind_vertex_array(None);
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
            gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, None);
            gl.use_program(None);
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn bind_solid(
        &self,
        gl: &glow::Context,
        mv: &Mat4,
        proj: &Mat4,
        depth_bias: f32,
        color: [f32; 3],
        opacity: f32,
        fog_density: f32,
    ) {
        use glow::HasContext as _;
        unsafe {
            gl.use_program(Some(self.solid_prog));
            gl.uniform_matrix_4_f32_slice(self.solid_u.model_view.as_ref(), false, mv);
            gl.uniform_matrix_4_f32_slice(self.solid_u.proj.as_ref(), false, proj);
            gl.uniform_1_f32(self.solid_u.depth_bias.as_ref(), depth_bias);
            gl.uniform_3_f32_slice(self.solid_u.color.as_ref(), &color);
            gl.uniform_1_f32(self.solid_u.opacity.as_ref(), opacity);
            gl.uniform_3_f32_slice(self.solid_u.fog_color.as_ref(), &VOID);
            gl.uniform_1_f32(self.solid_u.fog_density.as_ref(), fog_density);
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn bind_sil(
        &self,
        gl: &glow::Context,
        model: &Mat4,
        view: &Mat4,
        proj: &Mat4,
        cam_pos: [f32; 3],
        depth_bias: f32,
        color: [f32; 3],
        opacity: f32,
    ) {
        use glow::HasContext as _;
        unsafe {
            gl.use_program(Some(self.sil_prog));
            gl.uniform_matrix_4_f32_slice(self.sil_u.model.as_ref(), false, model);
            gl.uniform_matrix_4_f32_slice(self.sil_u.view.as_ref(), false, view);
            gl.uniform_matrix_4_f32_slice(self.sil_u.proj.as_ref(), false, proj);
            gl.uniform_3_f32_slice(self.sil_u.cam_pos.as_ref(), &cam_pos);
            gl.uniform_1_f32(self.sil_u.depth_bias.as_ref(), depth_bias);
            gl.uniform_3_f32_slice(self.sil_u.color.as_ref(), &color);
            gl.uniform_1_f32(self.sil_u.opacity.as_ref(), opacity);
            gl.uniform_3_f32_slice(self.sil_u.fog_color.as_ref(), &VOID);
            gl.uniform_1_f32(self.sil_u.fog_density.as_ref(), FOG_DENSITY);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mesh names of `assets/xt_cad.glb`, the parts the palette and the edge rules name.
    const XT_MESH_NAMES: [&str; 38] = [
        "chassis_body",
        "chrome_handles",
        "front_faceplate",
        "front_led_midi_lit",
        "front_leds_off",
        "front_pccard_slot",
        "front_phantom_switch",
        "front_phones_jack",
        "front_power_switch",
        "front_silver_rails",
        "front_usb_port",
        "front_xlr_body",
        "front_xlr_metal",
        "knob_pointers",
        "knobs_black",
        "lcd_bezel",
        "lcd_glass",
        "lcd_screen",
        "pill_buttons",
        "pill_rims_lit",
        "pill_rims_off",
        "rack_ears",
        "rear_ac_housing",
        "rear_ac_prongs",
        "rear_analog_contacts",
        "rear_analog_jacks",
        "rear_coax_metal",
        "rear_coax_rings",
        "rear_io_plate",
        "rear_midi_housings",
        "rear_midi_pins",
        "rear_optical_ports",
        "rear_screws",
        "rear_upper_plate",
        "rubber_feet",
        "side_cheeks",
        "side_pivot_bolts",
        "top_silver_deck",
    ];

    #[test]
    fn xt_glb_parses_into_38_named_meshes() {
        let meshes = parse_glb(XT_GLB);
        assert_eq!(meshes.len(), 38);
        let names: Vec<&str> = meshes.iter().map(|m| m.name.as_str()).collect();
        for expected in XT_MESH_NAMES {
            assert!(names.contains(&expected), "missing mesh {expected}");
        }
        assert!(meshes.iter().all(|m| !m.indices.is_empty()));
    }

    #[test]
    fn xt_glb_extracts_all_blueprint_layers() {
        let g = shared_geometry();
        // Solid occluder covers the main hardware (knobs, buttons, chassis, jacks, etc.).
        assert!(g.occluder_indices.len() / 3 > 20_000);
        // Lit accents: pill rims and the MIDI LED.
        assert!(!g.lit_indices.is_empty());
        // Welded creases and GPU view-dependent silhouettes are all populated.
        assert!(g.primary_creases.len() > 200);
        assert!(g.control_creases.len() > 500);
        assert!(g.detail_creases.len() > 500);
        assert!(!g.xray_creases.is_empty());
        assert!(g.primary_sils.len() > 500);
        assert!(g.control_sils.len() > 2_000);
        assert!(g.detail_sils.len() > 2_000);
        // Stage geometry.
        assert_eq!(g.floor_dots.len(), 25 * 15);
        assert_eq!(build_cutoff_slice_vertices().len(), 8);
        assert_eq!(g.dim_lines.len(), 20);
    }

    #[test]
    fn knobs_and_chrome_handles_have_crease_and_silhouette_lines() {
        let meshes = parse_glb(XT_GLB);
        for name in ["knobs_black", "chrome_handles"] {
            let mesh = meshes
                .iter()
                .find(|m| m.name == name)
                .expect("mesh present");
            let mut creases = Vec::new();
            let mut sils = Vec::new();
            extract_blueprint_edges(
                &mesh.positions,
                &mesh.indices,
                crease_threshold_deg(name),
                [0.0; 3],
                &mut creases,
                &mut sils,
                None,
            );
            assert!(!creases.is_empty(), "{name}: no crease lines");
            assert!(!sils.is_empty(), "{name}: no silhouette lines");
        }
    }

    #[test]
    fn every_view_has_a_preset_and_only_home_lacks_a_focus_box() {
        assert_eq!(BgView::ALL.len(), 9);
        for view in BgView::ALL {
            let preset = view_preset(view);
            assert!(preset.cam_pos.iter().all(|v| v.is_finite()));
            assert_eq!(
                preset.focus_box.is_none(),
                view == BgView::Home,
                "{view:?} focus box"
            );
        }
    }

    #[test]
    fn the_callback_is_the_same_one_until_the_scene_moves() {
        let mut bg = Bg3d::new(true);
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(8.0, 6.0));
        let first = bg.realtime_callback(rect);
        // As if the step had just been made, however slow this test runs.
        bg.last_instant = Some(Instant::now() + Duration::from_secs(60));
        assert!(bg.realtime_callback(rect) == first, "between two steps");
        let wider = rect.expand(1.0);
        assert!(bg.realtime_callback(wider) != first, "another place");
        let shown = bg.realtime_callback(wider);
        bg.last_instant = Instant::now().checked_sub(FRAME_TIME);
        let time = bg.time;
        assert!(bg.realtime_callback(wider) != shown, "after a step");
        assert!(bg.time > time, "the scene moved");
    }

    #[test]
    fn simulation_converges_across_views_and_toggle() {
        let mut bg = Bg3d::new(true);
        assert!(bg.is_visible());
        assert!(bg.needs_repaint());

        // Switch to FILTER and move the cutoff to the top of its travel.
        bg.set_view(BgView::Filter);
        bg.set_params(BgParams {
            cutoff: 1.0,
            ..BgParams::default()
        });
        for _ in 0..200 {
            bg.step(0.016);
        }
        let snap = bg.snapshot();
        assert!((snap.cam_pos[0] - 5.4).abs() < 0.05);
        assert!((snap.look_at[0] - 2.38).abs() < 0.05);
        let shown = IntensityValues::subtle().accent_alpha * 0.5;
        assert!(snap.cutoff_slice_alpha > shown);
        assert!(snap.focus_bracket_alpha > shown);
        assert!((snap.cutoff_pos[0] - CUTOFF_X_MAX).abs() < 0.05);

        // Disabling stops rendering and repaints at once, with nothing allocated.
        bg.set_enabled(false);
        assert!(!bg.is_visible());
        assert!(!bg.needs_repaint());
        assert!(!bg.has_gl_resources());
    }

    #[test]
    fn a_failed_gl_scene_hides_the_background() {
        let mut bg = Bg3d::new(true);
        assert!(bg.is_visible() && bg.needs_repaint());

        bg.fail_gl_for_test();
        assert!(!bg.is_visible() && !bg.needs_repaint());

        // Switching the background off and on again does not retry the failed scene.
        bg.set_enabled(false);
        bg.set_enabled(true);
        assert!(!bg.is_visible() && !bg.needs_repaint());
    }

    #[test]
    fn focus_bracket_has_24_corner_arms() {
        let verts = build_focus_bracket_vertices(2.86, 0.58, 0.78);
        assert_eq!(verts.len(), 48);
        // Every arm end lies inside the box.
        for v in verts {
            assert!(v.0[0].abs() <= 1.43 + 1e-5);
            assert!(v.0[1].abs() <= 0.29 + 1e-5);
            assert!(v.0[2].abs() <= 0.39 + 1e-5);
        }
    }

    #[test]
    fn mat4_identity_and_perspective_are_finite() {
        let p = mat4_perspective(20.0, 1280.0 / 960.0, 0.5, 160.0);
        let v = mat4_look_at([9.8, 7.6, 22.8], [0.0, -0.1, 0.0], [0.0, 1.0, 0.0]);
        let mv = mat4_mul(&v, &MAT4_IDENTITY);
        assert!(p.iter().all(|x| x.is_finite()));
        assert!(mv.iter().all(|x| x.is_finite()));
    }

    #[test]
    fn the_opacity_scales_every_layer_from_todays_look() {
        let mut bg = Bg3d::new(true);
        let alphas = |bg: &Bg3d| {
            let s = bg.snapshot();
            [s.primary_alpha, s.control_alpha, s.detail_alpha, s.floor_alpha]
        };
        let today = alphas(&bg);
        bg.set_opacity(DEFAULT_OPACITY);
        assert_eq!(alphas(&bg), today, "the default changes nothing");
        bg.set_opacity(DEFAULT_OPACITY * 2.0);
        for (now, was) in alphas(&bg).into_iter().zip(today) {
            assert!((now - was * 2.0).abs() < 1e-5, "{now} is not twice {was}");
        }
        bg.set_opacity(1.0);
        assert!(alphas(&bg).into_iter().all(|a| a <= 1.0));
        bg.set_opacity(0.0);
        assert_eq!(alphas(&bg), [0.0; 4]);
    }
}
