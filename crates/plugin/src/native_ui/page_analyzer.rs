//! HD ANALYZER page: the spectrum (FFT curve or 1/3-octave bars), the L and R meters, the
//! oscilloscope and the trigger, phase and correlation footer, all drawn from the analyzer's view.
//!
//! The page never feeds or advances the analyzer; the editor does that. Its clicks only set the
//! analyzer's input and edge, reset its peaks, and flip the page's live flag. Geometry is in
//! points, relative to the page rect (1200 × 780 on the 1280 × 960 canvas), laid out on the kit's
//! type and the kit's button and field heights.

#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "bar, scope and meter geometry works in small screen coordinates"
)]

use nih_plug_egui::egui::{
    self, Align2, Color32, CornerRadius, Mesh, Painter, Pos2, Rect, Sense, Shape, Stroke,
    StrokeKind, Vec2,
};
use zerosize_ui::Type;

use super::kit;
use super::theme;
use crate::analyzer::analysis::{Analyzer, Edge, Input, POINTS, SCOPE_POINTS, View};
use crate::analyzer::bands::CENTRES;

/// Which spectrum the page shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Tab {
    #[default]
    Fft,
    Thirds,
}

/// The page's own state: the spectrum tab, and whether the analysis follows the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PageState {
    pub(crate) tab: Tab,
    pub(crate) live: bool,
}

impl Default for PageState {
    fn default() -> Self {
        Self {
            tab: Tab::default(),
            live: true,
        }
    }
}

/// The clickable areas of the page, in screen points. Each array runs in the order of its options.
pub(crate) struct Layout {
    /// `1/3-OCT`, `FFT`.
    pub(crate) tabs: [Rect; 2],
    /// `L+R`, `L`, `R`.
    pub(crate) inputs: [Rect; 3],
    /// `RISE`, `FALL`.
    pub(crate) edges: [Rect; 2],
    pub(crate) reset: Rect,
    pub(crate) live: Rect,
    pub(crate) spectrum: Rect,
    pub(crate) scope: Rect,
    pub(crate) phase: Rect,
}

/// The control row's centre line, and the footer's.
const ROW_Y: f32 = 18.0;
const FOOTER_Y: f32 = 738.0;
/// Width of the page content, in points.
const WIDTH: f32 = 1200.0;
/// The title's and the subtitle's centre lines.
const TITLE_Y: f32 = 80.0;
const SUBTITLE_Y: f32 = 124.0;
/// The spectrum box and the scope box, top and bottom edges.
const SPEC_TOP: f32 = 156.0;
const SPEC_BOT: f32 = 372.0;
const SCOPE_TOP: f32 = 542.0;
const SCOPE_BOT: f32 = 702.0;
/// Centre lines of the L and R meters, the x of their tracks' left end, and the divider above the scope.
const METER_L_Y: f32 = 424.0;
const METER_R_Y: f32 = 452.0;
const TRACK_X0: f32 = 36.0;
/// The meters' readouts are set in [`READOUT`] and right-aligned at the content's edge. The widest
/// readout the meter can show is `READOUT_WIDEST`; the track ends `TRACK_GAP` left of it.
const READOUT: Type = Type::VALUE_SM;
const READOUT_WIDEST: &str = "-119.9 DB";
const TRACK_GAP: f32 = 16.0;
const DIVIDER_Y: f32 = 504.0;
const SCOPE_TITLE_Y: f32 = 526.0;
/// The phase bar's top and bottom edges: ten points, centred on the footer's line.
const PHASE_TOP: f32 = FOOTER_Y - 5.0;
const PHASE_BOT: f32 = FOOTER_Y + 5.0;

/// The spectrum's dB range: `-6` at the top of its box, `-84` at the bottom.
const DB_TOP: f32 = -6.0;
const DB_BOT: f32 = -84.0;
/// Grid divisions of each box: columns across, rows down.
const GRID_COLS: usize = 24;
const GRID_ROWS: usize = 4;
/// Ticks of the meters' scale, in dB.
const METER_TICKS: [f32; 6] = [-60.0, -40.0, -24.0, -12.0, -6.0, 0.0];
/// Spectrum labels: the dB values inside the box's left edge.
const DB_LABELS: [f32; 4] = [-6.0, -24.0, -48.0, -72.0];
/// Frequency labels under the spectrum box, with their anchor: `20 HZ` leads its box, `20K` ends it.
const FREQ_LABELS: [(f32, &str); 10] = [
    (20.0, "20 HZ"),
    (50.0, "50"),
    (100.0, "100"),
    (200.0, "200"),
    (500.0, "500"),
    (1000.0, "1K"),
    (2000.0, "2K"),
    (5000.0, "5K"),
    (10000.0, "10K"),
    (20000.0, "20K"),
];

