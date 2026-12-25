use anyrender::PaintScene;
use blitz_dom::{BaseDocument, NodeId, node::TextBrush, util::ToColorColor};
use kurbo::{Affine, Rect, RoundedRect, Stroke};
use parley::{Affinity, Cursor, Layout, Line, PositionedLayoutItem, Selection};
use peniko::Fill;
use style::properties::ComputedValues;
use style::values::computed::{CSSPixelLength, TextDecorationLine};

use crate::color::{Color, ToColorColor as _};
use crate::{FONT_EMBOLDEN_ENABLED, SELECTION_COLOR};

/// Compute the visible vertical range in Parley layout coordinates for an
/// axis-aligned text transform. Returns `None` when the transform rotates or
/// skews text, in which case all lines are painted without vertical culling.
#[inline]
pub(crate) fn line_y_clip_range(
    transform: Affine,
    initial_y: f64,
    clip_rect: Rect,
) -> Option<(f64, f64)> {
    let [_, b, c, d, _, f] = transform.as_coeffs();
    if b == 0.0 && c == 0.0 && d > 0.0 {
        let origin_y = f - initial_y;
        Some(((clip_rect.y0 - origin_y) / d, (clip_rect.y1 - origin_y) / d))
    } else {
        None
    }
}

#[inline]
fn line_outside_y_clip(line: &Line<'_, TextBrush>, y_clip: Option<(f64, f64)>) -> bool {
    let Some((y_min, y_max)) = y_clip else {
        return false;
    };
    let m = line.metrics();
    let margin = m.line_height.max(16.0) as f64;
    (m.block_max_coord as f64 + margin) < y_min || (m.block_min_coord as f64 - margin) > y_max
}

#[inline]
pub(crate) fn has_unblurred_text_shadow(styles: &ComputedValues) -> bool {
    styles
        .get_inherited_text()
        .text_shadow
        .0
        .iter()
        .any(|shadow| shadow.blur.px() == 0.0)
}

#[derive(Clone, Copy)]
struct ResolvedRunStyle {
    node_id: NodeId,
    text_color: Color,
    text_decoration_color: Color,
    has_underline: bool,
    has_strikethrough: bool,
}

#[inline]
fn resolve_run_style(node_id: NodeId, styles: &ComputedValues) -> ResolvedRunStyle {
    let itext_styles = styles.get_inherited_text();
    let text_styles = styles.get_text();
    let text_color = itext_styles.color.as_color_color();
    let text_decoration_line = text_styles.text_decoration_line;
    let has_underline = text_decoration_line.contains(TextDecorationLine::UNDERLINE);
    let has_strikethrough = text_decoration_line.contains(TextDecorationLine::LINE_THROUGH);
    let text_decoration_color = if has_underline || has_strikethrough {
        text_styles
            .text_decoration_color
            .as_absolute()
            .map(ToColorColor::as_color_color)
            .unwrap_or(text_color)
    } else {
        text_color
    };
    ResolvedRunStyle {
        node_id,
        text_color,
        text_decoration_color,
        has_underline,
        has_strikethrough,
    }
}

