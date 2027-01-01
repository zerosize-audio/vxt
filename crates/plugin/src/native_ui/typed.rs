//! Typed value entry, from the UI kit (`zerosize_ui::entry`): the text that reads back to a value,
//! and the one shared field that takes it.
//!
//! Double-click a value to type it: the field opens over the value with its text selected (gray,
//! the kit skin's selection), Enter sets the value read from the text, Escape or a click elsewhere
//! cancels. Text that reads nothing turns the field red and keeps it open. The field stays inside
//! the screen. These are thin names over the kit for the editors' own controls.

use nih_plug_egui::egui::{self, Rect};

pub(crate) use zerosize_ui::entry::{NameEntry, alt_clicked, is_open, read};
#[cfg(test)]
pub(crate) use zerosize_ui::entry::{field_rect, open_text};

/// A name or caption that takes a typed value, and for a list name the list too: a double-click opens the
/// field over `at`, the rect of the drawn text, with `shown` as its text. A plain click on a list name
/// opens its list a moment later, unless a second click makes it a double-click.
pub(crate) fn name_entry(
    ui: &mut egui::Ui,
    resp: &egui::Response,
    at: Rect,
    shown: &str,
    read: &dyn Fn(&str) -> Option<i32>,
    list: bool,
) -> NameEntry {
    zerosize_ui::entry::name_entry(ui, resp, at, shown, read, list)
}

/// Draws the shared field over `at` while it is open for `key`, and returns the value Enter read.
/// `open` is the text to open with (the value as displayed) on the double-click frame.
pub(crate) fn entry(
    ui: &mut egui::Ui,
    key: egui::Id,
    open: Option<String>,
    at: Rect,
    read: &dyn Fn(&str) -> Option<i32>,
) -> Option<i32> {
    if let Some(text) = open {
        zerosize_ui::entry::open(ui.ctx(), key, text);
    }
    zerosize_ui::entry::show(ui, key, at, read)
}

/// Test harness: drives egui a frame at a time (the 1280 × 960 canvas, 0.05 s a frame, so two clicks land inside
/// egui's double-click window) and builds the pointer and key events the tests send.
#[cfg(test)]
pub(crate) mod harness {
    use nih_plug_egui::egui::{self, CentralPanel, Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect};

    pub(crate) struct Screen {
        pub(crate) ctx: egui::Context,
        time: f64,
    }

    impl Screen {
        pub(crate) fn new() -> Self {
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::skin::fonts());
            crate::native_ui::theme::SKIN.install(&ctx);
            Self { ctx, time: 0.0 }
        }

        /// One frame with `events`; `draw` draws into the frame's root `Ui` and returns what it sent.
        pub(crate) fn frame<T: Default>(&mut self, events: Vec<Event>, modifiers: Modifiers, draw: impl FnMut(&mut egui::Ui) -> T) -> T {
            self.frame_output(events, modifiers, draw).0
        }