/// The control row's options, with the x of each caption: tab order, then input order. Each option's
/// hit area is `OPTION_HIT` wide around its caption.
const TABS: [(Tab, &str, f32); 2] = [(Tab::Thirds, "1/3-OCT", 0.0), (Tab::Fft, "FFT", 100.0)];
const INPUTS: [(Input, &str, f32); 3] = [
    (Input::Both, "L+R", 240.0),
    (Input::Left, "L", 300.0),
    (Input::Right, "R", 340.0),
];
const EDGES: [(Edge, &str, f32); 2] = [(Edge::Rise, "RISE", 64.0), (Edge::Fall, "FALL", 124.0)];
/// The options' kit type: a caption that is clickable, and the captions and labels that are not.
const OPTION: Type = Type::BUTTON;
const CAPTION: Type = Type::CAPTION;
const LABEL: Type = Type::SUBLABEL;
/// The underline under a selected option sits this far below its caption's centre line.
const UNDERLINE_DY: f32 = 10.0;
/// The space an option takes on either side of its caption, for its hit area.
const OPTION_HIT: f32 = 6.0;
/// The RESET PEAKS button and the LIVE capsule, on the control row.
const RESET_X: (f32, f32) = (860.0, 1060.0);
const LIVE_X: (f32, f32) = (1088.0, WIDTH);
/// The LIVE capsule's dot and its caption, from the capsule's left edge.
const LIVE_DOT_DX: f32 = 22.0;
const LIVE_TEXT_DX: f32 = 36.0;

/// The page's rect → its clickable areas.
pub(crate) fn layout(rect: Rect) -> Layout {
    let span =
        |x0: f32, x1: f32, y0: f32, y1: f32| Rect::from_min_max(at(rect, x0, y0), at(rect, x1, y1));
    let row = |x: f32, width: f32| span(x - OPTION_HIT, x + width + OPTION_HIT, ROW_Y - BUTTON_HALF, ROW_Y + BUTTON_HALF);
    let footer = |x: f32, width: f32| span(x - OPTION_HIT, x + width + OPTION_HIT, FOOTER_Y - BUTTON_HALF, FOOTER_Y + BUTTON_HALF);
    Layout {
        tabs: [row(TABS[0].2, 72.0), row(TABS[1].2, 30.0)],
        inputs: [row(INPUTS[0].2, 30.0), row(INPUTS[1].2, 8.0), row(INPUTS[2].2, 8.0)],
        edges: [footer(EDGES[0].2, 40.0), footer(EDGES[1].2, 40.0)],
        reset: span(RESET_X.0, RESET_X.1, ROW_Y - BUTTON_HALF, ROW_Y + BUTTON_HALF),
        live: span(LIVE_X.0, LIVE_X.1, ROW_Y - BUTTON_HALF, ROW_Y + BUTTON_HALF),
        spectrum: span(0.0, WIDTH, SPEC_TOP, SPEC_BOT),
        scope: span(0.0, WIDTH, SCOPE_TOP, SCOPE_BOT),
        phase: span(372.0, 551.0, PHASE_TOP, PHASE_BOT),
    }
}

/// Half the kit's button height: the clickable rows are as tall as a button.
const BUTTON_HALF: f32 = zerosize_ui::metrics::BUTTON_H / 2.0;

/// Draws the HD ANALYZER page inside `rect`, and applies the clicks on its controls.
pub(crate) fn draw(ui: &mut egui::Ui, rect: Rect, analyzer: &mut Analyzer, page: &mut PageState) {
    let lay = layout(rect);
    control_row(ui, rect, &lay, analyzer, page);
    edge_row(ui, rect, &lay, analyzer);
    let painter = ui.painter().clone();
    let view = analyzer.view();
    header(&painter, rect, view, page.tab);
    match page.tab {
        Tab::Fft => fft_curve(&painter, lay.spectrum, view),
        Tab::Thirds => thirds_bars(&painter, lay.spectrum, view),
    }
    meters(&painter, rect, view);
    scope(&painter, rect, &lay, view);
    footer(&painter, rect, &lay, view);
}