/// Draw the backgrounds of inline elements (e.g. `<span style="background: ...">`).
///
/// Each glyph run carries the node id of the innermost inline element it belongs to
/// (via its brush). We look up that node's `background-color` and, if non-transparent,
/// fill a rectangle covering the run's advance and its font's ascent/descent so that the
/// background sits behind the text.
///
/// The inline root's own background is painted separately (as a normal block box), so
/// runs belonging to the root are skipped to avoid drawing it twice.
///
/// Returns `true` if any visited non-root inline run has an unblurred `text-shadow`,
/// allowing `stroke_text` to skip its shadow pass when no shadows are present.
pub(crate) fn draw_inline_backgrounds<'a>(
    scene: &mut impl PaintScene,
    lines: impl Iterator<Item = Line<'a, TextBrush>>,
    doc: &BaseDocument,
    transform: Affine,
    inline_root_id: NodeId,
    y_clip: Option<(f64, f64)>,
) -> bool {
    let mut has_inline_text_shadow = false;
    let mut last_transparent_id: Option<NodeId> = None;

    for line in lines {
        if line_outside_y_clip(&line, y_clip) {
            continue;
        }
        for item in line.items() {
            let PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                continue;
            };

            let node_id = glyph_run.style().brush.id;
            if node_id == inline_root_id || last_transparent_id == Some(node_id) {
                continue;
            }

            let Some(styles) = doc.get_node(node_id).and_then(|node| node.primary_styles()) else {
                continue;
            };

            if !has_inline_text_shadow && has_unblurred_text_shadow(&**styles) {
                has_inline_text_shadow = true;
            }

            let current_color = styles.clone_color();
            let bg_color = styles
                .get_background()
                .background_color
                .resolve_to_absolute(&current_color)
                .as_srgb_color();
            if bg_color == Color::TRANSPARENT {
                last_transparent_id = Some(node_id);
                continue;
            }

            let metrics = glyph_run.run().metrics();
            let x = glyph_run.offset() as f64;
            let w = glyph_run.advance() as f64;
            let baseline = glyph_run.baseline() as f64;
            let y0 = baseline - metrics.ascent as f64;
            let y1 = baseline + metrics.descent as f64;
            let rect = Rect::new(x, y0, x + w, y1);

            // `border-radius` applies to an inline box's background too. Filling
            // a plain rect made the application's inline code chips; styled
            // `rounded-[5px] border bg-base-300`; render as hard-edged squares
            // sitting behind their text, which is what they were reported as.
            //
            // Resolved the same way `create_css_rect` does it for a block box:
            // percentages against the box being painted, each corner clamped so
            // opposite radii cannot overlap.
            let s_border = styles.get_border();
            let resolve_w = CSSPixelLength::new(rect.width() as f32);
            let resolve_h = CSSPixelLength::new(rect.height() as f32);
            let resolve = |radius: &style::values::computed::BorderCornerRadius| -> (f64, f64) {
                (
                    radius.0.width.0.resolve(resolve_w).px() as f64,
                    radius.0.height.0.resolve(resolve_h).px() as f64,
                )
            };
            let corners = [
                resolve(&s_border.border_top_left_radius),
                resolve(&s_border.border_top_right_radius),
                resolve(&s_border.border_bottom_right_radius),
                resolve(&s_border.border_bottom_left_radius),
            ];

            // Kurbo's uniform radii are enough here: a chip's corners are the
            // same in practice, and taking the smallest keeps an over-large
            // radius from swallowing a short run.
            let limit = (rect.width().min(rect.height()) / 2.0).max(0.0);
            let radius = corners
                .iter()
                .flat_map(|(x, y)| [*x, *y])
                .fold(f64::INFINITY, f64::min)
                .min(limit);

            if radius > 0.0 {
                scene.fill(
                    Fill::NonZero,
                    transform,
                    bg_color,
                    None,
                    &RoundedRect::from_rect(rect, radius),
                );
            } else {
                scene.fill(Fill::NonZero, transform, bg_color, None, &rect);
            }
        }
    }

    has_inline_text_shadow
}

