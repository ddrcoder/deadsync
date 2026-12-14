use std::cell::RefCell;
use std::ops::{Range, RangeInclusive};
use std::sync::Arc;

use crate::act;
use crate::views::ScoreInfo;
use deadlib_present::actors::{Actor, SizeSpec};
use deadlib_render_core::{BlendMode, MeshVertex};
use deadsync_profile as profile_data;
use deadsync_rules::timing::{self, ScatterPoint};
use deadsync_theme::color::{JudgmentColorRole as Role, JudgmentPalette};

use super::eval_graphs::{
    ScatterPlotScale, TimingHistogramScale, build_scatter_background_mesh_with_palette,
    color_for_abs_ms,
};
use super::utils::{eval_style_alpha, pane_origin_x};

const PANE_WIDTH: f32 = 300.0;
const PANE_HEIGHT: f32 = 180.0;
const TOPBAR_HEIGHT: f32 = 26.0;
const BOTTOMBAR_HEIGHT: f32 = 13.0;
const GRAPH_HEIGHT: f32 = PANE_HEIGHT - TOPBAR_HEIGHT - BOTTOMBAR_HEIGHT;

/// The plot spans three sixteenths either side of the quarter-note beat.
const AXIS_HALF_SPAN: f32 = 3.0;
/// A quarter note, the period of the phase, in sixteenths.
const PHASE_PERIOD: f32 = 4.0;
/// Consecutive notes closer than an eighth note are joined into one run.
const CHAIN_MAX_GAP_BEATS: f32 = 0.5;

const POINT_W: f32 = 1.5;
const POINT_H: f32 = 1.5;
const MISS_W: f32 = 1.0;
const LINE_THICKNESS: f32 = 1.0;
const LINE_ALPHA: f32 = 0.18;

/// Position of `beat` within its quarter note, in sixteenth notes.
///
/// The result lies in `[-2, +2)`: 0 is exactly on a quarter-note beat, +1 is
/// the sixteenth after it and -1 the sixteenth before the next one.
#[inline]
#[must_use]
pub(crate) fn beat_phase_sixteenths(beat: f32) -> f32 {
    let phase = beat.rem_euclid(1.0) * PHASE_PERIOD;
    if phase >= PHASE_PERIOD / 2.0 {
        phase - PHASE_PERIOD
    } else {
        phase
    }
}

/// Whole-quarter-note shifts that bring any part of `[x_first, x_last]`
/// (sixteenths, ascending) inside the axis.
#[inline]
#[must_use]
pub(crate) fn axis_shifts(x_first: f32, x_last: f32) -> RangeInclusive<i32> {
    let lowest = ((-AXIS_HALF_SPAN - x_last) / PHASE_PERIOD).ceil() as i32;
    let highest = ((AXIS_HALF_SPAN - x_first) / PHASE_PERIOD).floor() as i32;
    lowest..=highest
}

/// Every position on the axis at which a phase is drawn: the phase itself
/// and its copies a quarter note away.
fn axis_copies(x: f32) -> impl Iterator<Item = f32> {
    axis_shifts(x, x).map(move |shift| (shift as f32).mul_add(PHASE_PERIOD, x))
}

#[inline]
fn is_plotted_hit(point: &ScatterPoint, worst_ms: f32) -> bool {
    point
        .offset_ms
        .is_some_and(|offset_ms| offset_ms.abs() <= worst_ms)
        && point.beat.is_finite()
}

/// Splits the judged rows into runs of hits: maximal sequences of
/// consecutive rows that were all hit, each less than an eighth note after
/// the one before. A miss ends a run and belongs to none; a lone hit is a
/// run of one. Hits outside the displayed window are not plotted, so they
/// end a run as a miss does.
#[must_use]
pub(crate) fn hit_chains(scatter: &[ScatterPoint], worst_ms: f32) -> Vec<Range<usize>> {
    let mut chains = Vec::new();
    let mut start: Option<usize> = None;
    for (index, point) in scatter.iter().enumerate() {
        if !is_plotted_hit(point, worst_ms) {
            if let Some(start) = start.take() {
                chains.push(start..index);
            }
            continue;
        }
        if let Some(chain_start) = start {
            let gap = point.beat - scatter[index - 1].beat;
            if !(gap > 0.0 && gap < CHAIN_MAX_GAP_BEATS) {
                chains.push(chain_start..index);
                start = Some(index);
            }
        } else {
            start = Some(index);
        }
    }
    if let Some(start) = start {
        chains.push(start..scatter.len());
    }
    chains
}