/// The sample rate as the page's rate label: `44.1K`, `48K`, `192K`.
pub(crate) fn rate_label(rate: f32) -> String {
    if rate <= 0.0 {
        return "\u{2014}".to_owned();
    }
    let khz = rate / 1000.0;
    if (khz - khz.round()).abs() < 0.05 {
        format!("{khz:.0}K")
    } else {
        format!("{khz:.1}K")
    }
}

/// The screen point at `(x, y)` in the page's coordinates.
fn at(rect: Rect, x: f32, y: f32) -> Pos2 {
    rect.min + Vec2::new(x, y)
}

/// Draws `text` in `style` with its `align` anchor at `pos`, and returns the width it takes.
fn draw_label(painter: &Painter, pos: Pos2, align: Align2, text: &str, style: Type, color: Color32) -> f32 {
    zerosize_ui::paint_tracked(painter, pos, align, text, style, color).width()
}

/// The control row: the spectrum tab, the input, the sample rate, RESET PEAKS and LIVE.
fn control_row(
    ui: &mut egui::Ui,
    rect: Rect,
    lay: &Layout,
    analyzer: &mut Analyzer,
    page: &mut PageState,
) {
    for (i, (tab, label, x)) in TABS.into_iter().enumerate() {
        if option(ui, at(rect, x, ROW_Y), lay.tabs[i], label, label, page.tab == tab) {
            page.tab = tab;
        }
    }
    let painter = ui.painter().clone();
    draw_label(&painter, at(rect, 200.0, ROW_Y), Align2::LEFT_CENTER, "IN", CAPTION, theme::INK_SEC);
    for (i, (input, label, x)) in INPUTS.into_iter().enumerate() {
        if option(ui, at(rect, x, ROW_Y), lay.inputs[i], label, label, analyzer.input() == input) {
            analyzer.set_input(input);
        }
    }
    draw_label(&painter, at(rect, 400.0, ROW_Y), Align2::LEFT_CENTER, "SR", CAPTION, theme::INK_SEC);
    draw_label(&painter, at(rect, 440.0, ROW_Y), Align2::LEFT_CENTER, &rate_label(analyzer.view().rate), READOUT, theme::INK);
    if kit::outline_button(ui, "reset_peaks", lay.reset, "RESET PEAKS", true) {
        analyzer.reset_peaks();
    }
    live_pill(ui, lay.live, page);
}

/// LIVE: a capsule with an ACCENT dot while the analysis follows the output, a hollow dot when frozen.
fn live_pill(ui: &egui::Ui, rect: Rect, page: &mut PageState) {
    let resp = ui.interact(rect, ui.scope_id().with("live"), Sense::click());
    if resp.clicked() {
        page.live = !page.live;
    }
    let painter = ui.painter();
    let stroke = if resp.hovered() {
        theme::INK_SEC
    } else {
        theme::HAIRLINE_HI
    };
    painter.rect_stroke(
        rect,
        CornerRadius::same((rect.height() * 0.5).round() as u8),
        Stroke::new(1.0_f32, stroke),
        StrokeKind::Inside,
    );
    let dot = Pos2::new(rect.left() + LIVE_DOT_DX, rect.center().y);
    if page.live {
        painter.circle_filled(dot, 4.0, theme::ACCENT);
    } else {
        painter.circle_stroke(dot, 4.0, Stroke::new(1.0_f32, theme::INK_SEC));
    }
    draw_label(
        painter,
        Pos2::new(rect.left() + LIVE_TEXT_DX, rect.center().y),
        Align2::LEFT_CENTER,
        "LIVE",
        CAPTION,
        theme::INK,
    );
}

/// The edge row of the footer: TRIG, then RISE and FALL.
fn edge_row(ui: &egui::Ui, rect: Rect, lay: &Layout, analyzer: &mut Analyzer) {
    draw_label(ui.painter(), at(rect, 0.0, FOOTER_Y), Align2::LEFT_CENTER, "TRIG", CAPTION, theme::INK_SEC);
    for (i, (edge, label, x)) in EDGES.into_iter().enumerate() {
        if option(ui, at(rect, x, FOOTER_Y), lay.edges[i], label, label, analyzer.edge() == edge) {
            analyzer.set_edge(edge);
        }
    }
}

