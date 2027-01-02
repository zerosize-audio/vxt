//! The VC-1 (D-50) card's native HD editor.
//!
//! Pages: HOME, PATCHES (the card's 64 stored names; a click loads one), TONE (the common block of
//! the selected tone), WG (its partials' waves), TVF, TVA and COMMON (the patch-level parameters).
//! The status line selects the tone the pages edit; WG, TVF and TVA show both its partials. Parameters are
//! described once in [`params`]; the pages only place them.

mod page_env;
mod page_home;
mod page_patch;
mod page_tone;
mod page_wg;
pub mod params;

use nih_plug_egui::egui::{self, Align2, Pos2, Rect, Stroke, Vec2};

use super::{ANALYZER_PAGE, CardUiState, XMOD_PAGE};
use crate::native_ui::kit::{self, RingSize};
use crate::native_ui::page_analyzer;
use crate::native_ui::theme;
use crate::native_ui::NativeAction;

/// The pages, in navigation order.
pub const PAGES: [&str; 9] = ["HOME", "PATCHES", "TONE", "WG", "TVF", "TVA", "COMMON", "XMOD", "ANALYZER"];

/// The index of the PATCHES page in [`PAGES`].
pub const PATCHES_PAGE: usize = 1;
/// The index of the WG page in [`PAGES`].
const WG_PAGE: usize = 3;

/// The editor's page and selections, kept while the editor is closed.
#[derive(Default)]
pub struct View {
    /// The page shown, an index into [`PAGES`].
    pub page: usize,
    /// The tone the TONE, WG, TVF and TVA pages edit: 0 upper, 1 lower.
    pub tone: usize,
    /// The partial the WG page's PCM wave list is open for: 0 partial 1, 1 partial 2.
    pub partial: usize,
    /// The TONE page's sub-page: 0 P-ENV, 1 LFO, 2 EQ and CHORUS.
    pub tone_sub: usize,
    /// The WG page's PCM wave list while it is open: the text in its search field.
    pub pcm_list: Option<String>,
    /// The program, 0..=63 (D-50 numbering: bank * 10 + number, 11 for 0 and 88 for 63).
    pub program: u8,
}

/// The D-50 display number of program `p` (0..=63): `11`…`18`, `21`…`28`, … `88`.
#[must_use]
pub fn program_label(p: u8) -> String {
    let bank = i32::from(p / 8) + 1;
    let number = i32::from(p % 8) + 1;
    (bank * 10 + number).to_string()
}

/// Draw the editor in `screen` (the 1280 × 960 canvas): status line, page and navigation line. While `setup` is
/// open the page is left out, and SETUP is the navigation line's active item.
pub fn draw(ui: &mut egui::Ui, screen: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>, setup: bool) {
    let (status, content, nav) = super::frame(screen);
    draw_status(ui, status, st, actions);
    if setup || st.vc1.page != WG_PAGE {
        st.vc1.pcm_list = None;
    }
    if !setup {
        match st.vc1.page {
            PATCHES_PAGE => {
                let program = st.vc1.program;
                if let Some(p) = super::patches_page(ui, "vc1_patches", content, st, program_label, program, actions)
                    && st.program_change(actions, None, p)
                {
                    st.vc1.program = p;
                }
            }
            2 => page_tone::draw(ui, content, st, actions),
            WG_PAGE => {
                page_wg::draw(ui, content, st, actions);
                page_wg::draw_pcm_list(ui, Rect::from_min_max(status.left_bottom(), nav.right_top()), st, actions);
            }
            4 => page_env::draw(ui, content, st, actions, page_env::Stage::Tvf),
            5 => page_env::draw(ui, content, st, actions, page_env::Stage::Tva),
            6 => page_patch::draw(ui, content, st, actions),
            XMOD_PAGE => {}
            ANALYZER_PAGE => page_analyzer::draw(ui, content, &mut st.analyzer, &mut st.analyzer_page),
            _ => page_home::draw(ui, content, st, actions),
        }
    }
    if let Some(page) = crate::native_ui::nav_line_with_setup(ui, "vc1", nav, &PAGES, st.vc1.page, setup, actions) {
        st.vc1.page = page;
    }
}