/// Unwrapped X of each note of a run, in sixteenths: the first note sits at
/// its own phase and each later one follows by its distance in sixteenths,
/// so a run that crosses a beat stays one left-to-right line.
#[must_use]
pub(crate) fn chain_positions(beats: &[f32]) -> Vec<f32> {
    let Some(&first) = beats.first() else {
        return Vec::new();
    };
    let origin = beat_phase_sixteenths(first);
    beats
        .iter()
        .map(|beat| (beat - first).mul_add(PHASE_PERIOD, origin))
        .collect()
}

/// Cuts a left-to-right segment at the axis edges by interpolation. Segments
/// with nothing inside the axis yield `None`.
#[must_use]
pub(crate) fn clip_segment_to_axis(a: [f32; 2], b: [f32; 2]) -> Option<[[f32; 2]; 2]> {
    let (lo, hi) = (-AXIS_HALF_SPAN, AXIS_HALF_SPAN);
    if !(b[0] > a[0]) || b[0] <= lo || a[0] >= hi {
        return None;
    }
    let at = |x: f32| [x, (x - a[0]) / (b[0] - a[0]) * (b[1] - a[1]) + a[1]];
    Some([
        if a[0] < lo { at(lo) } else { a },
        if b[0] > hi { at(hi) } else { b },
    ])
}