/// A caption on a control row: INK with an ACCENT underline when `on`, otherwise muted (brighter
/// under the pointer). Returns `true` when it is clicked.
fn option(ui: &egui::Ui, origin: Pos2, hit: Rect, key: &'static str, text: &str, on: bool) -> bool {
    let resp = ui.interact(hit, ui.scope_id().with(key), Sense::click());
    let color = if on || resp.hovered() {
        theme::INK
    } else {
        theme::INK_SEC
    };
    let painter = ui.painter();
    let width = draw_label(painter, origin, Align2::LEFT_CENTER, text, OPTION, color);
    if on {
        let y = origin.y + UNDERLINE_DY;
        painter.line_segment(
            [Pos2::new(origin.x, y), Pos2::new(origin.x + width, y)],
            Stroke::new(1.0_f32, theme::ACCENT),
        );
    }
    if resp.clicked() {
        // The caller changes its state after this frame is drawn, so the next frame must run.
        ui.ctx().request_repaint();
    }
    resp.clicked()
}

/// The title, the subtitle with the FFT size or the band mode, and the RMS and peak levels.
fn header(painter: &Painter, rect: Rect, view: &View, tab: Tab) {
    draw_label(painter, at(rect, 0.0, TITLE_Y), Align2::LEFT_CENTER, "SPECTRUM", Type::TITLE, theme::INK);
    let subtitle = match tab {
        Tab::Fft => format!(
            "FFT {} · HANN · RMS {:.1} DB · PEAK {:.1}",
            view.fft_size, view.rms_db, view.peak_db
        ),
        Tab::Thirds => format!(
            "1/3-OCT · RMS {:.1} DB · PEAK {:.1}",
            view.rms_db, view.peak_db
        ),
    };
    draw_label(painter, at(rect, 0.0, SUBTITLE_Y), Align2::LEFT_CENTER, &subtitle, Type::STATUS, theme::INK_SEC);
}

/// Maps a frequency to x on the spectrum box's log axis, 20 Hz at the left and 20 kHz at the right.
fn freq_x(area: Rect, hz: f32) -> f32 {
    let t = (hz / 20.0).log10() / 3.0;
    area.left() + t.clamp(0.0, 1.0) * area.width()
}

/// Maps a level to y on the spectrum box: `DB_TOP` at the top edge, `DB_BOT` at the bottom.
fn spec_y(area: Rect, db: f32) -> f32 {
    let t = (DB_TOP - db) / (DB_TOP - DB_BOT);
    area.top() + t.clamp(0.0, 1.0) * area.height()
}

/// x of sample `i` of `n` across a box.
fn index_x(area: Rect, i: usize, n: usize) -> f32 {
    area.left() + i as f32 / (n - 1) as f32 * area.width()
}

/// Width of a meter readout in its style.
fn readout_width(painter: &Painter, text: &str) -> f32 {
    zerosize_ui::tracked_width(painter, READOUT, text)
}

/// The meter tracks' right end: `TRACK_GAP` left of the widest readout's left edge, so no readout
/// touches the track.
fn track_x1(painter: &Painter) -> f32 {
    WIDTH - readout_width(painter, READOUT_WIDEST) - TRACK_GAP
}

/// The meters' scale: `((db + 60) / 60)^1.6` across the track ending at `x1`, as an x relative to
/// the page.
fn meter_x(db: f32, x1: f32) -> f32 {
    let t = ((db + 60.0) / 60.0).clamp(0.0, 1.0).powf(1.6);
    TRACK_X0 + t * (x1 - TRACK_X0)
}

/// The dotted grid inside a box: a dot at each interior division of its columns and rows.
fn grid(painter: &Painter, area: Rect) {
    for col in 1..GRID_COLS {
        for row in 1..GRID_ROWS {
            let x = area.left() + area.width() * col as f32 / GRID_COLS as f32;
            let y = area.top() + area.height() * row as f32 / GRID_ROWS as f32;
            painter.circle_filled(Pos2::new(x, y), 1.0, theme::GRID);
        }
    }
}

