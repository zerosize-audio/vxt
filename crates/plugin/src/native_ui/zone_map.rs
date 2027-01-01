//! The MAP overlay: the patch's 16 zones on one keyboard. Each zone is a lane with a bar over the keys
//! it covers, its key range in note names and what it plays; a 128-key keyboard under the lanes shows
//! the same keys. A click on a lane, on its bar or on a key makes that zone the active one; a click on a
//! wave's name also opens the wave's list over the map. No split changes here.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "zone keys are 0..=127 and lanes are small indices into the overlay's geometry"
)]

use nih_plug_egui::egui::{self, Align2, CornerRadius, Key, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};
use vxt_engine::synth_state::{OscState, SynthCatalog};
use zerosize_ui::{Icon, Type, metrics, paint_tracked};

use super::card::note_name;
use super::page_home::osc_type_name;
use super::theme::{self, with_alpha};
use super::{ActivePicker, NativeUiState};

/// Zones in a patch.
const ZONES: usize = 16;
/// Keys on the synth's keyboard: MIDI notes `0..=127`.
const KEYS: usize = 128;

/// Geometry of the overlay: the header and close button, the lanes and the keyboard.
const HEADER_H: f32 = 56.0;
const PAD: f32 = metrics::SPACE_6;
const GAP: f32 = metrics::SPACE_3;
const CLOSE_W: f32 = 40.0;
/// The column of zone labels (`Z01`) at the left of the lanes.
const LABEL_W: f32 = 56.0;
/// The columns right of the keyboard: the waves of oscillators 1 and 2, then the zone's range.
const WAVE_W: f32 = 128.0;
const RANGE_W: f32 = 104.0;
const RIGHT_W: f32 = 2.0 * WAVE_W + RANGE_W + 2.0 * GAP;
/// The space beside a wave's name in its cell.
const NAME_PAD: f32 = 6.0;
/// One lane, and the bar over its keys.
const LANE_H: f32 = 30.0;
const BAR_H: f32 = 10.0;
/// The keyboard's height, and the black keys' height and width as shares of a key cell.
const KEYS_H: f32 = 84.0;
const BLACK_H: f32 = 0.6;
const BLACK_W: f32 = 0.8;

/// The keys each zone plays, as inclusive `(lowest, highest)` pairs, `None` for a zone with no keys.
/// The synth plays a key in the first zone whose top key is at or above it, so zone `z` covers the keys
/// above the highest top before it, up to its own top. A split below an earlier one, or after a zone
/// that reached key 127, leaves its zone with no keys.
#[must_use]
pub(crate) fn zone_keys(splits: &[u8; 15]) -> [Option<(u8, u8)>; ZONES] {
    let mut out = [None; ZONES];
    // The highest key covered so far; zone 15's top is key 127, which is not stored.
    let mut reached: i32 = -1;
    for (z, slot) in out.iter_mut().enumerate() {
        let top = i32::from(splits.get(z).copied().unwrap_or(127).min(127));
        if top > reached {
            *slot = Some(((reached + 1) as u8, top as u8));
            reached = top;
        }
    }
    out
}

/// The zone that plays each key, from the ranges [`zone_keys`] gives.
fn owners(ranges: &[Option<(u8, u8)>; ZONES]) -> [u8; KEYS] {
    let mut owner = [0u8; KEYS];
    for (z, range) in ranges.iter().enumerate() {
        if let Some((lo, hi)) = *range {
            for k in lo..=hi {
                owner[usize::from(k)] = z as u8;
            }
        }
    }
    owner
}

/// Whether key `k` is a black key (C#, D#, F#, G#, A#).
fn is_black(k: usize) -> bool {
    matches!(k % 12, 1 | 3 | 6 | 8 | 10)
}

/// Where the overlay's parts sit on the body the page draws in.
#[derive(Clone, Copy)]
pub(crate) struct Geometry {
    body: Rect,
    modal: Rect,
    header: Rect,
    close: Rect,
    inner: Rect,
    lanes_top: f32,
    keys_top: f32,
    key_x0: f32,
    key_w: f32,
}

