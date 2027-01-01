//! What the V-Synth OS shows on its screen, read from its own text draw calls.
//!
//! The OS draws every title, button label, list row and dialog line through one text routine,
//! which [`machine::hd_gfx::HdDrawRecorder`] intercepts. [`ScreenText`]
//! replays those calls, and the fills that erase them, into the set of texts the LCD shows now, so
//! a flow can ask which screen or dialog is up without looking at pixels. Only short UI texts the
//! OS draws are matched (screen titles, button labels, dialog words); no bitmaps are read.
//!
//! The recorder only runs while a flow needs it ([`ScreenText::attach`] turns it on, and
//! [`ScreenText::detach`] off again): with it off the machine pays nothing. With it on, the JIT
//! stops at the eleven drawing routines, and turning it on flushes the JIT's compiled code once.

use machine::Machine;
use machine::hd_gfx::{DrawCmd, Rect};

/// Background of the list row under the cursor in the OS's file browsers.
const CURSOR_BACK: [u8; 3] = [34, 34, 255];
/// Recent texts kept for [`ScreenText::drawn_since`].
const RECENT: usize = 1024;

/// A text the screen shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextItem {
    pub x: i16,
    pub y: i16,
    /// Width in pixels (from the font's advance widths).
    pub w: i16,
    /// Height in pixels (the font's).
    pub h: i16,
    pub text: String,
    /// Drawn on the cursor's highlight (the selected list row).
    pub highlighted: bool,
    /// When it was drawn, in [`ScreenText::seq`] order.
    pub seq: u64,
}

impl TextItem {
    /// The middle of the text, where a touch hits the button it labels.
    #[must_use]
    pub fn center(&self) -> (u16, u16) {
        let x = (i32::from(self.x) + i32::from(self.w) / 2).clamp(0, 319);
        let y = (i32::from(self.y) + i32::from(self.h) / 2).clamp(0, 239);
        (x as u16, y as u16)
    }
}

/// The texts on the OS's screen (see the module docs).
#[derive(Debug, Default)]
pub struct ScreenText {
    items: Vec<TextItem>,
    /// Texts drawn lately, erased or not, with their sequence numbers.
    recent: std::collections::VecDeque<(u64, String)>,
    seq: u64,
    /// The recorder was turned on by [`ScreenText::attach`] (and is turned off by `detach`).
    owns_recorder: bool,
}

/// `a` inside the clip `b`, or `None` when they do not meet.
fn clip(a: Rect, b: Rect) -> Option<Rect> {
    let r = Rect { x0: a.x0.max(b.x0), y0: a.y0.max(b.y0), x1: a.x1.min(b.x1), y1: a.y1.min(b.y1) };
    (r.x0 <= r.x1 && r.y0 <= r.y1).then_some(r)
}

const fn contains(r: Rect, x: i16, y: i16) -> bool {
    x >= r.x0 && x <= r.x1 && y >= r.y0 && y <= r.y1
}

impl ScreenText {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Start reading `m`'s screen: turn the draw recorder on if it is off. Texts already on the
    /// screen are not known until the OS draws them again.
    pub fn attach(&mut self, m: &mut Machine) {
        if m.hd_recorder.is_none() {
            m.set_hd_recording(true);
            self.owns_recorder = true;
        }
        self.items.clear();
    }

    /// Stop reading: turn the recorder off if [`ScreenText::attach`] turned it on.
    pub fn detach(&mut self, m: &mut Machine) {
        if std::mem::take(&mut self.owns_recorder) {
            m.set_hd_recording(false);
        }
    }

    /// Take the draw calls the OS made since the last call. Returns whether any text was drawn.
    pub fn update(&mut self, m: &mut Machine) -> bool {
        let Some(rec) = m.hd_recorder.as_mut() else { return false };
        let cmds = rec.take_cmds();
        let before = self.seq;
        for cmd in &cmds {
            self.apply(cmd);
        }
        self.seq != before
    }