/// The FFT spectrum: the hold line, the filled curve, the curve and the marker, in a framed box with
/// its dB and frequency labels.
fn fft_curve(painter: &Painter, area: Rect, view: &View) {
    spectrum_frame(painter, area);
    let curve: Vec<Pos2> = view
        .curve
        .iter()
        .enumerate()
        .map(|(i, &db)| Pos2::new(index_x(area, i, POINTS), spec_y(area, db)))
        .collect();
    let hold: Vec<Pos2> = view
        .hold
        .iter()
        .enumerate()
        .map(|(i, &db)| Pos2::new(index_x(area, i, POINTS), spec_y(area, db)))
        .collect();
    fill_below(
        painter,
        &curve,
        area.bottom(),
        theme::INK.gamma_multiply(26.0 / 255.0),
    );
    painter.line(hold, Stroke::new(1.0_f32, theme::INK_MUTED));
    painter.line(curve, Stroke::new(2.0_f32, theme::INK));
    if let Some((_, hz)) = view.marker {
        let x = freq_x(area, hz);
        let text = if hz >= 1000.0 {
            format!("{:.1}K", hz / 1000.0)
        } else {
            format!("{hz:.0} HZ")
        };
        // The label sits just right of the line, or left of it near the box's right edge.
        let (anchor, label_x) = if x < area.right() - 90.0 {
            (Align2::LEFT_CENTER, x + 6.0)
        } else {
            (Align2::RIGHT_CENTER, x - 6.0)
        };
        draw_label(painter, Pos2::new(label_x, area.top() - 12.0), anchor, &text, LABEL, theme::ACCENT);
        let dashes = Shape::dashed_line(
            &[Pos2::new(x, area.top()), Pos2::new(x, area.bottom())],
            Stroke::new(1.0_f32, theme::INK_MUTED),
            3.0,
            3.0,
        );
        painter.extend(dashes);
    }
}

/// The 1/3-octave view: one bar per band between its edges, each with a hold tick.
fn thirds_bars(painter: &Painter, area: Rect, view: &View) {
    spectrum_frame(painter, area);
    let half_step = 2f32.powf(1.0 / 6.0);
    for (((&centre, &db), &hold), &active) in CENTRES
        .iter()
        .zip(view.bands.iter())
        .zip(view.band_hold.iter())
        .zip(view.band_active.iter())
    {
        // A band past the rate's usable range is drawn absent: no bar and no hold tick.
        if !active {
            continue;
        }
        let left = freq_x(area, centre / half_step) + 0.75;
        let right = freq_x(area, centre * half_step) - 0.75;
        let top = spec_y(area, db);
        let bar = Rect::from_min_max(Pos2::new(left, top), Pos2::new(right, area.bottom()));
        painter.rect_filled(bar, CornerRadius::ZERO, theme::INK);
        let hold_y = spec_y(area, hold);
        painter.line_segment(
            [Pos2::new(left, hold_y), Pos2::new(right, hold_y)],
            Stroke::new(1.5_f32, theme::INK_SEC),
        );
    }
}

/// The spectrum box's frame, grid, dB labels and frequency labels under it.
fn spectrum_frame(painter: &Painter, area: Rect) {
    painter.rect_stroke(
        area,
        CornerRadius::ZERO,
        Stroke::new(1.0_f32, theme::HAIRLINE_HI),
        StrokeKind::Inside,
    );
    grid(painter, area);
    for db in DB_LABELS {
        // The top label hangs under its line, so it stays inside the box.
        let anchor = if db >= DB_TOP { Align2::LEFT_TOP } else { Align2::LEFT_CENTER };
        let y = spec_y(area, db) + if db >= DB_TOP { 6.0 } else { 0.0 };
        draw_label(painter, Pos2::new(area.left() + 8.0, y), anchor, &format!("{db:.0}"), LABEL, theme::INK_MUTED);
    }
    let y = area.bottom() + 14.0;
    let last = FREQ_LABELS.len() - 1;
    for (i, &(hz, text)) in FREQ_LABELS.iter().enumerate() {
        let (anchor, x) = match i {
            0 => (Align2::LEFT_CENTER, area.left()),
            _ if i == last => (Align2::RIGHT_CENTER, area.right()),
            _ => (Align2::CENTER_CENTER, freq_x(area, hz)),
        };
        draw_label(painter, Pos2::new(x, y), anchor, text, LABEL, theme::INK_SEC);
    }
}