impl Geometry {
    /// The overlay over `body`, inset as the picker's dialog is.
    pub(crate) fn new(body: Rect) -> Self {
        let modal = body.shrink2(Vec2::new(48.0, 26.0));
        let header = Rect::from_min_size(modal.min, Vec2::new(modal.width(), HEADER_H));
        let close = Rect::from_center_size(
            Pos2::new(header.right() - PAD - CLOSE_W / 2.0, header.center().y),
            Vec2::new(CLOSE_W, metrics::BUTTON_H),
        );
        let inner = Rect::from_min_max(
            Pos2::new(modal.left() + PAD, header.bottom() + GAP),
            Pos2::new(modal.right() - PAD, modal.bottom() - PAD),
        );
        let lanes_top = inner.top();
        let keys_top = lanes_top + ZONES as f32 * LANE_H + 3.0 * GAP;
        let key_x0 = inner.left() + LABEL_W;
        let key_w = (inner.right() - RIGHT_W - key_x0) / KEYS as f32;
        Self { body, modal, header, close, inner, lanes_top, keys_top, key_x0, key_w }
    }

    pub(crate) fn modal(&self) -> Rect {
        self.modal
    }

    pub(crate) fn close(&self) -> Rect {
        self.close
    }

    /// The whole row of zone `z`, from its label to its range.
    pub(crate) fn lane(&self, z: usize) -> Rect {
        Rect::from_min_size(Pos2::new(self.inner.left(), self.lanes_top + z as f32 * LANE_H), Vec2::new(self.inner.width(), LANE_H))
    }

    /// The cell of key `k` on the keyboard.
    pub(crate) fn key(&self, k: usize) -> Rect {
        Rect::from_min_size(Pos2::new(self.key_x(k), self.keys_top), Vec2::new(self.key_w, KEYS_H))
    }

    /// The left edge of key `k`, which is also where the bars of the lanes start.
    fn key_x(&self, k: usize) -> f32 {
        self.key_x0 + k as f32 * self.key_w
    }

    fn lanes_bottom(&self) -> f32 {
        self.lanes_top + ZONES as f32 * LANE_H
    }

    /// The cell of a wave's name in the lane of zone `z`.
    pub(crate) fn wave(&self, z: usize, osc2: bool) -> Rect {
        let x = self.inner.right() - RIGHT_W + GAP + if osc2 { WAVE_W } else { 0.0 };
        Rect::from_min_size(Pos2::new(x, self.lane(z).top()), Vec2::new(WAVE_W, LANE_H))
    }
}

/// What the user asked for in the overlay this frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    Close,
    Zone(u8),
    /// Choose the wave of an oscillator of a zone.
    Wave { zone: u8, picker: ActivePicker },
}

/// Draw the MAP overlay over `body` in a layer above the page, and act on what the user did in it.
pub(super) fn draw_zone_map(ui: &mut egui::Ui, body: Rect, state: &mut NativeUiState, catalog: Option<&SynthCatalog>) {
    let geo = Geometry::new(body);
    let pick = egui::Area::new(ui.scope_id().with("zone_map_layer"))
        .order(egui::Order::Foreground)
        .fixed_pos(body.min)
        .movable(false)
        .show(ui.ctx(), |ui| {
            // The area is what egui hit-tests the pointer against: it must cover the body, or the
            // pointer counts as over the page below (as in the picker).
            ui.expand_to_include_rect(body);
            let mut layer = ui.new_child(egui::UiBuilder::new().max_rect(body));
            layer.set_clip_rect(body);
            map_layer(&mut layer, geo, state, catalog)
        })
        .inner;
    match pick {
        Some(Pick::Close) => state.zone_map = false,
        Some(Pick::Zone(z)) => state.select_zone(z),
        Some(Pick::Wave { zone, picker }) => {
            state.select_zone(zone);
            // The list works on the active zone, which does not change while a random patch is written.
            if state.active_zone == zone {
                state.open_picker(picker);
                // The map stays open under the list and shows again once it closes.
                state.zone_map = true;
            }
        }
        None => {}
    }
}