        /// [`Screen::frame`], also returning the frame's output, which holds the shapes it painted.
        pub(crate) fn frame_output<T: Default>(
            &mut self,
            events: Vec<Event>,
            modifiers: Modifiers,
            mut draw: impl FnMut(&mut egui::Ui) -> T,
        ) -> (T, egui::FullOutput) {
            let raw = RawInput {
                time: Some(self.time),
                events: std::iter::once(Event::ModifiersChanged(modifiers)).chain(events).collect(),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS)),
                ..RawInput::default()
            };
            self.time += 0.05;
            let mut sent = T::default();
            let mut out = self.ctx.run_ui(raw, |ui| {
                CentralPanel::default().show(ui, |ui| sent = draw(ui));
            });
            out.textures_delta.clear();
            (sent, out)
        }
    }

    /// The text of every label a frame painted, in paint order.
    pub(crate) fn texts(out: &egui::FullOutput) -> Vec<String> {
        fn walk(shape: &egui::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(t) => texts.push(t.galley.text().to_owned()),
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, texts)),
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for shape in &out.shapes {
            walk(&shape.shape, &mut texts);
        }
        texts
    }

    /// Every label a frame painted that is inside its clip, with the centre of its text.
    pub(crate) fn texts_at(out: &egui::FullOutput) -> Vec<(String, Pos2)> {
        fn walk(shape: &egui::Shape, clip: Rect, texts: &mut Vec<(String, Pos2)>) {
            match shape {
                egui::Shape::Text(t) => {
                    let at = t.visual_bounding_rect().center();
                    if clip.contains(at) {
                        texts.push((t.galley.text().to_owned(), at));
                    }
                }
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, clip, texts)),
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for shape in &out.shapes {
            walk(&shape.shape, shape.clip_rect, &mut texts);
        }
        texts
    }

    /// Press and release at `pos` with `modifiers` held.
    pub(crate) fn click(pos: Pos2, modifiers: Modifiers) -> Vec<Event> {
        let button = |pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers };
        vec![Event::PointerMoved(pos), button(true), button(false)]
    }

    pub(crate) fn text(s: &str) -> Event {
        Event::Text(s.to_owned())
    }

    pub(crate) fn enter() -> Event {
        Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_ui::card::{vc1::params as vc1p, vc2::params as vc2p};
    use crate::native_ui::theme;
    use nih_plug_egui::egui::{Color32, vec2};
    use nih_plug_egui::egui::{CentralPanel, Event, Key, Modifiers, PointerButton, Pos2, RawInput};

    fn plain(v: i32) -> String {
        v.to_string()
    }
    fn signed64(v: i32) -> String {
        let d = v - 64;
        if d > 0 {
            format!("+{d}")
        } else {
            d.to_string()
        }
    }
    fn bpm(v: i32) -> String {
        format!("{:.1}", v as f32 / 10.0)
    }
    fn db(v: i32) -> String {
        format!("{:+.1}", v as f32 / 10.0).replace("+0.0", "0.0")
    }
    fn zone(v: i32) -> String {
        format!("Z{:02}", v + 1)
    }
    fn words(v: i32) -> String {
        ["SAW", "SAW/TRI", "TRI", "SINE"][v as usize].to_owned()
    }

    #[test]
    fn numbers_read_as_the_value_shown() {
        assert_eq!(read("64", 0, 127, &plain), Some(64));
        assert_eq!(read(" 200 ", 0, 127, &plain), Some(127));
        assert_eq!(read("-5", 0, 127, &plain), Some(0));
        assert_eq!(read("+7", 0, 127, &signed64), Some(71));
        assert_eq!(read("7", 0, 127, &signed64), Some(71));
        assert_eq!(read("6.6", 0, 127, &signed64), Some(71));
        assert_eq!(read("1e2", 0, 127, &plain), Some(100));
        assert_eq!(read("35%", 0, 100, &plain), Some(35));
    }

    #[test]
    fn a_number_finds_the_label_ending_in_it() {
        assert_eq!(read("3", 0, 15, &zone), Some(2));
        assert_eq!(read("z03", 0, 15, &zone), Some(2));
        assert_eq!(read("40", 0, 15, &zone), Some(15));
    }

    #[test]
    fn decimal_labels_compare_as_decimals() {
        assert_eq!(read("128.5", 200, 2500, &bpm), Some(1285));
        assert_eq!(read("128", 200, 2500, &bpm), Some(1280));
        assert_eq!(read("300", 200, 2500, &bpm), Some(2500));
        assert_eq!(read("-3.5", -120, 120, &db), Some(-35));
        assert_eq!(read("0", -120, 120, &db), Some(0));
    }

    #[test]
    fn names_read_by_a_unique_beginning() {
        assert_eq!(read("tri", 0, 3, &words), Some(2));
        assert_eq!(read("saw", 0, 3, &words), Some(0), "exact beats prefix");
        assert_eq!(read("s", 0, 3, &words), None, "SAW, SAW/TRI and SINE");
        assert_eq!(read("loud", 0, 3, &words), None);
        assert_eq!(read("  ", 0, 3, &words), None);
    }

    #[test]
    fn every_card_label_reads_back() {
        for p in vc1p::all().into_iter().chain(vc2p::all()) {
            let (lo, hi) = (i32::from(p.min), i32::from(p.max));
            let label = |v: i32| p.show.text(v);
            for v in lo..=hi {
                let text = label(v);
                let first = (lo..=hi).find(|&w| label(w) == text);
                assert_eq!(read(&text, lo, hi, &label), first, "{text:?}");
                assert_eq!(
                    read(&text.to_lowercase(), lo, hi, &label),
                    first,
                    "{text:?} in lower case"
                );
            }
        }
    }

    fn field_key() -> egui::Id {
        egui::Id::unique("test-field")
    }

    fn field_at() -> Rect {
        Rect::from_min_size(Pos2::new(200.0, 200.0), vec2(60.0, 30.0))
    }

    /// Drives `entry` one frame at a time on a 640×480 screen, advancing the time by 0.05 s a frame.
    struct Screen {
        ctx: egui::Context,
        time: f64,
        /// The last frame's output, for the tests that read what was painted.
        last: Option<egui::FullOutput>,
    }

    impl Screen {
        fn new() -> Self {
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::skin::fonts());
            theme::SKIN.install(&ctx);
            Self { ctx, time: 0.0, last: None }
        }

        /// One frame with `events`; `body` draws into the frame's root `Ui`.
        fn run(
            &mut self,
            events: Vec<Event>,
            modifiers: Modifiers,
            mut body: impl FnMut(&mut egui::Ui),
        ) {
            let raw = RawInput {
                time: Some(self.time),
                events: std::iter::once(Event::ModifiersChanged(modifiers)).chain(events).collect(),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS)),
                ..RawInput::default()
            };
            self.time += 0.05;
            let mut out = self.ctx.run_ui(raw, |ui| {
                CentralPanel::default().show(ui, |ui| body(ui));
            });
            out.textures_delta.clear();
            self.last = Some(out);
        }

        /// One frame with the field for `key`, opened with `open` if given; returns the value entered.
        fn frame(
            &mut self,
            key: egui::Id,
            events: Vec<Event>,
            modifiers: Modifiers,
            open: Option<&str>,
            read: &dyn Fn(&str) -> Option<i32>,
        ) -> Option<i32> {
            let open = open.map(str::to_owned);
            let mut picked = None;
            self.run(events, modifiers, |ui| {
                picked = entry(ui, key, open.clone(), field_at(), read);
            });
            picked
        }
    }

    /// Whether the open field's text is drawn red (the skin's danger colour).
    fn drawn_bad(s: &Screen) -> bool {
        let mut texts = Vec::new();
        for clipped in &s.last.as_ref().expect("a frame was drawn").shapes {
            text_shapes(&clipped.shape, &mut texts);
        }
        let red_text = texts.iter().any(|t| {
            t.galley.rows.iter().any(|row| row.visuals.mesh.vertices.iter().any(|v| v.color == theme::SKIN.danger))
                || t.fallback_color == theme::SKIN.danger
        });
        let red_outline = s.last.as_ref().expect("a frame was drawn").shapes.iter().any(|c| {
            matches!(&c.shape, egui::epaint::Shape::Rect(r) if r.stroke.color == theme::SKIN.danger)
        });
        red_text || red_outline
    }

    fn text(s: &str) -> Event {
        Event::Text(s.to_owned())
    }

    fn key_press(key: Key) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    fn click_at(pos: Pos2) -> [Event; 3] {
        [
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
            Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ]
    }

    fn plain_read(t: &str) -> Option<i32> {
        read(t, 0, 127, &plain)
    }

    /// A field opened over a value near the top edge is moved down to lie on the screen, not cut off.
    #[test]
    fn a_field_opened_at_the_top_edge_lies_on_screen() {
        let mut s = Screen::new();
        let k = field_key();
        let top = Rect::from_min_size(Pos2::new(200.0, 8.0), vec2(60.0, 8.0));
        s.run(vec![], Modifiers::NONE, |ui| {
            entry(ui, k, Some("64".to_owned()), top, &plain_read);
        });
        let field = field_rect(&s.ctx).expect("the field is drawn");
        assert!(field.top() >= 0.0, "the field is cut off at the top: {field:?}");
        assert!(Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS).contains_rect(field));
    }

    #[test]
    fn enter_sets_a_value_and_closes() {
        let mut s = Screen::new();
        let k = field_key();
        assert_eq!(
            s.frame(k, vec![], Modifiers::NONE, Some("64"), &plain_read),
            None
        );
        assert_eq!(
            s.frame(k, vec![text("100")], Modifiers::NONE, None, &plain_read),
            None
        );
        assert_eq!(
            s.frame(
                k,
                vec![key_press(Key::Enter)],
                Modifiers::NONE,
                None,
                &plain_read
            ),
            Some(100)
        );
        assert!(!is_open(&s.ctx, k), "the field closes");
    }

    #[test]
    fn text_that_reads_nothing_turns_red_and_stays() {
        let mut s = Screen::new();
        let k = field_key();
        s.frame(k, vec![], Modifiers::NONE, Some("64"), &plain_read);
        s.frame(k, vec![text("loud")], Modifiers::NONE, None, &plain_read);
        assert_eq!(
            s.frame(
                k,
                vec![key_press(Key::Enter)],
                Modifiers::NONE,
                None,
                &plain_read
            ),
            None
        );
        assert!(is_open(&s.ctx, k), "the field stays open");
        s.frame(k, vec![], Modifiers::NONE, None, &plain_read); // focus returns to the field
        assert!(drawn_bad(&s), "the text is red");
        s.frame(k, vec![text("x")], Modifiers::NONE, None, &plain_read);
        s.frame(k, vec![], Modifiers::NONE, None, &plain_read);
        assert!(!drawn_bad(&s), "editing the text clears the red");
    }

    #[test]
    fn escape_and_click_elsewhere_close_without_a_value() {
        let mut s = Screen::new();
        let k = field_key();
        s.frame(k, vec![], Modifiers::NONE, Some("64"), &plain_read);
        assert!(is_open(&s.ctx, k), "the double-click opens the field");
        assert_eq!(
            s.frame(
                k,
                vec![key_press(Key::Escape)],
                Modifiers::NONE,
                None,
                &plain_read
            ),
            None
        );
        assert!(!is_open(&s.ctx, k), "Escape closes the field");

        s.frame(k, vec![], Modifiers::NONE, Some("64"), &plain_read);
        assert!(is_open(&s.ctx, k), "the double-click opens the field");
        let far = Pos2::new(field_at().center().x + 200.0, field_at().center().y);
        let events = click_at(far).to_vec();
        assert_eq!(s.frame(k, events, Modifiers::NONE, None, &plain_read), None);
        assert!(!is_open(&s.ctx, k), "a click elsewhere closes the field");
    }

    #[test]
    fn escape_in_the_field_is_consumed_so_later_handlers_do_not_see_it() {
        let mut s = Screen::new();
        let k = field_key();
        s.frame(k, vec![], Modifiers::NONE, Some("64"), &plain_read);
        assert!(is_open(&s.ctx, k));
        let (mut picked, mut escape_after) = (Some(0), true);
        s.run(vec![key_press(Key::Escape)], Modifiers::NONE, |ui| {
            picked = entry(ui, k, None, field_at(), &plain_read);
            escape_after = ui.input(|i| i.key_pressed(Key::Escape));
        });
        assert_eq!(picked, None, "Escape takes no value");
        assert!(!is_open(&s.ctx, k), "the field closes");
        assert!(
            !escape_after,
            "a handler drawn after the field sees no Escape"
        );
    }

    /// Every text shape in a frame's output, including those nested in `Shape::Vec`.
    fn text_shapes(shape: &egui::epaint::Shape, out: &mut Vec<egui::epaint::TextShape>) {
        match shape {
            egui::epaint::Shape::Text(t) => out.push(t.clone()),
            egui::epaint::Shape::Vec(v) => v.iter().for_each(|s| text_shapes(s, out)),
            _ => {}
        }
    }

    /// Opens the field on "64" and draws one more frame, so the text is drawn fully selected.
    fn open_selected_64(s: &mut Screen) -> Vec<egui::epaint::TextShape> {
        let k = field_key();
        s.frame(k, vec![], Modifiers::NONE, Some("64"), &plain_read);
        s.frame(k, vec![], Modifiers::NONE, None, &plain_read);
        let mut texts = Vec::new();
        for clipped in &s.last.as_ref().expect("a frame was drawn").shapes {
            text_shapes(&clipped.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn the_open_field_centres_its_text_vertically() {
        let mut s = Screen::new();
        let texts = open_selected_64(&mut s);
        let value = texts
            .iter()
            .find(|t| t.galley.job.text == "64")
            .expect("the open field draws the value");
        let field = field_rect(&s.ctx).expect("the field is drawn");
        let text_centre = value.visual_bounding_rect().center().y;
        assert!(
            (text_centre - field.center().y).abs() <= 1.5,
            "the text centre is {text_centre}, the field centre is {}",
            field.center().y
        );
    }

    #[test]
    fn the_open_field_selects_in_gray() {
        let mut s = Screen::new();
        let texts = open_selected_64(&mut s);
        let value = texts
            .iter()
            .find(|t| t.galley.job.text == "64")
            .expect("the open field draws the value");
        let colours: Vec<Color32> = value
            .galley
            .rows
            .iter()
            .flat_map(|row| row.visuals.mesh.vertices.iter().map(|v| v.color))
            .collect();
        assert!(
            colours.contains(&theme::INK_MUTED),
            "no gray selection is painted"
        );
        assert!(
            !colours.contains(&egui::Visuals::dark().selection.bg_fill),
            "the default blue selection is painted"
        );
    }

    #[test]
    fn opening_a_second_field_closes_the_first() {
        let mut s = Screen::new();
        let (first, second) = (egui::Id::unique("first"), egui::Id::unique("second"));
        s.frame(first, vec![], Modifiers::NONE, Some("1"), &plain_read);
        assert!(is_open(&s.ctx, first));
        s.frame(second, vec![], Modifiers::NONE, Some("2"), &plain_read);
        assert!(!is_open(&s.ctx, first), "the first field closed");
        assert!(is_open(&s.ctx, second));
    }
}