/// Status line: `TONE U L`, the key mode as a readout and the system keys at the right end.
fn draw_status(ui: &mut egui::Ui, rect: Rect, st: &mut CardUiState, actions: &mut Vec<NativeAction>) {
    let painter = ui.painter().clone();
    let cy = rect.center().y;
    let mut x = rect.left() + super::BODY_MARGIN;

    let cap = super::caption_at(&painter, Pos2::new(x, cy), Align2::LEFT_CENTER, "TONE", theme::INK_SEC);
    let opts = ["U", "L"];
    let seg_x = x + cap + super::CAPTION_GAP;
    if let Some(i) = kit::segment(ui, "vc1_tone", Pos2::new(seg_x, cy), &opts, st.vc1.tone, zerosize_ui::Type::SEGMENT) {
        st.vc1.tone = i;
    }
    x = seg_x + kit::segment_width(&painter, &opts, zerosize_ui::Type::SEGMENT) + super::STATUS_GAP;

    let key = usize::from(st.value(&params::K_KEY_MODE.at(params::PATCH_BASE)));
    let cap = super::caption_at(&painter, Pos2::new(x, cy), Align2::LEFT_CENTER, "KEY", theme::INK_SEC);
    let word = params::KEY_MODE.get(key).copied().unwrap_or("");
    let _ = zerosize_ui::paint_tracked(&painter, Pos2::new(x + cap + super::CAPTION_GAP, cy), Align2::LEFT_CENTER, word, zerosize_ui::Type::READOUT, theme::INK);

    super::system_keys(ui, rect, st, actions);
}

/// Space between the two partials' halves of a page.
const HALVES_GAP: f32 = 56.0;
/// Height of a half's header (the PARTIAL switch and the space below it).
const HALF_HEADER: f32 = 52.0;
/// Width and height of the PARTIAL switch.
const SWITCH: Vec2 = Vec2::new(148.0, 36.0);

/// The half of `content` that partial `k` of the selected tone is edited in: partial 1 left, 2 right.
pub(crate) fn half(content: Rect, k: usize) -> Rect {
    let w = (content.width() - HALVES_GAP) / 2.0;
    Rect::from_min_size(Pos2::new(content.left() + (w + HALVES_GAP) * k as f32, content.top()), Vec2::new(w, content.height()))
}

/// The rect of partial `k`'s switch, at the top left of its half.
pub(crate) fn switch_rect(content: Rect, k: usize) -> Rect {
    Rect::from_min_size(half(content, k).min, SWITCH)
}

/// Both partials of the selected tone side by side: in each half the PARTIAL switch, lit while that partial
/// sounds, and under it what `draw` puts there for the partial at the base it is given.
pub(crate) fn both_partials(
    ui: &mut egui::Ui,
    content: Rect,
    st: &mut CardUiState,
    actions: &mut Vec<NativeAction>,
    mut draw: impl FnMut(&mut egui::Ui, Rect, &mut CardUiState, &mut Vec<NativeAction>, usize),
) {
    let x = content.center().x;
    ui.painter().line_segment([Pos2::new(x, content.top()), Pos2::new(x, content.bottom() - 24.0)], Stroke::new(1.0_f32, theme::HAIRLINE));
    let tone = st.vc1.tone;
    for (k, label) in ["PARTIAL 1", "PARTIAL 2"].into_iter().enumerate() {
        ui.push_id(("vc1_partial", k), |ui| {
            if kit::toggle(ui, "vc1_sounds", switch_rect(content, k), label, page_home::partial_sounds(st, tone, k)) {
                page_home::toggle_partial(st, actions, tone, k);
            }
            let mut rect = half(content, k);
            rect.min.y += HALF_HEADER;
            draw(ui, rect, st, actions, k);
        });
    }
}

/// A caption on a page, left-aligned on `at`.
pub(crate) fn caption(ui: &egui::Ui, at: Pos2, text: &str) {
    let _ = super::caption_at(ui.painter(), at, Align2::LEFT_CENTER, text, theme::INK_SEC);
}

/// Size of the rings on the pages' bottom rows.
pub(crate) const ROW_RING: RingSize = RingSize::Small;