/// The visible line segments of one run. `points` are `[x, y]` with the
/// unwrapped X in sixteenths. The run is repeated at every quarter-note shift
/// that reaches the axis, and each copy is cut at the axis edges.
#[must_use]
pub(crate) fn chain_segments(points: &[[f32; 2]]) -> Vec<[[f32; 2]; 2]> {
    let (Some(first), Some(last)) = (points.first(), points.last()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for shift in axis_shifts(first[0], last[0]) {
        let dx = shift as f32 * PHASE_PERIOD;
        for pair in points.windows(2) {
            if let Some(segment) = clip_segment_to_axis(
                [pair[0][0] + dx, pair[0][1]],
                [pair[1][0] + dx, pair[1][1]],
            ) {
                out.push(segment);
            }
        }
    }
    out
}

#[inline(always)]
fn push_quad(out: &mut Vec<MeshVertex>, x: f32, y: f32, w: f32, h: f32, color: [f32; 4]) {
    let (x1, y1) = (x + w, y + h);
    out.extend_from_slice(&[
        MeshVertex { pos: [x, y], color },
        MeshVertex { pos: [x1, y], color },
        MeshVertex { pos: [x1, y1], color },
        MeshVertex { pos: [x, y], color },
        MeshVertex { pos: [x1, y1], color },
        MeshVertex { pos: [x, y1], color },
    ]);
}

/// A straight line as one quad of `LINE_THICKNESS`.
fn push_line(out: &mut Vec<MeshVertex>, a: [f32; 2], b: [f32; 2], color: [f32; 4]) {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let len = dx.hypot(dy);
    if !(len > 0.0) {
        return;
    }
    let half = LINE_THICKNESS * 0.5 / len;
    let (nx, ny) = (-dy * half, dx * half);
    let corners = [
        [a[0] + nx, a[1] + ny],
        [b[0] + nx, b[1] + ny],
        [b[0] - nx, b[1] - ny],
        [a[0] - nx, a[1] - ny],
    ];
    out.extend([0, 1, 2, 0, 2, 3].map(|corner: usize| MeshVertex {
        pos: corners[corner],
        color,
    }));
}

#[inline(always)]
fn axis_x(sixteenths: f32, graph_width: f32) -> f32 {
    (sixteenths + AXIS_HALF_SPAN) / (2.0 * AXIS_HALF_SPAN) * graph_width
}

/// Builds the beat-phase scatter. X is where the note sits within its
/// quarter note; Y is the timing error on the offset scatter plot's scale,
/// late at the top. Runs of close notes are joined by thin lines under the
/// dots, and misses are marked at the note's phase as that plot marks them.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub(crate) fn build_beat_phase_mesh(
    scatter: &[ScatterPoint],
    fail_time: Option<f32>,
    dim_post_fail_scatter: bool,
    graph_width: f32,
    graph_height: f32,
    worst_window_ms: f32,
    scale: TimingHistogramScale,
    palette: JudgmentPalette,
) -> Vec<MeshVertex> {
    let w = graph_width.max(0.0);
    let h = graph_height.max(0.0);
    if scatter.is_empty() || w <= 0.0 || h <= 0.0 {
        return Vec::new();
    }
    let worst = worst_window_ms.max(1.0);
    let timing_windows_ms = timing::effective_windows_ms();
    let post_fail = |point: &ScatterPoint| {
        dim_post_fail_scatter && fail_time.is_some_and(|fail| point.time_sec > fail)
    };
    // The offset scatter plot's vertical mapping, to the top of a dot.
    let dot_y = |offset_ms: f32| {
        ((worst - offset_ms) / (2.0 * worst)).clamp(0.0, 1.0) * (h - POINT_H).max(0.0)
    };

    let chains = hit_chains(scatter, worst);
    let mut lines: Vec<MeshVertex> = Vec::new();
    let mut misses: Vec<MeshVertex> = Vec::new();
    let mut dots: Vec<MeshVertex> = Vec::with_capacity(scatter.len().saturating_mul(12));
    let mut beats: Vec<f32> = Vec::new();
    let mut centers: Vec<[f32; 2]> = Vec::new();

    for chain in chains {
        let points = &scatter[chain];
        beats.clear();
        beats.extend(points.iter().map(|point| point.beat));
        let xs = chain_positions(&beats);
        centers.clear();
        centers.extend(points.iter().zip(&xs).map(|(point, &x)| {
            [x, dot_y(point.offset_ms.unwrap_or(0.0)) + POINT_H * 0.5]
        }));

        let line_alpha = if points.last().is_some_and(post_fail) {
            LINE_ALPHA * 0.333
        } else {
            LINE_ALPHA
        };
        for [a, b] in chain_segments(&centers) {
            push_line(
                &mut lines,
                [axis_x(a[0], w), a[1]],
                [axis_x(b[0], w), b[1]],
                [1.0, 1.0, 1.0, line_alpha],
            );
        }

        for (point, center) in points.iter().zip(&centers) {
            let offset_ms = point.offset_ms.unwrap_or(0.0);
            let base = color_for_abs_ms(offset_ms.abs(), timing_windows_ms, scale, palette);
            let alpha = if post_fail(point) { 0.333 } else { 1.0 };
            for x in axis_copies(center[0]) {
                let x = POINT_W
                    .mul_add(-0.5, axis_x(x, w))
                    .clamp(0.0, (w - POINT_W).max(0.0));
                let y = center[1] - POINT_H * 0.5;
                push_quad(&mut dots, x, y, POINT_W, POINT_H, [base[0], base[1], base[2], alpha]);
            }
        }
    }

    let miss_color = palette.color(Role::Miss);
    for point in scatter {
        if point.offset_ms.is_some() || !point.beat.is_finite() {
            continue;
        }
        let alpha = if post_fail(point) { 0.08 } else { 0.3 };
        let color = [miss_color[0], miss_color[1], miss_color[2], alpha];
        let y0 = if point.miss_because_held { h * 0.5 } else { 0.0 };
        for x in axis_copies(beat_phase_sixteenths(point.beat)) {
            let x = MISS_W
                .mul_add(-0.5, axis_x(x, w))
                .clamp(0.0, (w - MISS_W).max(0.0));
            push_quad(&mut misses, x, y0, MISS_W, h * 0.5, color);
        }
    }

    // Lines lie under the miss bars, and the dots on top.
    lines.extend(misses);
    lines.extend(dots);
    lines
}

