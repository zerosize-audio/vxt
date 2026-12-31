//! PATCHES page, shared by the VC-1 and VC-2 editors: the card's 64 stored patches as the V-Synth
//! PATCHES list (number, then name). The header shows the hovered patch's name, otherwise the loaded
//! one's. A click returns the patch; the editor loads it with a Program Change.

use nih_plug_egui::egui::{self, Align2, Pos2, Rect};
use vxt_engine::PatchNames;

use super::CardUiState;
use crate::native_ui::kit;
use crate::native_ui::theme::{self, font_ui_bold};

/// Stored patches per card (VC-1 and VC-2 each hold 64).
const PATCHES: u8 = 64;
/// Top of the list, below the header (relative to the content's top edge).
const LIST_TOP: f32 = 128.0;
/// Space kept under the list.
const LIST_BOTTOM: f32 = 28.0;

/// Draw the PATCHES page inside `content`. `label` gives a patch's display number and `program` is the
/// loaded patch (0..=63). Returns the patch clicked this frame, if any.
pub fn patches_page(ui: &mut egui::Ui, id_salt: &str, content: Rect, st: &CardUiState, label: fn(u8) -> String, program: u8) -> Option<u8> {
    let painter = ui.painter().clone();
    let names = st.names.as_ref();
    let reading = !names.is_some_and(PatchNames::is_complete);
    let entries: Vec<(String, Option<String>)> = (0..PATCHES)
        .map(|p| (label(p), names.and_then(|n| n.name(usize::from(p))).map(str::to_owned)))
        .collect();

    let grid = Rect::from_min_max(
        Pos2::new(content.left(), content.top() + LIST_TOP),
        Pos2::new(content.right(), content.bottom() - LIST_BOTTOM),
    );
    let (hover_k, click_k) = kit::patch_list(ui, &format!("{id_salt}_list"), grid, &entries, Some(usize::from(program)));

    // Header: the hovered patch's name, otherwise the loaded one; a caption under it.
    let name_of = |p: usize| entries.get(p).and_then(|e| e.1.clone()).unwrap_or_else(|| "—".to_owned());
    let (name, caption) = if let Some(k) = hover_k {
        (name_of(k), format!("PATCH {}  •  CLICK TO LOAD", label(u8::try_from(k).unwrap_or(0))))
    } else {
        let caption = if reading {
            "READING NAMES FROM THE CARD…".to_owned()
        } else {
            format!("LOADED {}  •  {PATCHES} PATCHES", label(program))
        };
        (name_of(usize::from(program)), caption)
    };
    let (shown, size) = kit::fit_name(&painter, &name, content.width(), 52.0, 28.0);
    painter.text(Pos2::new(content.left(), content.top() + 44.0), Align2::LEFT_CENTER, shown, font_ui_bold(&painter, size), theme::INK);
    let _ = super::caption_at(&painter, Pos2::new(content.left(), content.top() + 92.0), Align2::LEFT_CENTER, &caption, theme::INK_SEC);

    click_k.and_then(|k| u8::try_from(k).ok())
}

#[cfg(test)]
mod tests {
    use nih_plug_egui::egui::{self, Pos2, Rect};
    use vxt_engine::card_sysex::Model;

    use super::*;
    use crate::native_ui::card::{sample_names, sample_state};

    fn screen() -> Rect {
        Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS)
    }

    fn three_digits(p: u8) -> String {
        format!("{:03}", p + 1)
    }

    /// Draws the page once for `st` and returns the shapes it produced.
    fn draws(st: &CardUiState, program: u8, label: fn(u8) -> String) -> usize {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let raw = egui::RawInput { screen_rect: Some(screen()), ..Default::default() };
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
                let content = Rect::from_min_max(Pos2::new(24.0, 40.0), Pos2::new(616.0, 440.0));
                let _ = patches_page(ui, "test", content, st, label, program);
            });
        });
        out.textures_delta.clear();
        out.shapes.len()
    }

    /// The PATCHES page draws for both cards with the complete synthetic name list.
    #[test]
    fn the_patches_page_draws_for_both_cards_with_names() {
        for model in [Model::Vc1, Model::Vc2] {
            let mut st = sample_state(model, |_| 0);
            st.names = Some(sample_names(model));
            assert!(st.names.as_ref().is_some_and(PatchNames::is_complete));
            assert!(draws(&st, 0, three_digits) > 0, "{model:?}: no shapes");
        }
    }

    /// Without names, or with only some of them, the page still draws (dashes and the reading caption).
    #[test]
    fn the_patches_page_draws_without_names() {
        for model in [Model::Vc1, Model::Vc2] {
            let mut st = sample_state(model, |_| 0);
            assert!(draws(&st, 0, three_digits) > 0, "{model:?}: no names");
            st.names = Some(vxt_engine::PatchNames::new(model));
            assert!(draws(&st, 63, three_digits) > 0, "{model:?}: empty names");
        }
    }

    /// The synthetic names read back by number: patch 1 is `SYNTH 01` and patch 64 is `SYNTH 64`.
    #[test]
    fn synthetic_names_read_back_by_patch() {
        for model in [Model::Vc1, Model::Vc2] {
            let names = sample_names(model);
            assert_eq!(names.name(0), Some("SYNTH 01"));
            assert_eq!(names.name(63), Some("SYNTH 64"));
        }
    }
}