    /// Replay one draw call.
    pub fn apply(&mut self, cmd: &DrawCmd) {
        match cmd {
            DrawCmd::Text { x, y, text, char_widths, font_h, back_color, clip: c, .. } => {
                let w = char_widths.iter().map(|&w| i32::from(w)).sum::<i32>().min(320) as i16;
                let h = i16::from(*font_h).max(1);
                // An opaque text covers what was drawn under it.
                if let Some(r) = clip(Rect { x0: *x, y0: *y, x1: x + w.max(1) - 1, y1: y + h - 1 }, *c) {
                    self.erase(r);
                }
                self.seq += 1;
                self.items.push(TextItem {
                    x: *x,
                    y: *y,
                    w,
                    h,
                    text: text.clone(),
                    highlighted: *back_color == CURSOR_BACK,
                    seq: self.seq,
                });
                if self.recent.len() == RECENT {
                    self.recent.pop_front();
                }
                self.recent.push_back((self.seq, text.clone()));
            }
            DrawCmd::FillRect { rect, clip: c, .. } | DrawCmd::BevelBox { rect, clip: c, has_fill: true, .. } => {
                if let Some(r) = clip(*rect, *c) {
                    self.erase(r);
                }
            }
            DrawCmd::Bitmap { x, y, w, h, clip: c, .. } if *w >= 320 && *h >= 240 => {
                let rect = Rect { x0: *x, y0: *y, x1: x + *w as i16 - 1, y1: y + *h as i16 - 1 };
                if let Some(r) = clip(rect, *c) {
                    self.erase(r);
                }
            }
            _ => {}
        }
    }

    fn erase(&mut self, r: Rect) {
        self.items.retain(|t| !contains(r, t.x, t.y));
    }

    /// The sequence number of the last text drawn; [`ScreenText::drawn_since`] counts from it.
    #[must_use]
    pub const fn seq(&self) -> u64 {
        self.seq
    }

    /// The texts on the screen, oldest first.
    #[must_use]
    pub fn items(&self) -> &[TextItem] {
        &self.items
    }

    /// The newest text on the screen that contains `needle`.
    #[must_use]
    pub fn find(&self, needle: &str) -> Option<&TextItem> {
        self.items.iter().rev().find(|t| t.text.contains(needle))
    }

    /// Whether the screen shows a text containing `needle`.
    #[must_use]
    pub fn shows(&self, needle: &str) -> bool {
        self.find(needle).is_some()
    }

    /// Whether a text containing `needle` was drawn after `seq` (even if since erased).
    #[must_use]
    pub fn drawn_since(&self, seq: u64, needle: &str) -> bool {
        self.recent.iter().rev().take_while(|(s, _)| *s > seq).any(|(_, t)| t.contains(needle))
    }

    /// The screen's title: the text in the title bar's corner (`PATCH PLAY`, `DISK Import Files`).
    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.items.iter().rev().find(|t| t.x == 4 && t.y == 2).map(|t| t.text.trim())
    }

    /// The title of a dialog box over the screen (`WARNING`, `ERROR`, the MODE menu), drawn in
    /// the dialog's own title bar.
    #[must_use]
    pub fn dialog_title(&self) -> Option<&str> {
        self.items.iter().rev().find(|t| t.y == 6 && t.x > 4).map(|t| t.text.trim())
    }

    /// The lines of the dialog box on the screen, below its title and above its buttons.
    #[must_use]
    pub fn dialog_lines(&self) -> Vec<&str> {
        let Some(title) = self.items.iter().rev().find(|t| t.y == 6 && t.x > 4) else { return Vec::new() };
        let mut lines: Vec<&TextItem> =
            self.items.iter().filter(|t| t.seq > title.seq && (20..190).contains(&t.y) && !t.text.trim().is_empty()).collect();
        lines.sort_by_key(|t| (t.y, t.x));
        lines.into_iter().map(|t| t.text.trim()).collect()
    }

    /// The file browser's position counter, `(cursor, items)`, from `12 / 226 items`.
    #[must_use]
    pub fn counter(&self) -> Option<(usize, usize)> {
        self.items.iter().rev().find_map(|t| {
            let text = t.text.trim();
            let rest = text.strip_suffix(" items").or_else(|| text.strip_suffix(" item"))?;
            let (a, b) = rest.split_once(" / ")?;
            Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
        })
    }

    /// The file browser's row under the cursor.
    #[must_use]
    pub fn cursor_row(&self) -> Option<&TextItem> {
        self.items.iter().rev().find(|t| t.highlighted && (40..190).contains(&t.y) && t.x >= 60)
    }

    /// The file browser's path line (`Int:\Internal.prj\Wave\`).
    #[must_use]
    pub fn path(&self) -> Option<&str> {
        self.items.iter().rev().find(|t| t.y == 25 && t.text.contains(":\\")).map(|t| t.text.trim())
    }
}