/// Fills the area between a curve and `bottom` with one quad per segment.
fn fill_below(painter: &Painter, curve: &[Pos2], bottom: f32, color: Color32) {
    let mut mesh = Mesh::default();
    for pair in curve.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let base = mesh.vertices.len() as u32;
        mesh.colored_vertex(a, color);
        mesh.colored_vertex(b, color);
        mesh.colored_vertex(Pos2::new(b.x, bottom), color);
        mesh.colored_vertex(Pos2::new(a.x, bottom), color);
        mesh.add_triangle(base, base + 1, base + 2);
        mesh.add_triangle(base, base + 2, base + 3);
    }
    painter.add(Shape::mesh(mesh));
}

/// The L and R meters: a track with the RMS fill, the peak dot, the RMS value at the right, and the
/// scale ticks under the R track.
fn meters(painter: &Painter, rect: Rect, view: &View) {
    let x1 = track_x1(painter);
    for (y, text, meter) in [
        (METER_L_Y, "L", view.meters[0]),
        (METER_R_Y, "R", view.meters[1]),
    ] {
        draw_label(painter, at(rect, 0.0, y), Align2::LEFT_CENTER, text, CAPTION, theme::INK_SEC);
        painter.line_segment(
            [at(rect, TRACK_X0, y), at(rect, x1, y)],
            Stroke::new(1.0_f32, theme::HAIRLINE_HI),
        );
        let rms_x = meter_x(meter.rms_db, x1);
        painter.line_segment(
            [at(rect, TRACK_X0, y), at(rect, rms_x, y)],
            Stroke::new(4.0_f32, theme::INK),
        );
        let peak_color = if meter.peak_db > -6.0 {
            theme::ACCENT
        } else {
            theme::INK
        };
        painter.circle_filled(at(rect, meter_x(meter.peak_db, x1), y), 3.5, peak_color);
        // At the floor the readout is "-INF DB", which keeps clear of the track's end.
        let value = if meter.rms_db <= -119.5 {
            "-INF DB".to_owned()
        } else {
            format!("{:.1} DB", meter.rms_db)
        };
        draw_label(painter, at(rect, WIDTH, y), Align2::RIGHT_CENTER, &value, READOUT, theme::INK);
    }
    for db in METER_TICKS {
        let x = meter_x(db, x1);
        painter.line_segment(
            [at(rect, x, METER_R_Y + 12.0), at(rect, x, METER_R_Y + 20.0)],
            Stroke::new(1.0_f32, theme::INK_MUTED),
        );
        draw_label(painter, at(rect, x, METER_R_Y + 32.0), Align2::CENTER_CENTER, &format!("{db:.0}"), LABEL, theme::INK_MUTED);
    }
    painter.line_segment(
        [at(rect, 0.0, DIVIDER_Y), at(rect, WIDTH, DIVIDER_Y)],
        Stroke::new(1.0_f32, theme::HAIRLINE),
    );
}

/// The oscilloscope: its title and span, the framed box with its grid and centre line, the trace and
/// the trigger dot.
fn scope(painter: &Painter, rect: Rect, lay: &Layout, view: &View) {
    draw_label(painter, at(rect, 0.0, SCOPE_TITLE_Y), Align2::LEFT_CENTER, "OSCILLOSCOPE", CAPTION, theme::INK);
    let span = format!("{:.1} MS", view.scope_ms);
    draw_label(painter, at(rect, WIDTH, SCOPE_TITLE_Y), Align2::RIGHT_CENTER, &span, LABEL, theme::INK_SEC);
    let area = lay.scope;
    painter.rect_stroke(
        area,
        CornerRadius::ZERO,
        Stroke::new(1.0_f32, theme::HAIRLINE_HI),
        StrokeKind::Inside,
    );
    grid(painter, area);
    let centre = area.center().y;
    painter.line_segment(
        [
            Pos2::new(area.left(), centre),
            Pos2::new(area.right(), centre),
        ],
        Stroke::new(1.0_f32, theme::HAIRLINE),
    );
    let swing = area.height() * 0.5 - 12.0;
    let trace: Vec<Pos2> = view
        .scope
        .iter()
        .enumerate()
        .map(|(i, &v)| Pos2::new(index_x(area, i, SCOPE_POINTS), centre - v * swing))
        .collect();
    let trigger = (view.trigger.clamp(0.0, 1.0) * (SCOPE_POINTS - 1) as f32).round() as usize;
    if let Some(&dot) = trace.get(trigger) {
        painter.circle_filled(dot, 4.0, theme::ACCENT);
    }
    painter.line(trace, Stroke::new(1.6_f32, theme::INK));
}