/// A rectangle `h` tall at `top`, spanning `content`.
pub(crate) fn band(content: Rect, top: f32, h: f32) -> Rect {
    Rect::from_min_size(Pos2::new(content.left(), content.top() + top), Vec2::new(content.width(), h))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_ui::card::{sample_names, sample_state, Show};
    use vxt_engine::card_sysex::{d50_name_codes, Model};
    use vxt_engine::card_sysex;
    use vxt_engine::patch_save::VC1_NAME_LEN;

    /// Every page draws without panicking and produces shapes, for both tones and both partials.
    #[test]
    fn every_page_renders_headlessly() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let mut st = sample_state(Model::Vc1, |_| 50);
        let name = d50_name_codes::<10>("UPPER TONE");
        st.local[128..138].copy_from_slice(&name);
        for (page, name) in PAGES.iter().enumerate() {
            for tone in 0..2 {
                for partial in 0..2 {
                    st.vc1.page = page;
                    st.vc1.tone = tone;
                    st.vc1.partial = partial;
                    let raw = egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS)),
                        ..Default::default()
                    };
                    let mut out = ctx.run_ui(raw, |ui| {
                        egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
                            let _ = super::super::draw(ui, Rect::from_min_size(Pos2::ZERO, crate::native_ui::CANVAS), &mut st, true, false);
                        });
                    });
                    out.textures_delta.clear();
                    assert!(!out.shapes.is_empty(), "page {name} tone {tone} partial {partial} produced no shapes");
                }
            }
        }
    }

    /// A lower partial 2 TVF cutoff is written at image offset 256 + 0x0D, as one DT1.
    #[test]
    fn a_tvf_cutoff_edit_writes_the_lower_partial_two_dt1() {
        let mut st = sample_state(Model::Vc1, |_| 0);
        let mut actions = Vec::new();
        let p = params::P_CUTOFF.at(params::partial_base(1, 1));
        assert_eq!(p.offset, 256 + 0x0D);
        st.set(&mut actions, p.offset, 42);
        let expected = card_sysex::dt1(Model::Vc1, Model::Vc1.address_of(256 + 0x0D), &[42]);
        assert_eq!(actions.len(), 1);
        let NativeAction::MidiRaw(bytes) = &actions[0] else { panic!("not MIDI") };
        assert_eq!(bytes, &expected);
    }

    /// A plausible image: mid values, the upper tone named, structure 3 (partial 1 PCM, partial 2 S).
    fn sample() -> CardUiState {
        let mut st = sample_state(Model::Vc1, |_| 50);
        let name = d50_name_codes::<10>("UPPER TONE");
        st.local[128..138].copy_from_slice(&name);
        st.local[192 + 128..192 + 138].copy_from_slice(&d50_name_codes::<10>("LOWER TONE"));
        st.local[128 + 0x0A] = 2;
        st.local[192 + 128 + 0x0A] = 4;
        st.local[384..402].copy_from_slice(&d50_name_codes::<18>("Warm Brass Pad"));
        st.local[384 + 0x12] = 2;
        st.local[384 + 0x1E] = 4;
        st.local[128 + 0x2E] = 3;
        st.local[320 + 0x2E] = 3;
        // The partials differ: wave, pitch, pulse width and the envelopes.
        for (k, v) in [(0usize, [36u8, 50, 11, 1, 0, 2, 1, 40, 62, 9, 0, 24, 7]), (1, [48, 56, 11, 1, 1, 2, 0, 75, 35, 7, 2, 40, 10])] {
            let b = params::partial_base(0, k);
            st.local[b..b + 13].copy_from_slice(&v);
        }
        for (k, cut, res, t, l) in [(0usize, 64u8, 12u8, [8u8, 30, 45, 50, 60], [100u8, 72, 55, 48]), (1, 82, 4, [55, 20, 35, 40, 75], [70, 100, 64, 60])] {
            let b = params::partial_base(0, k);
            st.local[b + 0x0D] = cut;
            st.local[b + 0x0E] = res;
            st.local[b + 0x0F..b + 0x16].copy_from_slice(&[9, 24, 7, 62, 35, 1, 2]);
            st.local[b + 0x20..b + 0x27].copy_from_slice(&[0, 12, 9, cut + 8, 70, 30, 6]);
            st.local[b + 0x31..b + 0x36].copy_from_slice(&[2, 1, 2, 8, 7]);
            for at in [0x16, 0x27] {
                st.local[b + at..b + at + 5].copy_from_slice(&t);
                st.local[b + at + 5..b + at + 9].copy_from_slice(&l);
                st.local[b + at + 9] = 0;
            }
        }
        st
    }

    /// Writes one PNG per page and case into `$NATIVE_UI_OUT`.
    #[test]
    #[ignore = "writes PNG previews to $NATIVE_UI_OUT for visual inspection"]
    fn render_vc1_previews() {
        let Some(out) = std::env::var_os("NATIVE_UI_OUT") else {
            eprintln!("NATIVE_UI_OUT is not set: no VC-1 previews written");
            return;
        };
        let dir = std::path::PathBuf::from(out);
        std::fs::create_dir_all(&dir).expect("create preview directory");
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        crate::native_ui::theme::SKIN.install(&ctx);
        let mut atlas = crate::native_ui::tests::Atlas::default();
        let mut st = sample();
        st.names = Some(sample_names(Model::Vc1));
        // (file name, page, tone, partial, structure raw for the upper and lower tones)
        let cases: [(&str, usize, usize, usize, Option<u8>); 12] = [
            ("vc1_home.png", 0, 0, 0, None),
            ("vc1_patches.png", 1, 0, 0, None),
            ("vc1_tone_penv.png", 2, 0, 0, None),
            ("vc1_tone_lfo.png", 2, 0, 0, None),
            ("vc1_tone_eq.png", 2, 0, 0, None),
            ("vc1_wg_synth.png", 3, 0, 1, Some(1)),
            ("vc1_wg_both_pcm.png", 3, 0, 0, Some(5)),
            ("vc1_wg_pcm.png", 3, 0, 0, Some(2)),
            ("vc1_wg_pcm_list.png", 3, 0, 0, Some(2)),
            ("vc1_tvf.png", 4, 0, 1, None),
            ("vc1_tva.png", 5, 0, 1, None),
            ("vc1_common.png", 6, 0, 0, None),
        ];
        for (file, page, tone, partial, structure) in cases {
            st.vc1.page = page;
            st.vc1.tone = tone;
            st.vc1.partial = partial;
            st.vc1.tone_sub = if file.contains("lfo") { 1 } else if file.contains("eq") { 2 } else { 0 };
            if let Some(s) = structure {
                st.local[128 + 0x0A] = s;
            }
            st.catalog = Some(page_wg::sample_waves());
            st.vc1.pcm_list = file.contains("list").then(String::new);
            let rgba = crate::native_ui::tests::render_screen(&ctx, &mut atlas, &mut |ui, screen| {
                let _ = super::super::draw(ui, screen, &mut st, true, false);
            });
            crate::native_ui::tests::write_png(&dir.join(file), 1280, 960, &rgba);
            if structure.is_some() {
                st.local[128 + 0x0A] = 2;
            }
        }
        // The PATCHES page's save screen: the name of the sound being edited, and a slot picked in the list.
        let mut st = sample();
        st.names = Some(sample_names(Model::Vc1));
        st.vc1.page = 1;
        st.vc1.program = 3;
        st.save.open(3, "Synth Bass", crate::native_ui::save_patch::Charset::D50, VC1_NAME_LEN);
        st.save.target = 9;
        let rgba = crate::native_ui::tests::render_screen(&ctx, &mut atlas, &mut |ui, screen| {
            let _ = super::super::draw(ui, screen, &mut st, true, false);
        });
        crate::native_ui::tests::write_png(&dir.join("vc1_patches_save.png"), 1280, 960, &rgba);

        for (file, kind, share) in [
            ("vc1_home_rolling.png", crate::native_ui::random_run::RunKind::Roll, 0.41_f32),
            ("vc1_home_undoing.png", crate::native_ui::random_run::RunKind::Undo, 0.5_f32),
        ] {
            let mut st = sample();
            st.names = Some(sample_names(Model::Vc1));
            st.vc1.page = 0;
            st.preview_run(kind, share, std::time::Instant::now());
            let rgba = crate::native_ui::tests::render_screen(&ctx, &mut atlas, &mut |ui, screen| {
                let _ = super::super::draw(ui, screen, &mut st, true, false);
            });
            crate::native_ui::tests::write_png(&dir.join(file), 1280, 960, &rgba);
        }
    }

    /// Program numbers follow the D-50 display: 0 is 11, 8 is 21, 63 is 88.
    #[test]
    fn program_numbers_are_d50_style() {
        assert_eq!(program_label(0), "11");
        assert_eq!(program_label(8), "21");
        assert_eq!(program_label(63), "88");
    }

    /// The bias point text reads `<` below the centre and `>` above it, from A1.
    #[test]
    fn bias_point_reads_side_and_note() {
        assert_eq!(params::P_TVF_BIAS_PT.show.text(0), "<A1");
        assert_eq!(params::P_TVF_BIAS_PT.show.text(64), ">A1");
        assert!(matches!(params::P_TVF_BIAS_PT.show, Show::Text(_)));
    }

    /// The VC-1 navigation line: its eight pages, then SETUP, and the labels fit the 640 pt screen.
    #[test]
    fn the_nav_lists_the_pages_then_setup_and_fits_the_screen() {
        let labels = crate::native_ui::nav_labels(&PAGES);
        assert_eq!(labels, ["HOME", "PATCHES", "TONE", "WG", "TVF", "TVA", "COMMON", "XMOD", "ANALYZER", "SETUP"]);
        assert!(crate::native_ui::kit::nav_labels_fit(&labels, crate::native_ui::CANVAS.x));
    }
}