/// The wave number at the start of a file browser row (`" * 225 MonoA   .wav  86.2KB "`), and
/// whether the row is marked (`*`).
#[must_use]
pub fn row_number(row: &str) -> Option<(u16, bool)> {
    let t = row.trim_start();
    let (marked, t) = match t.strip_prefix('*') {
        Some(rest) => (true, rest.trim_start()),
        None => (false, t),
    };
    let digits = t.get(..3)?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((digits.parse().ok()?, marked))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: Rect = Rect { x0: 0, y0: 0, x1: 319, y1: 239 };

    fn text(x: i16, y: i16, s: &str, back: [u8; 3]) -> DrawCmd {
        DrawCmd::Text {
            x,
            y,
            text: s.to_owned(),
            char_widths: vec![6; s.len()],
            font_id: 0,
            font_w: 6,
            font_h: 10,
            text_mode: 0,
            color: [0; 3],
            raw_color: 0,
            back_color: back,
            raw_back: 0,
            clip: FULL,
        }
    }

    fn fill(x0: i16, y0: i16, x1: i16, y1: i16) -> DrawCmd {
        DrawCmd::FillRect { rect: Rect { x0, y0, x1, y1 }, color: [0; 3], raw_color: 0, clip: FULL }
    }

    #[test]
    fn texts_are_replaced_in_place_and_erased_by_fills() {
        let mut s = ScreenText::new();
        s.apply(&text(4, 2, "DISK UTILITY MENU", [0; 3]));
        assert_eq!(s.title(), Some("DISK UTILITY MENU"));
        s.apply(&text(4, 2, "DISK Import Files", [0; 3]));
        assert_eq!(s.title(), Some("DISK Import Files"));
        assert_eq!(s.items().len(), 1);
        let mark = s.seq();
        s.apply(&text(139, 6, "WARNING", [0; 3]));
        s.apply(&text(88, 41, "IMPORT FILE", [0; 3]));
        s.apply(&text(88, 77, "Are You Sure ?", [0; 3]));
        assert_eq!(s.dialog_title(), Some("WARNING"));
        assert_eq!(s.dialog_lines(), ["IMPORT FILE", "Are You Sure ?"]);
        assert!(s.drawn_since(mark, "IMPORT FILE"));
        // The dialog closes: the screen below is filled and redrawn.
        s.apply(&fill(0, 0, 319, 239));
        assert_eq!(s.dialog_title(), None);
        assert!(!s.shows("Are You Sure"));
        assert!(s.drawn_since(mark, "IMPORT FILE"), "the history keeps erased texts");
        assert!(!s.drawn_since(s.seq(), "IMPORT FILE"));
    }

    #[test]
    fn the_browser_counter_cursor_and_rows_are_read() {
        let mut s = ScreenText::new();
        s.apply(&text(48, 25, "Int:\\Internal.prj\\Wave\\", [0; 3]));
        s.apply(&text(231, 27, "225 / 226 items", [0; 3]));
        s.apply(&text(78, 49, "   228 MonoA       .wav   86.2KB ", CURSOR_BACK));
        s.apply(&text(78, 70, " * 229 StereoB     .wav    129KB ", [255; 3]));
        assert_eq!(s.counter(), Some((225, 226)));
        assert_eq!(s.path(), Some("Int:\\Internal.prj\\Wave\\"));
        let row = s.cursor_row().expect("cursor");
        assert_eq!(row_number(&row.text), Some((228, false)));
        assert_eq!(row_number(" * 229 StereoB     .wav    129KB "), Some((229, true)));
        assert_eq!(row_number("  [Wave                 ]        "), None);
        // The cursor moves: the old row is redrawn plain.
        s.apply(&text(78, 49, "   228 MonoA       .wav   86.2KB ", [255; 3]));
        s.apply(&text(78, 70, " * 229 StereoB     .wav    129KB ", CURSOR_BACK));
        assert_eq!(row_number(&s.cursor_row().expect("cursor").text), Some((229, true)));
        s.apply(&text(231, 27, "1 / 1 item", [0; 3]));
        assert_eq!(s.counter(), Some((1, 1)));
    }

    #[test]
    fn a_text_center_is_inside_it() {
        let mut s = ScreenText::new();
        s.apply(&text(246, 200, "EXECUTE", [0; 3]));
        assert_eq!(s.find("EXECUTE").map(TextItem::center), Some((267, 205)));
    }
}