#[derive(Clone, Copy, PartialEq)]
struct TimingBeatCacheKey {
    scatter_address: usize,
    scatter_len: usize,
    worst_window_bits: u32,
    timing_window_bits: [u32; 5],
    controller: profile_data::PlayerSide,
    scale: TimingHistogramScale,
    transparent: bool,
    shade_judgments: bool,
    palette: JudgmentPalette,
}

/// Retained actors for the "Timing by Beat" pane, built on first display.
#[derive(Clone, Default)]
pub(crate) struct TimingBeatPane {
    cached: RefCell<Option<(TimingBeatCacheKey, Arc<[Actor]>)>>,
}

impl TimingBeatPane {
    fn cached_actors(
        &self,
        score_info: &ScoreInfo,
        controller: profile_data::PlayerSide,
        transparent: bool,
        shade_judgments: bool,
        palette: JudgmentPalette,
    ) -> Arc<[Actor]> {
        // Colour hits as the player's default timing pane does.
        let scale = if score_info.show_fa_plus_pane {
            TimingHistogramScale::Ex
        } else {
            TimingHistogramScale::Itg
        };
        let key = TimingBeatCacheKey {
            scatter_address: score_info.scatter.as_ptr() as usize,
            scatter_len: score_info.scatter.len(),
            worst_window_bits: score_info.scatter_worst_window_ms.to_bits(),
            timing_window_bits: timing::effective_windows_ms().map(f32::to_bits),
            controller,
            scale,
            transparent,
            shade_judgments,
            palette,
        };
        if let Some((_, actors)) = self
            .cached
            .borrow()
            .as_ref()
            .filter(|(cached, _)| *cached == key)
        {
            return Arc::clone(actors);
        }

        let bands = if shade_judgments {
            build_scatter_background_mesh_with_palette(
                PANE_WIDTH,
                GRAPH_HEIGHT,
                score_info.scatter_worst_window_ms,
                match scale {
                    TimingHistogramScale::Itg => ScatterPlotScale::Itg,
                    TimingHistogramScale::Ex => ScatterPlotScale::Ex,
                    TimingHistogramScale::HardEx => ScatterPlotScale::HardEx,
                },
                palette,
            )
        } else {
            Vec::new()
        };
        let plot = build_beat_phase_mesh(
            &score_info.scatter,
            score_info.fail_time,
            score_info.dim_post_fail_scatter,
            PANE_WIDTH,
            GRAPH_HEIGHT,
            score_info.scatter_worst_window_ms,
            scale,
            palette,
        );
        let actors: Arc<[Actor]> =
            Arc::from([timing_beat_pane_actor(bands, plot, controller, transparent)]);
        *self.cached.borrow_mut() = Some((key, Arc::clone(&actors)));
        actors
    }
}

fn graph_mesh(vertices: Vec<MeshVertex>) -> Actor {
    Actor::Mesh {
        align: [0.0, 0.0],
        offset: [0.0, TOPBAR_HEIGHT],
        size: [SizeSpec::Px(PANE_WIDTH), SizeSpec::Px(GRAPH_HEIGHT)],
        tint: [1.0; 4],
        vertices: Arc::from(vertices),
        vertex_color_encoding: Default::default(),
        visible: true,
        blend: BlendMode::Alpha,
        z: 0,
    }
}