/// Paint and handle the overlay inside its layer.
fn map_layer(ui: &mut egui::Ui, geo: Geometry, state: &NativeUiState, catalog: Option<&SynthCatalog>) -> Option<Pick> {
    let scope = ui.scope_id();
    // The scrim takes the pointer over the whole body. The dialog's widgets are registered after it,
    // so they win inside the dialog.
    let scrim = ui.interact(geo.body, scope.with("zone_map_scrim"), Sense::click_and_drag());
    let painter = ui.painter().clone();
    painter.rect_filled(geo.body, CornerRadius::ZERO, with_alpha(theme::VOID, 220));
    painter.rect_filled(geo.modal(), CornerRadius::same(4), theme::CARD);
    painter.rect_stroke(geo.modal(), CornerRadius::same(2), Stroke::new(1.0_f32, theme::HAIRLINE_HI), StrokeKind::Inside);
    painter.rect_filled(geo.header, CornerRadius::same(3), theme::CARD_HEADER);
    let title = paint_tracked(&painter, Pos2::new(geo.header.left() + PAD, geo.header.center().y), Align2::LEFT_CENTER, "ZONES", Type::BUTTON, theme::INK);

    let close_resp = ui.interact(geo.close(), scope.with("zone_map_close"), Sense::click());
    let close_color = if close_resp.hovered() { theme::INK } else { theme::INK_SEC };
    Icon::Close.paint(&painter, geo.close().center(), close_color);
    let click_in_dialog = scrim.interact_pointer_pos().is_some_and(|p| geo.modal().contains(p));
    let escape = ui.input(|i| i.key_pressed(Key::Escape));
    if close_resp.clicked() || (scrim.clicked() && !click_in_dialog) || escape {
        return Some(Pick::Close);
    }

    let ranges = zone_keys(&state.local.zone_splits);
    let owner = owners(&ranges);
    let active = usize::from(state.active_zone);
    let mut pick = None;

    // A faint line at each C, through the lanes; the bars are drawn over them.
    for c in (0..KEYS).step_by(12) {
        let x = geo.key_x(c);
        painter.line_segment([Pos2::new(x, geo.lanes_top), Pos2::new(x, geo.lanes_bottom())], Stroke::new(1.0_f32, theme::GRID));
    }

    for osc2 in [false, true] {
        let at = Pos2::new(geo.wave(0, osc2).left() + NAME_PAD, geo.header.center().y);
        let _ = paint_tracked(&painter, at, Align2::LEFT_CENTER, if osc2 { "OSC 2" } else { "OSC 1" }, Type::CAPTION, theme::INK_SEC);
    }

    for (z, range) in ranges.iter().enumerate() {
        let row = geo.lane(z);
        let resp = ui.interact(row, scope.with(("zone_lane", z)), Sense::click());
        // The names are registered after the lane, so they take the pointer from it.
        let zone = &state.local.zones[z];
        let names = [(&zone.osc1, false), (&zone.osc2, true)].map(|(osc, osc2)| {
            let picker = wave_picker(osc, osc2);
            let cell = geo.wave(z, osc2);
            (osc, cell, picker.map(|p| (p, ui.interact(cell, scope.with(("zone_wave", z, osc2)), Sense::click()))))
        });
        if resp.hovered() || names.iter().any(|(_, _, name)| name.as_ref().is_some_and(|(_, r)| r.hovered())) {
            painter.rect_filled(row, CornerRadius::same(2), theme::HOVER);
        }
        if resp.clicked() {
            pick = Some(Pick::Zone(z as u8));
        }
        let on = z == active;
        let mid = row.center().y;
        let (label_ink, text_ink) = if on {
            (theme::ACCENT, theme::INK)
        } else if range.is_some() {
            (theme::INK_SEC, theme::INK_SEC)
        } else {
            (theme::INK_MUTED, theme::INK_MUTED)
        };
        let _ = paint_tracked(&painter, Pos2::new(row.left(), mid), Align2::LEFT_CENTER, &format!("Z{:02}", z + 1), Type::CAPTION, label_ink);
        match *range {
            Some((lo, hi)) => {
                let bar = Rect::from_min_max(
                    Pos2::new(geo.key_x(usize::from(lo)), mid - BAR_H / 2.0),
                    Pos2::new(geo.key_x(usize::from(hi) + 1), mid + BAR_H / 2.0),
                );
                painter.rect_filled(bar, CornerRadius::ZERO, if on { theme::ACCENT } else { theme::INK_MUTED });
                let text = format!("{} – {}", note_name(i32::from(lo)), note_name(i32::from(hi)));
                let _ = paint_tracked(&painter, Pos2::new(geo.inner.right(), mid), Align2::RIGHT_CENTER, &text, Type::CAPTION, text_ink);
            }
            None => {
                let _ = paint_tracked(&painter, Pos2::new(geo.inner.right(), mid), Align2::RIGHT_CENTER, "NO KEYS", Type::CAPTION, theme::INK_MUTED);
            }
        }
        for (osc, cell, name) in names {
            let mut ink = if osc.sw { text_ink } else { theme::INK_MUTED };
            if let Some((picker, resp)) = name {
                if resp.hovered() {
                    painter.rect_stroke(cell.shrink2(Vec2::new(0.0, 3.0)), CornerRadius::same(2), Stroke::new(1.0_f32, theme::HAIRLINE_HI), StrokeKind::Inside);
                    ink = theme::INK;
                }
                if resp.clicked() {
                    pick = Some(Pick::Wave { zone: z as u8, picker });
                }
            }
            let shown = zerosize_ui::text::ellipsize(&painter, Type::CAPTION, &wave_text(osc, catalog), cell.width() - 2.0 * NAME_PAD);
            let _ = paint_tracked(&painter, Pos2::new(cell.left() + NAME_PAD, mid), Align2::LEFT_CENTER, &shown, Type::CAPTION, ink);
        }
    }

    // The keyboard: every key is a cell, and a click on a cell selects the zone that plays its key.
    // White keys are painted in their cells, the black keys over them once every cell is known.
    let mut hover_key = None;
    for k in 0..KEYS {
        let cell = geo.key(k);
        let resp = ui.interact(cell, scope.with(("zone_key", k)), Sense::click());
        if resp.hovered() {
            hover_key = Some(k);
        }
        if resp.clicked() {
            pick = Some(Pick::Zone(owner[k]));
        }
        if !is_black(k) {
            let fill = if resp.hovered() {
                theme::INK
            } else if usize::from(owner[k]) == active {
                theme::ACCENT
            } else {
                theme::INK_SEC
            };
            // A white key reaches under the black keys beside it, to the middle of their cells.
            let half = |beside: bool| if beside { geo.key_w / 2.0 } else { 0.0 };
            let left = cell.left() - half(k > 0 && is_black(k - 1)) + 0.5;
            let right = cell.right() + half(k + 1 < KEYS && is_black(k + 1)) - 0.5;
            painter.rect_filled(Rect::from_x_y_ranges(left..=right, cell.y_range()), CornerRadius::ZERO, fill);
        }
    }
    for k in (0..KEYS).filter(|&k| is_black(k)) {
        let cell = geo.key(k);
        let black = Rect::from_center_size(
            Pos2::new(cell.center().x, cell.top() + KEYS_H * BLACK_H / 2.0),
            Vec2::new(geo.key_w * BLACK_W, KEYS_H * BLACK_H),
        );
        let fill = if hover_key == Some(k) { theme::INK_MUTED } else { theme::VOID };
        painter.rect_filled(black, CornerRadius::ZERO, fill);
    }
    for c in (0..KEYS).step_by(12) {
        let _ = paint_tracked(
            &painter,
            Pos2::new(geo.key_x(c) + 2.0, geo.keys_top + KEYS_H + 12.0),
            Align2::LEFT_CENTER,
            &note_name(c as i32),
            Type::SUBLABEL,
            theme::INK_SEC,
        );
    }

    // The header names the key under the pointer and its zone.
    if let Some(k) = hover_key {
        let text = format!("{} · Z{:02}", note_name(k as i32), owner[k] + 1);
        let _ = paint_tracked(&painter, Pos2::new(title.right() + PAD, geo.header.center().y), Align2::LEFT_CENTER, &text, Type::CAPTION, theme::INK_SEC);
    }
    pick
}