/// The footer after the edge row: the phase bar, then L, R and the correlation.
fn footer(painter: &Painter, rect: Rect, lay: &Layout, view: &View) {
    draw_label(painter, at(rect, 316.0, FOOTER_Y), Align2::LEFT_CENTER, "PHASE", CAPTION, theme::INK_SEC);
    let bar = lay.phase;
    painter.rect_stroke(
        bar,
        CornerRadius::ZERO,
        Stroke::new(1.0_f32, theme::HAIRLINE_HI),
        StrokeKind::Inside,
    );
    let mid = bar.center().x;
    let reach = view.corr.clamp(-1.0, 1.0) * bar.width() * 0.5;
    let fill = egui::Rect::from_two_pos(
        Pos2::new(mid, bar.top()),
        Pos2::new(mid + reach, bar.bottom()),
    );
    painter.rect_filled(fill, CornerRadius::ZERO, theme::INK);
    let readings = [
        ("L", format!("{:.1}", view.meters[0].rms_db), 724.0),
        ("R", format!("{:.1}", view.meters[1].rms_db), 847.0),
        ("CORR", format!("{:+.2}", view.corr), 970.0),
    ];
    for (text, value, label_x) in readings {
        let width = draw_label(painter, at(rect, label_x, FOOTER_Y), Align2::LEFT_CENTER, text, CAPTION, theme::INK_SEC);
        draw_label(painter, at(rect, label_x + width + 14.0, FOOTER_Y), Align2::LEFT_CENTER, &value, READOUT, theme::INK);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyzer::analysis::{Analyzer, Edge, Input};
    use crate::analyzer::tap;
    use nih_plug_egui::egui::{self, Pos2, Rect, Vec2};
    use std::f32::consts::TAU;

    const SCREEN: Vec2 = crate::native_ui::CANVAS;

    /// The page's content rect on the 1280 × 960 canvas: 1200 × 780 points, from (40, 100) to (1240, 880).
    fn page_rect() -> Rect {
        Rect::from_min_max(Pos2::new(40.0, 100.0), Pos2::new(1240.0, 880.0))
    }

    /// Runs the page through headless egui frames, one per event batch, 1/60 s apart.
    struct Headless {
        ctx: egui::Context,
        time: f64,
    }

    impl Headless {
        fn new() -> Self {
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::skin::fonts());
            Self { ctx, time: 0.0 }
        }

        fn frame(
            &mut self,
            analyzer: &mut Analyzer,
            page: &mut PageState,
            events: Vec<egui::Event>,
        ) {
            self.time += 1.0 / 60.0;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, SCREEN)),
                events,
                time: Some(self.time),
                predicted_dt: 1.0 / 60.0,
                ..Default::default()
            };
            self.ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| draw(ui, page_rect(), analyzer, page));
            }).drop_without_applying_deltas();
        }

        /// A primary click at `at`: the pointer rests there, then presses and releases.
        fn click(&mut self, analyzer: &mut Analyzer, page: &mut PageState, at: Pos2) {
            self.frame(analyzer, page, vec![egui::Event::PointerMoved(at)]);
            self.frame(analyzer, page, vec![egui::Event::PointerMoved(at)]);
            let press = |pressed| egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            self.frame(analyzer, page, vec![press(true)]);
            self.frame(analyzer, page, vec![press(false)]);
        }
    }

    fn click_centre(rect: Rect) -> Pos2 {
        rect.center()
    }

    /// The sample rate reads as a dash until a rate is set, and as kilohertz after.
    #[test]
    fn the_rate_label_reads_a_dash_when_idle() {
        assert_eq!(rate_label(0.0), "\u{2014}");
        assert_eq!(rate_label(48_000.0), "48K");
        assert_eq!(rate_label(44_100.0), "44.1K");
    }

    #[test]
    fn clicking_1_3_oct_switches_the_tab() {
        let mut ui = Headless::new();
        let mut analyzer = Analyzer::new();
        let mut page = PageState::default();
        ui.click(
            &mut analyzer,
            &mut page,
            click_centre(layout(page_rect()).tabs[0]),
        );
        assert_eq!(page.tab, Tab::Thirds);
        ui.click(
            &mut analyzer,
            &mut page,
            click_centre(layout(page_rect()).tabs[1]),
        );
        assert_eq!(page.tab, Tab::Fft);
    }

    #[test]
    fn clicking_l_picks_the_left_input() {
        let mut ui = Headless::new();
        let mut analyzer = Analyzer::new();
        let mut page = PageState::default();
        ui.click(
            &mut analyzer,
            &mut page,
            click_centre(layout(page_rect()).inputs[1]),
        );
        assert_eq!(analyzer.input(), Input::Left);
    }

    #[test]
    fn clicking_fall_sets_the_edge() {
        let mut ui = Headless::new();
        let mut analyzer = Analyzer::new();
        let mut page = PageState::default();
        ui.click(
            &mut analyzer,
            &mut page,
            click_centre(layout(page_rect()).edges[1]),
        );
        assert_eq!(analyzer.edge(), Edge::Fall);
    }

    #[test]
    fn reset_peaks_drops_the_holds() {
        let mut ui = Headless::new();
        let mut analyzer = Analyzer::new();
        let mut page = PageState::default();
        let loud: Vec<[f32; 2]> = (0..4800)
            .map(|i| {
                let s = 0.5 * (TAU * 1000.0 * i as f32 / 48_000.0).sin();
                [s, s]
            })
            .collect();
        analyzer.feed(&loud, tap::Read::Fresh { rate: 48_000.0 });
        analyzer.advance(1.0 / 60.0);
        analyzer.feed(&vec![[0.0; 2]; 48_000], tap::Read::Fresh { rate: 48_000.0 });
        for _ in 0..60 {
            analyzer.advance(1.0 / 60.0);
        }
        assert_ne!(
            analyzer.view().hold,
            analyzer.view().curve,
            "the hold outlasts the falling curve"
        );

        ui.click(
            &mut analyzer,
            &mut page,
            click_centre(layout(page_rect()).reset),
        );
        assert_eq!(analyzer.view().hold, analyzer.view().curve);
    }

    #[test]
    fn clicking_live_freezes_and_unfreezes() {
        let mut ui = Headless::new();
        let mut analyzer = Analyzer::new();
        let mut page = PageState::default();
        assert!(page.live);
        ui.click(
            &mut analyzer,
            &mut page,
            click_centre(layout(page_rect()).live),
        );
        assert!(!page.live);
        ui.click(
            &mut analyzer,
            &mut page,
            click_centre(layout(page_rect()).live),
        );
        assert!(page.live);
    }

    #[test]
    fn an_empty_view_draws_without_panicking() {
        let mut ui = Headless::new();
        let mut analyzer = Analyzer::new();
        for tab in [Tab::Fft, Tab::Thirds] {
            let mut page = PageState { tab, live: true };
            ui.frame(&mut analyzer, &mut page, Vec::new());
        }
    }

    #[test]
    fn rate_labels() {
        assert_eq!(rate_label(44_100.0), "44.1K");
        assert_eq!(rate_label(48_000.0), "48K");
        assert_eq!(rate_label(88_200.0), "88.2K");
        assert_eq!(rate_label(96_000.0), "96K");
        assert_eq!(rate_label(192_000.0), "192K");
    }

    /// Each readout's left edge clears the track's right end by `TRACK_GAP`, measured in the real
    /// font. The epsilon absorbs f32 rounding in the two sums.
    #[test]
    fn meter_readouts_clear_the_track() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::skin::fonts());
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, SCREEN)),
            ..Default::default()
        };
        ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    let painter = ui.painter();
                    let x1 = track_x1(painter);
                    for text in ["-0.0 DB", "-20.4 DB", "-119.9 DB", "-INF DB"] {
                        let left = WIDTH - readout_width(painter, text);
                        assert!(
                            left - x1 >= TRACK_GAP - 1e-3,
                            "{text}: its left edge {left} is under {TRACK_GAP} pt from the track end {x1}"
                        );
                    }
                });
        }).drop_without_applying_deltas();
    }
}