fn timing_beat_pane_actor(
    bands: Vec<MeshVertex>,
    plot: Vec<MeshVertex>,
    controller: profile_data::PlayerSide,
    transparent: bool,
) -> Actor {
    let frame_x = PANE_WIDTH.mul_add(-0.5, pane_origin_x(controller));
    let frame_y = deadlib_present::space::screen_center_y() - 56.0;

    let mut children = Vec::with_capacity(22);
    const BAR_BG_COLOR: [f32; 4] = deadlib_present::color::rgba_hex("#101519");
    let topbar_alpha = eval_style_alpha(transparent, 1.0, 0.5);

    // Top and Bottom bars
    children.push(act!(quad:
        align(0.0, 0.0): xy(0.0, 0.0):
        setsize(PANE_WIDTH, TOPBAR_HEIGHT):
        diffuse(BAR_BG_COLOR[0], BAR_BG_COLOR[1], BAR_BG_COLOR[2], topbar_alpha)
    ));
    children.push(act!(quad:
        align(0.0, 1.0): xy(0.0, PANE_HEIGHT):
        setsize(PANE_WIDTH, BOTTOMBAR_HEIGHT):
        diffuse(BAR_BG_COLOR[0], BAR_BG_COLOR[1], BAR_BG_COLOR[2], 1.0)
    ));

    // Judgment window bands and the zero line, as on the offset scatter plot.
    if !bands.is_empty() {
        children.push(graph_mesh(bands));
    }
    children.push(act!(quad:
        align(0.5, 0.5): xy(PANE_WIDTH / 2.0_f32, GRAPH_HEIGHT.mul_add(0.5, TOPBAR_HEIGHT)):
        setsize(PANE_WIDTH, 1.0):
        diffusealpha(0.1)
    ));

    // Guide lines at every sixteenth, with their labels in the bottom bar.
    let bottom_bar_center_y = PANE_HEIGHT - (BOTTOMBAR_HEIGHT / 2.0_f32);
    let guides: [(f32, &'static str); 7] = [
        (-3.0, "16th"),
        (-2.0, "8th"),
        (-1.0, "16th"),
        (0.0, "beat"),
        (1.0, "16th"),
        (2.0, "8th"),
        (3.0, "16th"),
    ];
    for (sixteenth, label) in guides {
        let x = axis_x(sixteenth, PANE_WIDTH);
        let line_alpha = if sixteenth == 0.0 { 0.4 } else { 0.15 };
        children.push(act!(quad:
            align(0.5, 0.0): xy(x.clamp(0.5, PANE_WIDTH - 0.5), TOPBAR_HEIGHT):
            setsize(1.0, GRAPH_HEIGHT):
            diffuse(1.0, 1.0, 1.0, line_alpha)
        ));
        // The outermost labels stay inside the pane.
        if sixteenth <= -AXIS_HALF_SPAN {
            children.push(act!(text: font("miso"): settext(label):
                align(0.0, 0.5): xy(2.0, bottom_bar_center_y):
                zoom(0.65)
            ));
        } else if sixteenth >= AXIS_HALF_SPAN {
            children.push(act!(text: font("miso"): settext(label):
                align(1.0, 0.5): xy(PANE_WIDTH - 2.0, bottom_bar_center_y):
                zoom(0.65): horizalign(right)
            ));
        } else {
            children.push(act!(text: font("miso"): settext(label):
                align(0.5, 0.5): xy(x, bottom_bar_center_y):
                zoom(0.65)
            ));
        }
    }

    if !plot.is_empty() {
        children.push(graph_mesh(plot));
    }

    // Top bar title
    children.push(act!(text: font("miso"): settext("Timing by Beat"):
        align(0.5, 0.5): xy(PANE_WIDTH / 2.0_f32, TOPBAR_HEIGHT / 2.0_f32):
        zoom(0.8)
    ));

    Actor::Frame {
        align: [0.0, 0.0],
        offset: [frame_x, frame_y],
        size: [SizeSpec::Px(PANE_WIDTH), SizeSpec::Px(PANE_HEIGHT)],
        children,
        background: None,
        z: 101,
    }
}

/// Appends the beat-phase timing pane without staging its outer actor list.
pub(crate) fn push_timing_beat_pane(
    out: &mut Vec<Actor>,
    score_info: &ScoreInfo,
    pane: &TimingBeatPane,
    controller: profile_data::PlayerSide,
    transparent: bool,
    shade_judgments: bool,
    palette: JudgmentPalette,
) {
    out.push(Actor::SharedFrame {
        align: [0.0, 0.0],
        offset: [0.0, 0.0],
        size: [SizeSpec::Px(0.0), SizeSpec::Px(0.0)],
        children: pane.cached_actors(score_info, controller, transparent, shade_judgments, palette),
        background: None,
        z: 0,
        tint: [1.0; 4],
        blend: None,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use deadsync_rules::timing::ScatterFoot;

    fn point(beat: f32, offset_ms: Option<f32>) -> ScatterPoint {
        ScatterPoint {
            time_sec: beat,
            offset_ms,
            direction_code: 1,
            miss_because_held: false,
            row_index: 0,
            quantization_idx: 0,
            parity_foot: ScatterFoot::Unknown,
            beat,
        }
    }

    fn hits(beats: &[f32]) -> Vec<ScatterPoint> {
        beats.iter().map(|&beat| point(beat, Some(0.0))).collect()
    }

    fn copies(beat: f32) -> Vec<f32> {
        axis_copies(beat_phase_sixteenths(beat)).collect()
    }

    #[test]
    fn phase_is_the_note_position_within_its_quarter_note() {
        assert_eq!(beat_phase_sixteenths(10.0), 0.0);
        assert_eq!(beat_phase_sixteenths(10.25), 1.0);
        assert_eq!(beat_phase_sixteenths(10.5), -2.0);
        assert_eq!(beat_phase_sixteenths(10.75), -1.0);
        // Finer grids land between the sixteenth lines.
        assert!((beat_phase_sixteenths(10.0 + 1.0 / 3.0) - 4.0 / 3.0).abs() < 1.0e-4);
        assert!((beat_phase_sixteenths(10.125) - 0.5).abs() < 1.0e-6);
        // Beats before the chart origin keep the same grid.
        assert_eq!(beat_phase_sixteenths(-0.25), -1.0);
    }

    #[test]
    fn phases_repeat_a_quarter_note_away_inside_the_axis() {
        assert_eq!(copies(10.0), vec![0.0]);
        assert_eq!(copies(10.125), vec![0.5]);
        assert_eq!(copies(10.25), vec![-3.0, 1.0]);
        assert_eq!(copies(10.5), vec![-2.0, 2.0]);
        assert_eq!(copies(10.75), vec![-1.0, 3.0]);
    }

    #[test]
    fn chains_join_notes_closer_than_an_eighth() {
        // Gaps of 0.25, 0.25 and 0.5 beats: three notes, then a break.
        let scatter = hits(&[4.0, 4.25, 4.5, 5.0]);
        assert_eq!(hit_chains(&scatter, 180.0), vec![0..3, 3..4]);
        // A run is not limited by the beat it started in.
        let scatter = hits(&[4.75, 5.0, 5.25, 5.5, 5.75, 6.0]);
        assert_eq!(hit_chains(&scatter, 180.0), vec![0..6]);
        // Beats restart between the songs of a course.
        let scatter = hits(&[100.0, 100.25, 0.0, 0.25]);
        assert_eq!(hit_chains(&scatter, 180.0), vec![0..2, 2..4]);
    }

    #[test]
    fn a_miss_splits_a_chain() {
        let mut scatter = hits(&[4.0, 4.25, 4.5, 4.75, 5.0]);
        scatter[2].offset_ms = None;
        assert_eq!(hit_chains(&scatter, 180.0), vec![0..2, 3..5]);
        // So does a hit outside the displayed window, which is not plotted.
        scatter[2].offset_ms = Some(-120.0);
        assert_eq!(hit_chains(&scatter, 100.0), vec![0..2, 3..5]);
        assert_eq!(hit_chains(&scatter, 180.0), vec![0..5]);
        assert!(hit_chains(&[point(1.0, None)], 180.0).is_empty());
    }

    #[test]
    fn chain_positions_advance_from_the_first_notes_phase() {
        assert_eq!(chain_positions(&[10.5, 10.75, 11.0, 11.25]), vec![-2.0, -1.0, 0.0, 1.0]);
        // Never re-anchored: a long run keeps going right.
        assert_eq!(chain_positions(&[7.25, 7.5, 7.75, 8.0, 8.25]), vec![1.0, 2.0, 3.0, 4.0, 5.0]);
        assert!(chain_positions(&[]).is_empty());
    }

    #[test]
    fn segments_are_cut_at_the_axis_edges() {
        assert_eq!(
            clip_segment_to_axis([2.5, 0.0], [3.5, 10.0]),
            Some([[2.5, 0.0], [3.0, 5.0]])
        );
        assert_eq!(
            clip_segment_to_axis([-3.5, 10.0], [-2.5, 0.0]),
            Some([[-3.0, 5.0], [-2.5, 0.0]])
        );
        assert_eq!(clip_segment_to_axis([3.0, 0.0], [4.0, 10.0]), None);
        assert_eq!(clip_segment_to_axis([-4.0, 0.0], [-3.0, 10.0]), None);
    }

    #[test]
    fn a_chain_crossing_the_right_edge_carries_on_from_the_left() {
        // A run from +2 to +5: only +2..+3 fits at its own place, and the
        // copy a quarter note to the left shows it whole, from -2 to +1.
        let run = [[2.0, 0.0], [3.0, 10.0], [4.0, 20.0], [5.0, 30.0]];
        assert_eq!(
            chain_segments(&run),
            vec![
                [[-2.0, 0.0], [-1.0, 10.0]],
                [[-1.0, 10.0], [0.0, 20.0]],
                [[0.0, 20.0], [1.0, 30.0]],
                [[2.0, 0.0], [3.0, 10.0]],
            ]
        );
        // Off the sixteenth grid the cut falls inside a segment.
        let run = [[1.5, 0.0], [3.5, 20.0]];
        assert_eq!(
            chain_segments(&run),
            vec![
                [[-2.5, 0.0], [-0.5, 20.0]],
                [[1.5, 0.0], [3.0, 15.0]],
            ]
        );
        assert!(chain_segments(&[[0.0, 0.0]]).is_empty());
    }

    #[test]
    fn mesh_draws_lines_under_dots_on_the_scatter_scale() {
        let palette = crate::color::SIMPLY_LOVE_JUDGMENT_PALETTE;
        // On the beat and on time, then a sixteenth later and fully late.
        let scatter = [point(8.0, Some(0.0)), point(8.25, Some(100.0))];
        let verts = build_beat_phase_mesh(
            &scatter,
            None,
            true,
            300.0,
            141.0,
            100.0,
            TimingHistogramScale::Itg,
            palette,
        );
        // One line (its copy a quarter note left is off the axis), then the
        // first dot once and the second at -3 and +1.
        assert_eq!(verts.len(), (1 + 3) * 6);
        assert_eq!(verts[0].color, [1.0, 1.0, 1.0, LINE_ALPHA]);
        let dot = |quad: usize| verts[(1 + quad) * 6].pos;
        // Zero error is centred on the zero line; late is at the top.
        assert!((dot(0)[0] - 149.25).abs() < 1.0e-3);
        assert!((dot(0)[1] - 69.75).abs() < 1.0e-3);
        assert!((dot(1)[0] - 0.0).abs() < 1.0e-3);
        assert!((dot(2)[0] - 199.25).abs() < 1.0e-3);
        assert_eq!(dot(2)[1], 0.0);
        assert_eq!(verts[6].color, palette.color(Role::FantasticBlue));
    }

    #[test]
    fn mesh_marks_misses_at_the_note_phase_without_lines() {
        let palette = crate::color::SIMPLY_LOVE_JUDGMENT_PALETTE;
        let scatter = [point(8.0, Some(0.0)), point(8.25, None), point(8.5, Some(0.0))];
        let verts = build_beat_phase_mesh(
            &scatter,
            None,
            true,
            300.0,
            141.0,
            100.0,
            TimingHistogramScale::Itg,
            palette,
        );
        // No lines; the miss at +1 and -3; one dot at 0 and two at -2/+2.
        assert_eq!(verts.len(), (2 + 3) * 6);
        let miss = palette.color(Role::Miss);
        assert_eq!(verts[0].color, [miss[0], miss[1], miss[2], 0.3]);
        assert_eq!(verts[0].pos, [0.0, 0.0]);
        assert!((verts[6].pos[0] - 199.5).abs() < 1.0e-3);
        assert_eq!(verts[12].color, palette.color(Role::FantasticBlue));
    }
}