/// What an oscillator plays, as the HOME page's signal path names it; `OFF` when it is off.
fn wave_text(osc: &OscState, catalog: Option<&SynthCatalog>) -> String {
    if osc.sw { osc_type_name(osc, catalog) } else { "OFF".to_owned() }
}

/// The list a click on an oscillator's name opens. An oscillator that is off or plays EXT IN has none.
fn wave_picker(osc: &OscState, osc2: bool) -> Option<ActivePicker> {
    match osc.osc_type {
        _ if !osc.sw => None,
        0 => Some(ActivePicker::AnalogWave { osc2 }),
        1 => Some(ActivePicker::PcmWave { osc2 }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_ui::CANVAS;
    use crate::native_ui::STATUS_H;
    use crate::native_ui::NAV_H;
    use crate::native_ui::tests::sample_state;
    use crate::native_ui::typed::harness::{Screen, texts};
    use nih_plug_egui::egui::{Event, Modifiers};

    /// The body the overlay covers on the canvas: between the status line and the navigation line.
    fn body() -> Rect {
        Rect::from_min_max(Pos2::new(0.0, STATUS_H), Pos2::new(CANVAS.x, CANVAS.y - NAV_H))
    }

    /// Splits with `tops` as the first zones' tops and every later split at key 127.
    fn splits(tops: &[u8]) -> [u8; 15] {
        let mut s = [127u8; 15];
        s[..tops.len()].copy_from_slice(tops);
        s
    }

    #[test]
    fn with_no_splits_set_zone_one_plays_every_key() {
        let ranges = zone_keys(&splits(&[]));
        assert_eq!(ranges[0], Some((0, 127)));
        assert!(ranges[1..].iter().all(Option::is_none), "the zones after it have no keys: {ranges:?}");
    }

    #[test]
    fn two_zones_split_the_keyboard_where_the_split_is() {
        let ranges = zone_keys(&splits(&[59]));
        assert_eq!(ranges[0], Some((0, 59)));
        assert_eq!(ranges[1], Some((60, 127)));
        assert!(ranges[2..].iter().all(Option::is_none));
    }

    #[test]
    fn a_split_below_an_earlier_one_leaves_its_zone_empty() {
        let ranges = zone_keys(&splits(&[60, 30, 100]));
        assert_eq!(ranges[0], Some((0, 60)));
        assert_eq!(ranges[1], None, "30 is below zone 1's reach: no keys");
        assert_eq!(ranges[2], Some((61, 100)));
        assert_eq!(ranges[3], Some((101, 127)));
        assert!(ranges[4..].iter().all(Option::is_none));
    }

    #[test]
    fn a_split_after_a_zone_that_reached_127_leaves_the_rest_empty() {
        let ranges = zone_keys(&splits(&[127, 50]));
        assert_eq!(ranges[0], Some((0, 127)));
        assert!(ranges[1..].iter().all(Option::is_none), "{ranges:?}");
    }

    #[test]
    fn sixteen_zones_cover_the_keyboard_in_order() {
        let tops: Vec<u8> = (0..15).map(|i| 8 * (i + 1) - 1).collect();
        let ranges = zone_keys(&splits(&tops));
        for (z, range) in ranges.iter().enumerate() {
            let lo = 8 * z as u8;
            assert_eq!(*range, Some((lo, (lo + 7).min(127))), "zone {z}");
        }
    }

    #[test]
    fn a_zone_covers_the_keys_its_neighbours_leave_and_the_owner_agrees() {
        let s = splits(&[12, 12, 47, 90]);
        let ranges = zone_keys(&s);
        let owner = owners(&ranges);
        for k in 0..KEYS {
            let first = s.iter().position(|&top| usize::from(top) >= k).unwrap_or(15);
            assert_eq!(usize::from(owner[k]), first, "key {k} plays the first zone whose top is at or above it");
        }
    }

    #[test]
    fn a_wave_is_named_while_its_oscillator_is_on() {
        let (st, catalog) = sample_state();
        let zone = &st.local.zones[0];
        assert_eq!(wave_text(&zone.osc1, Some(&catalog)), "TEST-WAVE-B");
        assert_eq!(wave_text(&zone.osc2, Some(&catalog)), "SUPER-SAW");
        let mut osc = OscState::default();
        assert_eq!((wave_text(&osc, None).as_str(), wave_picker(&osc, false)), ("OFF", None));
        osc.sw = true;
        assert_eq!((wave_text(&osc, None).as_str(), wave_picker(&osc, false)), ("SAW", Some(ActivePicker::AnalogWave { osc2: false })));
        osc.osc_type = 2;
        assert_eq!(wave_picker(&osc, false), None, "EXT IN has no list");
    }

    /// A click at `at` over the overlay: a frame to hover, then the press and the release in their own
    /// frames, as a pointer does. A click in one frame is not seen through the overlay's layer.
    fn press_at(s: &mut Screen, st: &mut NativeUiState, catalog: &SynthCatalog, at: Pos2) {
        let press = |pressed| Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
        frame(s, st, catalog, vec![Event::PointerMoved(at)]);
        frame(s, st, catalog, vec![press(true)]);
        frame(s, st, catalog, vec![press(false)]);
        frame(s, st, catalog, vec![]);
    }

    /// One frame of the whole editor on `s`, with the overlay drawn as [`crate::native_ui::draw`] draws it.
    fn frame(s: &mut Screen, st: &mut NativeUiState, catalog: &SynthCatalog, events: Vec<Event>) {
        s.frame(events, Modifiers::NONE, |ui| {
            let _ = crate::native_ui::draw(ui, Rect::from_min_size(Pos2::ZERO, CANVAS), st, Some(catalog), true, false);
        });
    }

    /// A state with the overlay open and `splits` set, laid out once so its widgets have places.
    fn open_map(splits_: [u8; 15]) -> (NativeUiState, SynthCatalog, Screen) {
        let (mut st, catalog) = sample_state();
        st.local.zone_splits = splits_;
        st.zone_map = true;
        let mut s = Screen::new();
        frame(&mut s, &mut st, &catalog, vec![]);
        (st, catalog, s)
    }

    #[test]
    fn a_click_on_a_lane_selects_its_zone_and_the_map_stays_open() {
        let (mut st, catalog, mut s) = open_map(splits(&[31, 63]));
        let at = Geometry::new(body()).lane(4).center();
        press_at(&mut s, &mut st, &catalog, at);
        assert_eq!(st.active_zone, 4);
        assert!(st.zone_map, "the overlay stays open after a pick");
    }

    /// A name opens its own zone's list over the map; a wave picked there goes to that zone only, and the
    /// map shows again.
    #[test]
    fn a_click_on_a_wave_name_changes_that_zones_wave() {
        for osc2 in [false, true] {
            let (mut st, catalog, mut s) = open_map(splits(&[31, 63]));
            for zone in &mut st.local.zones {
                for osc in [&mut zone.osc1, &mut zone.osc2] {
                    (osc.sw, osc.osc_type, osc.wave_num) = (true, 1, 1);
                }
            }
            frame(&mut s, &mut st, &catalog, vec![]);
            press_at(&mut s, &mut st, &catalog, Geometry::new(body()).wave(2, osc2).center());
            assert_eq!((st.active_zone, st.picker), (2, Some(ActivePicker::PcmWave { osc2 })));
            assert!(st.zone_map, "the map waits under the list");

            let mut actions = Vec::new();
            crate::native_ui::picker::commit(&mut st, &mut actions, ActivePicker::PcmWave { osc2 }, 2);
            assert_eq!(actions.len(), 1, "one write: {actions:?}");
            assert!(st.zone_map && st.picker.is_none());
            let changed: Vec<_> = (0..ZONES)
                .flat_map(|z| [(z, false, st.local.zones[z].osc1.wave_num), (z, true, st.local.zones[z].osc2.wave_num)])
                .filter(|&(.., wave)| wave != 1)
                .collect();
            assert_eq!(changed, [(2, osc2, 2)]);
        }
    }

    /// While a random patch is written the zone stays as it is, so a name opens no list: it would be the
    /// wrong zone's.
    #[test]
    fn a_wave_name_opens_nothing_while_a_random_patch_is_written() {
        let (mut st, catalog, mut s) = open_map(splits(&[31, 63]));
        (st.local.zones[2].osc1.sw, st.local.zones[2].osc1.osc_type) = (true, 1);
        st.start_roll(Some(&catalog), 1);
        assert!(st.is_random_running());
        frame(&mut s, &mut st, &catalog, vec![]);
        press_at(&mut s, &mut st, &catalog, Geometry::new(body()).wave(2, false).center());
        assert_eq!((st.active_zone, st.picker), (0, None));
    }

    /// The map under an open list takes no clicks and no Escape.
    #[test]
    fn the_map_waits_while_a_list_is_open_over_it() {
        let (mut st, catalog, mut s) = open_map(splits(&[31, 63]));
        st.picker = Some(ActivePicker::PcmWave { osc2: false });
        frame(&mut s, &mut st, &catalog, vec![]);
        let esc = Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE };
        frame(&mut s, &mut st, &catalog, vec![esc]);
        press_at(&mut s, &mut st, &catalog, Geometry::new(body()).lane(4).left_center() + Vec2::new(20.0, 0.0));
        assert!(st.zone_map);
        assert_eq!(st.active_zone, 0);
    }

    #[test]
    fn a_click_on_a_key_selects_the_zone_that_plays_it() {
        let (mut st, catalog, mut s) = open_map(splits(&[31, 63]));
        // Key 70 is above zone 1's top (63), so zone 2 plays it.
        let at = Geometry::new(body()).key(70).center();
        press_at(&mut s, &mut st, &catalog, at);
        assert_eq!(st.active_zone, 2);
        assert!(st.zone_map);
    }

    #[test]
    fn a_click_on_a_bar_selects_its_zone() {
        let (mut st, catalog, mut s) = open_map(splits(&[31, 63]));
        let geo = Geometry::new(body());
        // The bar of zone 2 sits at the lane's centre, over keys 64..=127: click over key 100.
        let at = Pos2::new(geo.key(100).center().x, geo.lane(2).center().y);
        press_at(&mut s, &mut st, &catalog, at);
        assert_eq!(st.active_zone, 2);
    }

    #[test]
    fn hovering_a_key_names_it_and_its_zone_in_the_header() {
        let (mut st, catalog, mut s) = open_map(splits(&[31, 63]));
        let at = Geometry::new(body()).key(60).center();
        frame(&mut s, &mut st, &catalog, vec![Event::PointerMoved(at)]);
        let (_, out) = s.frame_output(vec![Event::PointerMoved(at)], Modifiers::NONE, |ui| {
            let _ = crate::native_ui::draw(ui, Rect::from_min_size(Pos2::ZERO, CANVAS), &mut st, Some(&catalog), true, false);
        });
        assert!(texts(&out).iter().any(|t| t == "C4 · Z02"), "key 60 is C4, in zone 2: {:?}", texts(&out));
    }

    #[test]
    fn a_click_outside_the_dialog_closes_the_map() {
        let (mut st, catalog, mut s) = open_map(splits(&[]));
        press_at(&mut s, &mut st, &catalog, Pos2::new(10.0, body().top() + 10.0));
        assert!(!st.zone_map);
    }

    #[test]
    fn a_click_inside_the_dialog_away_from_the_lanes_keeps_it_open() {
        let (mut st, catalog, mut s) = open_map(splits(&[]));
        let modal = Geometry::new(body()).modal();
        let at = Pos2::new(modal.left() + 300.0, modal.top() + 20.0);
        press_at(&mut s, &mut st, &catalog, at);
        assert!(st.zone_map, "a click on the dialog's header is no close");
    }

    #[test]
    fn the_close_button_closes_the_map() {
        let (mut st, catalog, mut s) = open_map(splits(&[]));
        let at = Geometry::new(body()).close().center();
        press_at(&mut s, &mut st, &catalog, at);
        assert!(!st.zone_map);
    }

    #[test]
    fn escape_closes_the_map() {
        let (mut st, catalog, mut s) = open_map(splits(&[]));
        let esc = Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE };
        frame(&mut s, &mut st, &catalog, vec![esc]);
        assert!(!st.zone_map);
    }

    #[test]
    fn the_map_closes_when_the_editor_locks_the_overlays() {
        let (mut st, catalog, mut s) = open_map(splits(&[]));
        st.overlays_locked = true;
        frame(&mut s, &mut st, &catalog, vec![]);
        assert!(!st.zone_map, "SETUP open: the map closes");
    }

    #[test]
    fn a_picker_and_the_map_do_not_open_together() {
        let (mut st, _, _) = open_map(splits(&[]));
        st.open_picker(crate::native_ui::ActivePicker::MfxType);
        assert!(!st.zone_map, "a picker opening closes the map");
        assert!(st.picker.is_some());
    }

    #[test]
    fn the_keyboard_is_128_cells_and_the_lanes_sixteen_rows() {
        let geo = Geometry::new(body());
        assert!(geo.key(127).right() <= geo.wave(0, false).left(), "the keys end before the names");
        assert!(geo.lane(15).bottom() < geo.key(0).top(), "the lanes end above the keyboard");
        assert!(geo.modal().contains_rect(geo.close()));
    }
}