/// Whether to enable skrifa glyph hinting for a given display scale.
///
/// Apple platforms do not use TrueType/autohint hinting, and HiDPI displays
/// (`scale >= 1.5`) render unhinted outlines cleanly. Passing `hint = true`
/// into Vello also triggers `HintingInstance::reconfigure` and full GSUB
/// `GlyphStyleMap` construction on every font switch each frame.
#[inline]
fn should_hint_glyphs(scale: f64) -> bool {
    !FONT_EMBOLDEN_ENABLED
        && !cfg!(any(target_os = "macos", target_os = "ios"))
        && scale < 1.5
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn stroke_text<'a>(
    scene: &mut impl PaintScene,
    lines: impl Iterator<Item = Line<'a, TextBrush>> + Clone,
    doc: &BaseDocument,
    transform: Affine,
    scale: f64,
    has_text_shadow: bool,
    root_style: Option<(NodeId, &ComputedValues)>,
    y_clip: Option<(f64, f64)>,
) {
    stroke_text_with_alpha(
        scene,
        lines,
        doc,
        transform,
        scale,
        1.0,
        has_text_shadow,
        root_style,
        y_clip,
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn stroke_text_with_alpha<'a>(
    scene: &mut impl PaintScene,
    lines: impl Iterator<Item = Line<'a, TextBrush>> + Clone,
    doc: &BaseDocument,
    transform: Affine,
    scale: f64,
    alpha: f32,
    has_text_shadow: bool,
    root_style: Option<(NodeId, &ComputedValues)>,
    y_clip: Option<(f64, f64)>,
) {
    let hint = should_hint_glyphs(scale);

    // Paint all glyph shadows before any foreground glyphs.
    if has_text_shadow && alpha != 0.0 {
        for line in lines.clone() {
            if line_outside_y_clip(&line, y_clip) {
                continue;
            }
            for item in line.items() {
                let PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                    continue;
                };
                let styles = doc
                    .get_node(glyph_run.style().brush.id)
                    .unwrap()
                    .primary_styles()
                    .unwrap();
                let itext_styles = styles.get_inherited_text();
                let run = glyph_run.run();

                // The first listed shadow paints on top of subsequent shadows.
                for shadow in itext_styles.text_shadow.0.iter().rev() {
                    // Blur requires a separate implementation.
                    if shadow.blur.px() != 0.0 {
                        continue;
                    }

                    let shadow_color = shadow
                        .color
                        .resolve_to_absolute(&itext_styles.color)
                        .as_srgb_color();
                    if shadow_color.components[3] == 0.0 {
                        continue;
                    }

                    let font_size = run.font_size();
                    let glyph_xform = run
                        .synthesis()
                        .skew()
                        .map(|angle| Affine::skew(angle.to_radians().tan() as f64, 0.0));
                    let embolden = if FONT_EMBOLDEN_ENABLED {
                        let fs = font_size as f64 / scale;
                        kurbo::Vec2::new((0.015125 * fs).min(0.3), (0.0121 * fs).min(0.3))
                    } else {
                        kurbo::Vec2::default()
                    };

                    // CSS offsets become stored layout units before transformation.
                    let shadow_transform = transform
                        * Affine::translate((
                            shadow.horizontal.px() as f64 * scale,
                            shadow.vertical.px() as f64 * scale,
                        ));

                    scene.draw_glyphs(
                        run.font(),
                        font_size,
                        hint,
                        run.normalized_coords(),
                        embolden,
                        Fill::NonZero,
                        &anyrender::Paint::from(shadow_color),
                        alpha,
                        shadow_transform,
                        glyph_xform,
                        glyph_run.positioned_glyphs().map(|glyph| anyrender::Glyph {
                            id: glyph.id as _,
                            x: glyph.x,
                            y: glyph.y,
                        }),
                    );
                }
            }
        }
    }

    let root_resolved = root_style.map(|(id, styles)| resolve_run_style(id, styles));
    let mut cached_style: Option<ResolvedRunStyle> = root_resolved;

    for line in lines {
        if line_outside_y_clip(&line, y_clip) {
            continue;
        }
        for item in line.items() {
            if let PositionedLayoutItem::GlyphRun(glyph_run) = item {
                let run = glyph_run.run();
                let font = run.font();
                let font_size = run.font_size();
                let metrics = run.metrics();
                let brush_id = glyph_run.style().brush.id;
                let synthesis = run.synthesis();
                let glyph_xform = synthesis
                    .skew()
                    .map(|angle| Affine::skew(angle.to_radians().tan() as f64, 0.0));

                // Resolve styles, fast-pathing consecutive runs and the root element.
                let resolved = if let Some(cached) = cached_style
                    && cached.node_id == brush_id
                {
                    cached
                } else if let Some(root) = root_resolved
                    && root.node_id == brush_id
                {
                    cached_style = Some(root);
                    root
                } else {
                    let styles = doc.get_node(brush_id).unwrap().primary_styles().unwrap();
                    let resolved = resolve_run_style(brush_id, &**styles);
                    cached_style = Some(resolved);
                    resolved
                };

                let embolden = if FONT_EMBOLDEN_ENABLED {
                    let fs = font_size as f64 / scale;
                    kurbo::Vec2::new((0.015125 * fs).min(0.3), (0.0121 * fs).min(0.3))
                } else {
                    kurbo::Vec2::default()
                };

                scene.draw_glyphs(
                    font,
                    font_size,
                    hint,
                    run.normalized_coords(),
                    embolden,
                    Fill::NonZero,
                    &anyrender::Paint::from(resolved.text_color),
                    alpha,
                    transform,
                    glyph_xform,
                    glyph_run.positioned_glyphs().map(|glyph| anyrender::Glyph {
                        id: glyph.id as _,
                        x: glyph.x,
                        y: glyph.y,
                    }),
                );

                if resolved.has_underline || resolved.has_strikethrough {
                    let text_decoration_brush = anyrender::Paint::from(resolved.text_decoration_color);
                    let mut draw_decoration_line =
                        |offset: f32, size: f32, brush: &anyrender::Paint| {
                            let x = glyph_run.offset() as f64;
                            let w = glyph_run.advance() as f64;
                            let y = (glyph_run.baseline() - offset + size / 2.0) as f64;
                            let line = kurbo::Line::new((x, y), (x + w, y));
                            scene.stroke(&Stroke::new(size as f64), transform, brush, None, &line)
                        };

                    if resolved.has_underline {
                        let offset = metrics.underline_offset;
                        let size = metrics.underline_size;

                        // TODO: intercept line when crossing an descending character like "gqy"
                        draw_decoration_line(offset, size, &text_decoration_brush);
                    }
                    if resolved.has_strikethrough {
                        let offset = metrics.strikethrough_offset;
                        let size = metrics.strikethrough_size;

                        draw_decoration_line(offset, size, &text_decoration_brush);
                    }
                }
            }
        }
    }
}

/// Draw selection highlight rectangles for the given byte range in a layout.
/// Uses Parley's Selection type for accurate geometry calculation.
pub(crate) fn draw_text_selection(
    scene: &mut impl PaintScene,
    layout: &Layout<TextBrush>,
    transform: Affine,
    selection_start: usize,
    selection_end: usize,
) {
    let anchor = Cursor::from_byte_index(layout, selection_start, Affinity::Downstream);
    let focus = Cursor::from_byte_index(layout, selection_end, Affinity::Downstream);
    let selection = Selection::new(anchor, focus);

    selection.geometry_with(layout, |rect, _line_idx| {
        let rect = kurbo::Rect::new(rect.x0, rect.y0, rect.x1, rect.y1);
        scene.fill(Fill::NonZero, transform, SELECTION_COLOR, None, &rect);
    });
}
