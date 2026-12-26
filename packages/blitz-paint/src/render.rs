mod background;
mod border;
mod box_shadow;
mod clip_path;
mod form_controls;
mod mask;

use std::collections::HashMap;
use std::sync::Arc;

use super::kurbo_css::CssBox;
use crate::color::{Color, ToColorColor};
use crate::debug_overlay::render_debug_overlay;
use crate::filters::convert_filters;
use crate::kurbo_css::NonUniformRoundedRectRadii;
use crate::layers::{LayerManager, LayerSite};
use crate::sizing::compute_object_fit;
use crate::{CustomWidgetSceneMap, SELECTION_COLOR};
use anyrender::{PaintScene, Scene};
use blitz_dom::node::{
    ListItemLayout, ListItemLayoutPosition, Marker, NodeData, RasterImageData, TextInputData,
    TextNodeData,
};
use blitz_dom::{BaseDocument, ElementData, Node, NodeId, local_name};
use blitz_traits::devtools::DevtoolSettings;

use style::values::computed::{BorderCornerRadius, ColorOrAuto};
use style::{
    dom::TElement,
    properties::{
        ComputedValues, generated::longhands::visibility::computed_value::T as StyloVisibility,
    },
    values::{
        computed::{CSSPixelLength, Overflow},
        specified::image::ImageRendering,
    },
};

use kurbo::{self, Affine, Insets, Point, Rect, Size, Stroke, Vec2};
use peniko::{self, Fill, ImageData, ImageSampler};
use style::values::generics::color::GenericColor;
use taffy::Layout;

/// A short-lived struct which holds a bunch of parameters for rendering a scene so
/// that we don't have to pass them down as parameters
pub struct BlitzDomPainter<'dom, 'a> {
    /// Input parameters (read only) for generating the Scene
    pub(crate) dom: &'dom BaseDocument,
    pub(crate) scale: f64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Origin of this document within the scene, in **device** pixels.
    ///
    /// Device, not logical: `render_element` and the viewport cull both use
    /// these raw, and `draw_sub_document` derives them from a content box that
    /// is already scaled. The root background rect used to multiply them by
    /// `scale` as well, which put a sub-document's page background at twice its
    /// offset while its contents painted correctly.
    pub(crate) initial_x: f64,
    pub(crate) initial_y: f64,
    /// Visible document-space rectangle. This differs from the output surface
    /// when diagnostics translate a crop to the surface origin.
    pub(crate) viewport_clip_rect: Rect,
    /// Seconds on the document animation clock.
    pub(crate) animation_time: f64,
    /// The id of the document's root element (cached to avoid re-resolving it for every element)
    pub(crate) root_element_id: Option<NodeId>,
    /// Scrollbar hover/drag state, resolved once per scene like the root element
    #[cfg(feature = "scrollbars")]
    pub(crate) hovered_scrollbar: Option<blitz_dom::node::ScrollbarRef>,
    #[cfg(feature = "scrollbars")]
    pub(crate) scrollbar_drag_target: Option<blitz_dom::node::ScrollbarRef>,
    pub(crate) layer_manager: LayerManager,
    /// Cached selection ranges for O(1) lookup: node_id -> (start_offset, end_offset)
    pub(crate) selection_ranges: HashMap<NodeId, (usize, usize)>,

    // Pre-computed `Scene`s for each CustomWidget
    pub(crate) custom_widget_scenes: &'a CustomWidgetSceneMap,
}

impl<'dom, 'a> BlitzDomPainter<'dom, 'a> {
    /// Create a new BlitzDomPainter for the given document
    // Same eight arguments as `paint_scene_at_time`, for the same reason, and
    // they should be grouped in the same change rather than separately.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        dom: &'dom BaseDocument,
        scale: f64,
        width: u32,
        height: u32,
        initial_x: f64,
        initial_y: f64,
        custom_widget_scenes: &'a CustomWidgetSceneMap,
        animation_time: f64,
    ) -> Self {
        Self::new_with_clip(
            dom,
            scale,
            width,
            height,
            initial_x,
            initial_y,
            Rect::new(
                0.0,
                0.0,
                f64::from(width) * scale,
                f64::from(height) * scale,
            ),
            custom_widget_scenes,
            animation_time,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_with_clip(
        dom: &'dom BaseDocument,
        scale: f64,
        width: u32,
        height: u32,
        initial_x: f64,
        initial_y: f64,
        viewport_clip_rect: Rect,
        custom_widget_scenes: &'a CustomWidgetSceneMap,
        animation_time: f64,
    ) -> Self {
        let selection_ranges: HashMap<NodeId, (usize, usize)> = dom
            .get_text_selection_ranges()
            .into_iter()
            .map(|(node_id, start, end)| (node_id, (start, end)))
            .collect();

        let layer_manager = LayerManager::default();
        let root_element_id = dom.try_root_element().map(|el| el.id);

        Self {
            dom,
            scale,
            width,
            height,
            initial_x,
            initial_y,
            viewport_clip_rect,
            animation_time,
            root_element_id,
            #[cfg(feature = "scrollbars")]
            hovered_scrollbar: dom.hovered_scrollbar(),
            #[cfg(feature = "scrollbars")]
            scrollbar_drag_target: dom.scrollbar_drag_target(),
            layer_manager,
            selection_ranges,
            custom_widget_scenes,
        }
    }

    /// Draw the current tree to current render surface
    /// Eventually we'll want the surface itself to be passed into the render function, along with things like the viewport
    ///
    /// This assumes styles are resolved and layout is complete.
    /// Make sure you do those before trying to render
    pub fn paint_scene(&self, scene: &mut impl PaintScene) {
        if self.dom.has_pending_critical_resources() {
            return;
        }

        // Simply render the document (the root element (note that this is not the same as the root node)))
        // scene.reset();
        let viewport_scroll = self.dom.as_ref().viewport_scroll();

        // A document without a root element (e.g. an empty iframe sub-document) has
        // nothing to paint.
        let Some(root_element) = self.dom.as_ref().try_root_element() else {
            return;
        };
        let root_id = root_element.id;
        if !self.dom.stash_paint {
            self.dom
                .paint_revision
                .set(self.dom.paint_revision.get().saturating_add(1));
        }
        // `width`/`height` are device pixels; the root element's layout is in CSS
        // pixels. Taking the max of the two unscaled compared different units,
        // so on a HiDPI display a document taller than the viewport had its
        // page background stop half way down.
        let layout_w = root_element.final_layout().size.width * self.scale as f32;
        let layout_h = root_element.final_layout().size.height * self.scale as f32;
        let bg_width = (self.width as f32).max(layout_w);
        let bg_height = (self.height as f32).max(layout_h);

        let background_color = {
            let html_color = root_element
                .primary_styles()
                .map(|s| s.clone_background_color())
                .unwrap_or(GenericColor::TRANSPARENT_BLACK);
            if html_color == GenericColor::TRANSPARENT_BLACK {
                root_element
                    .children
                    .iter()
                    .find_map(|id| {
                        self.dom
                            .as_ref()
                            .get_node(*id)
                            .filter(|node| node.data.is_element_with_tag_name(&local_name!("body")))
                    })
                    .and_then(|body| body.primary_styles())
                    .map(|style| {
                        let current_color = style.clone_color();
                        style
                            .clone_background_color()
                            .resolve_to_absolute(&current_color)
                    })
            } else {
                let current_color = root_element.primary_styles().unwrap().clone_color();
                Some(html_color.resolve_to_absolute(&current_color))
            }
        };

        // A transparent html and body paint nothing over the cleared buffer.
        // That buffer is black, so black text has no ink. The initial canvas
        // is white when neither background is opaque.
        let bg_color = background_color
            .map(|color| color.as_srgb_color())
            .filter(|color| color.components[3] != 0.0)
            .unwrap_or_else(|| Color::new([1.0, 1.0, 1.0, 1.0]));
        let rect = Rect::from_origin_size(
            (self.initial_x, self.initial_y),
            (bg_width as f64, bg_height as f64),
        );
        scene.fill(Fill::NonZero, Affine::IDENTITY, bg_color, None, &rect);

        // The root clip rectangle is the viewport (in screen coordinates, with the
        // initial offset already subtracted). Elements outside of this are culled, and
        // scrollports narrow this rectangle further for their descendants.
        //
        // `width`/`height` are physical pixels, while the boxes tested against
        // this rectangle are laid out in CSS pixels and then scaled. Building
        // the rectangle from the unscaled numbers culls everything past
        // `width / scale`, which on a HiDPI display silently drops the right
        // and bottom of the page.
        self.render_element(
            scene,
            root_id,
            Affine::translate(Vec2 {
                x: self.initial_x - (viewport_scroll.x * self.scale),
                y: self.initial_y - (viewport_scroll.y * self.scale),
            }),
            self.viewport_clip_rect,
        );

        // Render debug overlay
        if self.dom.devtools().highlight_hover {
            if let Some(node_id) = self.dom.as_ref().get_hover_node_id() {
                render_debug_overlay(
                    scene,
                    self.dom,
                    node_id,
                    self.scale,
                    self.initial_x,
                    self.initial_y,
                );
            }
        }
        if let Some(node_id) = self.dom.devtools().highlight_node {
            // Only nodes with element data have a layout to visualise
            if self
                .dom
                .as_ref()
                .get_node(node_id)
                .is_some_and(|node| node.element_data().is_some())
            {
                render_debug_overlay(
                    scene,
                    self.dom,
                    node_id,
                    self.scale,
                    self.initial_x,
                    self.initial_y,
                );
            }
        }

        // Every layer this scene wanted has now been asked for, so the counts
        // are final. Published here rather than on drop so a painter kept alive
        // past the scene does not delay the reading.
        self.layer_manager.publish();
    }

    /// Renders a node, but is guaranteed that the node is an element
    /// This is because the font_size is calculated from layout resolution and all text is rendered directly here, instead
    /// of a separate text stroking phase.
    ///
    /// In Blitz, text styling gets its attributes from its container element/resolved styles
    /// In other libraries, text gets its attributes from a `text` element - this is not how HTML works.
    ///
    /// Approaching rendering this way guarantees we have all the styles we need when rendering text with not having
    /// to traverse back to the parent for its styles, or needing to pass down styles
    fn render_element(
        &self,
        scene: &mut impl PaintScene,
        node_id: NodeId,
        parent_style_transform: Affine,
        clip_rect: Rect,
    ) {
        // A cached paint or hoisted child list can name a node that the
        // detached-node sweep has since freed; a freed node paints nothing.
        let Some(node) = self.dom.as_ref().tree().get(node_id) else {
            #[cfg(feature = "tracing")]
            tracing::warn!(%node_id, "Skipping stale paint child in render_element");
            return;
        };

        if self.dom.stash_paint {
            let opaque = matches!(
                node.local_name().as_ref(),
                "canvas" | "video" | "iframe" | "web-view"
            );
            #[cfg(feature = "custom-widget")]
            let opaque = opaque
                || node
                    .element_data()
                    .and_then(|el| el.custom_widget_data())
                    .is_some();
            if opaque || self.dom.stash_sensitive(node_id) {
                return;
            }
        }
        // Early return if the element is hidden
        if matches!(node.style().display, taffy::Display::None) {
            return;
        }

        // Only draw elements with a style
        let Some(styles) = node.primary_styles() else {
            return;
        };

        // Hide inputs with type=hidden
        // Implemented here rather than using the style engine for performance reasons
        if node.local_name() == "input" && node.attr(local_name!("type")) == Some("hidden") {
            return;
        }

        // Hide elements with a visibility style other than visible
        if styles.get_inherited_box().visibility != StyloVisibility::Visible {
            return;
        }

        let effects = styles.get_effects();
        let opacity = effects.opacity;
        if opacity == 0.0 {
            return;
        }
        let has_opacity = opacity < 1.0;

        // TODO: account for overflow_x vs overflow_y
        let overflow_x = styles.get_box().overflow_x;
        let overflow_y = styles.get_box().overflow_y;
        let Some(element) = node.element_data() else {
            return;
        };
        let is_image = element.raster_image_data().is_some();
        let is_sub_doc = element.sub_doc_data().is_some();
        let is_text_input = element.text_input_data().is_some();
        // The root element's overflow is propagated to the viewport (which is clipped by the
        // window/surface bounds), so the root element must not clip its own overflow.
        let is_root_element = self.root_element_id == Some(node_id);
        let should_clip = !is_root_element
            && (is_image
                || is_sub_doc
                || is_text_input
                || !matches!(overflow_x, Overflow::Visible)
                || !matches!(overflow_y, Overflow::Visible));

        // Apply padding/border offset to inline root
        let taffy::Layout {
            size,
            border,
            padding,
            location,
            ..
        } = *node.final_layout();
        let box_position = Vec2::new(location.x as f64, location.y as f64) * self.scale;
        // Device pixels, like `box_position` and everything else derived here.
        // This used to be the raw CSS-pixel layout size against a scaled
        // origin, so `border_box` was half a rectangle in each unit and every
        // reader had to know to rescale one of its dimensions.
        let box_size = Size::new(
            size.width as f64 * self.scale,
            size.height as f64 * self.scale,
        );
        let border_box = Rect::from_origin_size(box_position.to_point(), box_size);
        let scaled_pb = (padding + border).map(f64::from);
        let content_position = kurbo::Point {
            x: scaled_pb.left,
            y: scaled_pb.top,
        };
        let content_box_size = kurbo::Size {
            width: (size.width as f64 - scaled_pb.left - scaled_pb.right) * self.scale,
            height: (size.height as f64 - scaled_pb.top - scaled_pb.bottom) * self.scale,
        };

        // Don't render things that are out of view
        let overflow = *node.scrollable_overflow();
        let transform = parent_style_transform
            * Affine::translate(box_position)
            * node.transform().unwrap_or_default();

        let screen_transform = Affine::translate(Vec2 {
            x: -self.initial_x,
            y: -self.initial_y,
        }) * transform;
        // `border_box` cannot be union'd in as-is: it sits at `box_position` in
        // the parent's coordinates, while `overflow` is node-local starting at
        // the origin and `screen_transform` already carries `box_position`.
        // Union'ing the two mixes coordinate spaces, and the transform then adds
        // the node's position a second time; inflating the bounding box toward
        // twice the node's offset, so elements far down a page never satisfy the
        // cull test and get painted while entirely off screen.
        //
        // Its purpose is only to be a floor for a node whose overflow has not
        // been resolved yet (`scrollable_overflow` starts at ZERO, and culling
        // on that would drop the node entirely). Expressed in the same space as
        // `overflow`; node-local, device pixels; it is exactly the rect
        // `resolve_transforms` seeds the overflow with, so it keeps working as a
        // fallback and contributes nothing once the real value is in.
        let local_border_box = Rect::new(0.0, 0.0, box_size.width, box_size.height);
        let screen_bbox = screen_transform.transform_rect_bbox(overflow.union(local_border_box));

        // Cull elements that fall entirely outside the current clip rectangle. In addition to
        // the viewport, `clip_rect` is narrowed by any ancestor scrollport (see below), so this
        // also culls elements scrolled out of view inside a clipping/scrolling container.
        if screen_bbox.x1 < clip_rect.x0
            || screen_bbox.x0 > clip_rect.x1
            || screen_bbox.y1 < clip_rect.y0
            || screen_bbox.y0 > clip_rect.y1
        {
            return;
        }

        // Optimise zero-area (/very small area) clips by not rendering at all
        let clip_area = content_box_size.width * content_box_size.height;
        let overflow_area =
            node.scrollable_overflow().width() * node.scrollable_overflow().height();
        if should_clip && clip_area < 0.01 && overflow_area < 0.01 {
            return;
        }

        #[cfg(feature = "custom-widget")]
        let custom_widget_scene = self.custom_widget_scenes.get(&(self.dom.id(), node_id));
        #[cfg(not(feature = "custom-widget"))]
        let custom_widget_scene = None;

        // Apply CSS transform property (where transforms are 2d)

        let mut cx = self.element_cx(
            node,
            element,
            &**styles,
            *node.final_layout(),
            transform,
            custom_widget_scene,
        );

        // A clip that clips nothing still costs a full layer.
        //
        // `should_clip` asks whether the box *may* clip; any `overflow` other
        // than `visible` sets it; and Tailwind-shaped CSS puts `overflow-hidden`
        // on wrappers defensively, so on a real page most of these boxes have
        // nothing sticking out of them. Every one still pushed a layer, and a
        // layer is the most expensive thing in a frame: a `render_to_texture`, a
        // separate composite, and a region the rasteriser holds on its own. An
        // audit of pathscale.com found 73 of 80 clipped nothing at all.
        //
        // The conditions are deliberately narrow, because getting this wrong
        // draws content that should have been cut off; a visible defect, not a
        // slow frame:
        //
        // - zero border width, so the padding box the clip uses is exactly the
        //   border box `scrollable_overflow` is measured against. With a border
        //   the two differ and the comparison is unsound, since
        //   `scrollable_overflow` starts as the border box by construction and
        //   so can never be shown to fit inside a smaller padding box.
        // - no corner radius, since a rounded clip cuts the corners even when
        //   the content fits the rectangle.
        // - not an image, sub-document or text input: those clip for their own
        //   reasons rather than because of `overflow`.
        // - not scrolled, because a scroll offset moves content under the clip
        //   without changing the overflow rect.
        //
        // `should_clip` itself is untouched: it still narrows `child_clip_rect`
        // below, and that culling is free and must keep happening.
        let needs_clip_layer = should_clip && {
            let overflow_rect = *node.scrollable_overflow();
            let bw = cx.frame.border_width;
            let radii = cx.frame.border_radii;
            let scroll = node.scroll_offset();

            let square = bw.x0 == 0.0
                && bw.x1 == 0.0
                && bw.y0 == 0.0
                && bw.y1 == 0.0
                && radii.top_left.y == 0.0
                && radii.top_left.x == 0.0
                && radii.top_right.y == 0.0
                && radii.top_right.x == 0.0
                && radii.bottom_left.y == 0.0
                && radii.bottom_left.x == 0.0
                && radii.bottom_right.y == 0.0
                && radii.bottom_right.x == 0.0;

            let unscrolled = scroll.x == 0.0 && scroll.y == 0.0;

            let fits = overflow_rect.x0 >= -0.01
                && overflow_rect.y0 >= -0.01
                && overflow_rect.x1 <= border_box.width() + 0.01
                && overflow_rect.y1 <= border_box.height() + 0.01;

            is_image || is_sub_doc || is_text_input || !square || !unscrolled || !fits
        };

        // If this element clips its overflow it establishes a scrollport: narrow the clip
        // rectangle passed to descendants to the visible (clipped) region so that content
        // scrolled out of view is culled rather than drawn and clipped away. The box used
        // here matches the clip applied to the content below.
        let child_clip_rect = if should_clip {
            // The rect, not the path. Only the bounding box was ever wanted
            // here, and a rounded box's bounding box is exactly this rect, so
            // building the bezier and throwing away everything but its extent
            // allocated a path per clipping element per frame for nothing.
            let clip_box = if is_text_input {
                cx.frame.content_box
            } else {
                cx.frame.padding_box
            };
            clip_rect.intersect(screen_transform.transform_rect_bbox(clip_box))
        } else {
            clip_rect
        };

        // Compute clip-path (if any) and wrap all rendering in a clip layer.
        //
        // The shape is only read when the layer is actually pushed, and the
        // layer is only pushed when the element has a `clip-path`. Building the
        // border box unconditionally as a fallback therefore allocated a
        // `BezPath`, transformed it, and handed it to a function that returns
        // before looking at it; once per element, every frame, for the
        // overwhelming majority of elements, which have no `clip-path` at all.
        //
        // `BezPath::new` wraps `Vec::new`, so the unused branch does not
        // allocate.
        let clip_path_shape = cx.clip_path_shape();
        let has_clip_path = clip_path_shape.is_some();
        let mut clip_path_for_layer = clip_path_shape.unwrap_or_default();
        if has_clip_path {
            clip_path_for_layer.apply_affine(Affine::scale(self.scale));
        }

        // clip-path clip layer
        self.layer_manager.maybe_with_layer(
            scene,
            LayerSite::ClipPath,
            has_clip_path,
            1.0,
            cx.transform,
            &clip_path_for_layer,
            None,
            None,
            |scene| {
                // Inside the clip, because `clip-path` clips the element it is
                // applied to and that includes its outline and its outset
                // shadow. Drawing them before the layer was pushed left both
                // unclipped, which is invisible until something has a clip that
                // removes the element entirely: the sr-only pattern every
                // component library hides a real control with is
                // `clip-path: inset(50%)` on a 1px box, and the user-agent
                // sheet gives a focused input a 2px outline. Focusing one then
                // painted a blue mark beside the switch it was meant to be
                // invisible behind.
                cx.draw_outset_box_shadow(scene);

                // If the element has a CSS `mask`, then push an isolation layer for the
                // masked content. The mask is applied when the layer is popped below.
                let mask_layer_pushed = cx.maybe_push_css_mask_layer(scene);
                // `cx.transform` is mutated to apply scroll offsets while drawing content.
                // Save it so that the mask can be drawn untransformed by scroll offsets.
                let unscrolled_transform = cx.transform;

                let filter = convert_filters(&effects.filter.0).map(Arc::new);
                let backdrop_filter = convert_filters(&effects.backdrop_filter.0).map(Arc::new);

                // Adjust effect layer clip by filter expansion area
                //
                // Returns a rectangle centered at the origin representing how much the filter
                // expands the processing region in each direction. The rect coordinates are:
                // - x0: negative left expansion
                // - y0: negative top expansion
                // - x1: positive right expansion
                // - y1: positive bottom expansion
                let filter_expansion_area = filter
                    .as_ref()
                    .map(|f| f.expansion_rect())
                    .unwrap_or(Rect::ZERO);

                // Same again: the bounding box of the border-box path is the
                // border box.
                let mut effect_layer_clip = cx.frame.border_box;
                effect_layer_clip.x0 += filter_expansion_area.x0;
                effect_layer_clip.y0 += filter_expansion_area.y0;
                effect_layer_clip.x1 += filter_expansion_area.x1;
                effect_layer_clip.y1 += filter_expansion_area.y1;

                // Opacity/Filter layer if box has opacity or a filter.
                // Clipped to border-box as it needs to include the background and borders.
                self.layer_manager.maybe_with_layer(
                    scene,
                    LayerSite::Effect,
                    has_opacity || filter.is_some() || backdrop_filter.is_some(),
                    opacity,
                    cx.transform,
                    &effect_layer_clip,
                    filter,
                    backdrop_filter,
                    |scene| {
                        cx.draw_background(scene);
                        cx.draw_inset_box_shadow(scene);
                        cx.draw_table_row_backgrounds(scene);
                        cx.draw_table_borders(scene);
                        cx.draw_border(scene);
                        cx.stroke_devtools(scene);

                        // Only allocate the clip BezPath when a clip layer will
                        // actually be pushed; `BezPath::new` does not allocate.
                        let clip = if needs_clip_layer {
                            if is_text_input {
                                cx.frame.content_box_path()
                            } else {
                                cx.frame.padding_box_path()
                            }
                        } else {
                            kurbo::BezPath::new()
                        };

                        // Clip layer if box requires clipping. Opacity set to 1.0
                        self.layer_manager.maybe_with_layer(
                            scene,
                            LayerSite::Overflow,
                            needs_clip_layer,
                            1.0, // opacity
                            cx.transform,
                            &clip,
                            None,
                            None,
                            |scene| {
                                // Now that background has been drawn, offset pos and cx in order to draw our contents scrolled
                                let content_position = Point {
                                    x: content_position.x - node.scroll_offset().x,
                                    y: content_position.y - node.scroll_offset().y,
                                };

                                cx.transform = cx.transform.then_translate(Vec2 {
                                    x: -node.scroll_offset().x * self.scale,
                                    y: -node.scroll_offset().y * self.scale,
                                });
                                cx.draw_image(scene);
                                #[cfg(feature = "svg")]
                                cx.draw_svg(scene);
                                #[cfg(feature = "custom-widget")]
                                cx.draw_custom_widget(scene);
                                cx.draw_sub_document(scene);
                                cx.draw_input(scene);
                                cx.draw_text_input_text(scene, content_position, child_clip_rect);
                                cx.draw_inline_layout(scene, content_position, child_clip_rect);
                                cx.draw_marker(scene, content_position);
                                cx.draw_children(scene, cx.transform, child_clip_rect);
                            },
                        );

                        // Overlay scrollbars, drawn unscrolled above the
                        // clipped content.
                        #[cfg(feature = "scrollbars")]
                        {
                            cx.transform = unscrolled_transform;
                            cx.draw_scrollbars(scene);
                        }

                        // Last, because CSS paints an outline over the element
                        // it belongs to rather than under it. It only stopped
                        // mattering while `outline-offset` was ignored and the
                        // ring could never overlap the box: a negative offset
                        // pulls it inside, where a background painted after it
                        // simply erased it.
                        //
                        // Inside the effect layer so opacity and filters apply
                        // to it, and outside the overflow clip because an
                        // outline is not clipped by its own element's overflow.
                        cx.transform = unscrolled_transform;
                        cx.draw_outline(scene);
                    },
                );

                // Apply the CSS `mask` (if any) to the content drawn above
                cx.transform = unscrolled_transform;
                cx.maybe_pop_css_mask_layer(scene, mask_layer_pushed);
            },
        );
    }

    fn render_node(
        &self,
        scene: &mut impl PaintScene,
        node_id: NodeId,
        parent_style_transform: Affine,
        clip_rect: Rect,
    ) {
        let Some(node) = self.dom.as_ref().tree().get(node_id) else {
            #[cfg(feature = "tracing")]
            tracing::warn!(%node_id, "Skipping stale paint child in render_node");
            return;
        };

        match &node.data {
            NodeData::Element(_) | NodeData::AnonymousBlock(_) => {
                self.render_element(scene, node_id, parent_style_transform, clip_rect)
            }
            NodeData::Text(TextNodeData { .. }) => {
                // Text nodes should never be rendered directly
                // (they should always be rendered as part of an inline layout)
                // unreachable!()
            }
            NodeData::Document(_) => {}
            // NodeData::Doctype => {}
            NodeData::Comment { .. } => {} // NodeData::ProcessingInstruction { .. } => {}
            // A fragment has no parent and never enters the box tree, so paint
            // cannot reach one. The arm exists for exhaustiveness, and doing
            // nothing is also what it would mean if it could.
            NodeData::DocumentFragment => {}
            // Shadow roots are transparent: a shadow host's flattened children
            // are the shadow root's children, so the root node itself is never
            // visited during painting.
            NodeData::ShadowRoot(_) => {}
        }
    }

    fn element_cx<'style>(
        &'dom self,
        node: &'dom Node,
        element: &'dom ElementData,
        style: &'style ComputedValues,
        layout: Layout,
        transform: Affine,
        custom_widget_scene: Option<&'a Scene>,
    ) -> ElementCx<'dom, 'a, 'style> {
        let scale = self.scale;

        // todo: maybe cache this so we don't need to constantly be figuring it out
        // It is quite a bit of math to calculate during render/traverse
        // Also! we can cache the bezpaths themselves, saving us a bunch of work
        let frame = create_css_rect(style, &layout, scale);

        ElementCx {
            context: self,
            frame,
            scale,
            style,
            node,
            element,
            transform,
            #[cfg(feature = "svg")]
            svg: element.svg_tree(),
            text_input: element.text_input_data(),
            list_item: element.list_item_data.as_deref(),
            devtools: self.dom.devtools(),
            custom_widget_scene,
        }
    }
}

fn to_image_quality(image_rendering: ImageRendering) -> peniko::ImageQuality {
    match image_rendering {
        ImageRendering::Auto => peniko::ImageQuality::Medium,
        ImageRendering::CrispEdges => peniko::ImageQuality::Low,
        ImageRendering::Pixelated => peniko::ImageQuality::Low,
    }
}

/// Ensure that the `resized_image` field has a correctly sized image
fn to_peniko_image(image: &RasterImageData, quality: peniko::ImageQuality) -> peniko::ImageBrush {
    peniko::ImageBrush {
        image: ImageData {
            data: image.data.clone(),
            format: peniko::ImageFormat::Rgba8,
            width: image.width,
            height: image.height,
            alpha_type: peniko::ImageAlphaType::Alpha,
        },
        sampler: ImageSampler {
            x_extend: peniko::Extend::Repeat,
            y_extend: peniko::Extend::Repeat,
            quality,
            alpha: 1.0,
        },
    }
}

/// A context of loaded and hot data to draw the element from
struct ElementCx<'dom, 'a, 'style> {
    context: &'dom BlitzDomPainter<'dom, 'a>,
    frame: CssBox,
    style: &'style ComputedValues,
    scale: f64,
    node: &'dom Node,
    element: &'dom ElementData,
    transform: Affine,
    #[cfg(feature = "svg")]
    svg: Option<&'dom Arc<usvg::Tree>>,
    text_input: Option<&'dom TextInputData>,
    list_item: Option<&'dom ListItemLayout>,
    devtools: &'dom DevtoolSettings,
    #[cfg_attr(not(feature = "custom-widget"), expect(unused))]
    custom_widget_scene: Option<&'a Scene>,
}

/// A layout rect in CSS pixels as a device-pixel [`Rect`].
fn scaled_rect(rect: &taffy::Rect<f32>, scale: f64) -> Rect {
    Rect::new(
        rect.left as f64 * scale,
        rect.top as f64 * scale,
        rect.right as f64 * scale,
        rect.bottom as f64 * scale,
    )
}

/// Converts parley BoundingBox into peniko Rect
fn convert_rect(rect: &parley::BoundingBox) -> kurbo::Rect {
    peniko::kurbo::Rect::new(rect.x0, rect.y0, rect.x1, rect.y1)
}

impl ElementCx<'_, '_, '_> {
    /// Paint overlay scrollbar thumbs for scroll containers: `overflow:
    /// scroll`, or `auto` when the content overflows (never `hidden`/`clip`,
    /// which scroll only programmatically). Thumbs appear on scroll and fade
    /// out after a delay ([`BaseDocument::scrollbar_opacity`]). Newly
    /// overflowing containers remain visible until their first interaction so
    /// the user can discover that more content is available.
    ///
    /// Geometry comes from [`Node::scrollbar_thumb`], shared with the
    /// thumb-drag hit testing in blitz-dom.
    #[cfg(feature = "scrollbars")]
    fn draw_scrollbars(&self, scene: &mut impl PaintScene) {
        // css-scrollbars-1 scrollbar-color: author thumb/track colors
        use blitz_dom::node::{ScrollbarColor, ScrollbarRef};
        use taffy::AbsoluteAxis;
        let (custom_thumb, custom_track) = match self.node.scrollbar_color() {
            ScrollbarColor::Auto => (None, None),
            ScrollbarColor::Colors { thumb, track } => {
                (Some(thumb.as_srgb_color()), Some(track.as_srgb_color()))
            }
        };

        let drag_target = self.context.scrollbar_drag_target;
        let hovered_thumb = self.context.hovered_scrollbar;

        // scrollbar-color doesn't affect overlay visibility: persistence is
        // UA policy, not author styling.
        let node_id = self.node.id;
        let opacity = self.context.dom.scrollbar_opacity(node_id);
        if opacity == 0.0 {
            return;
        }

        // Default thumb palette for the used color scheme; thumbs paint as
        // fill plus a thin contrast stroke so they read over same-colored
        // content.
        let dark_scheme =
            self.context.dom.viewport().color_scheme == blitz_traits::shell::ColorScheme::Dark;
        let (thumb_rest, thumb_hover, thumb_active, stroke_color) = if dark_scheme {
            (
                Color::from_rgba8(214, 214, 214, 178),
                Color::from_rgba8(190, 190, 190, 222),
                Color::from_rgba8(172, 172, 172, 255),
                Color::from_rgba8(0, 0, 0, 102),
            )
        } else {
            (
                Color::from_rgba8(128, 128, 128, 178),
                Color::from_rgba8(152, 152, 152, 222),
                Color::from_rgba8(170, 170, 170, 255),
                Color::from_rgba8(255, 255, 255, 102),
            )
        };

        // Chromium's hovered/pressed scrollbar contrast ratios.
        const HOVER_CONTRAST: f32 = 1.8;
        const ACTIVE_CONTRAST: f32 = 1.3;

        for axis in [AbsoluteAxis::Vertical, AbsoluteAxis::Horizontal] {
            if !self.node.wants_scrollbar(axis) {
                continue;
            }
            let Some(thumb) = self.node.scrollbar_thumb(axis) else {
                continue;
            };

            let rect = thumb.scale_from_origin(self.scale);

            // Track (only when the author specified a track color)
            if let Some(track_color) = custom_track {
                let padding_box = self.frame.padding_box;
                let track_rect = match axis {
                    AbsoluteAxis::Horizontal => {
                        Rect::new(padding_box.x0, rect.y0, padding_box.x1, rect.y1)
                    }
                    AbsoluteAxis::Vertical => {
                        Rect::new(rect.x0, padding_box.y0, rect.x1, padding_box.y1)
                    }
                };
                scene.fill(
                    Fill::NonZero,
                    self.transform,
                    track_color.multiply_alpha(opacity),
                    None,
                    &track_rect,
                );
            }

            let this = ScrollbarRef { node_id, axis };
            let is_active = drag_target == Some(this);
            let is_hovered = hovered_thumb == Some(this);
            let color = match custom_thumb {
                Some(base) if is_active => crate::color::blend_for_contrast(base, ACTIVE_CONTRAST),
                Some(base) if is_hovered => crate::color::blend_for_contrast(base, HOVER_CONTRAST),
                Some(base) => base,
                None if is_active => thumb_active,
                None if is_hovered => thumb_hover,
                None => thumb_rest,
            };
            let radius = match axis {
                AbsoluteAxis::Horizontal => rect.height() / 2.0,
                AbsoluteAxis::Vertical => rect.width() / 2.0,
            };
            scene.fill(
                Fill::NonZero,
                self.transform,
                color.multiply_alpha(opacity),
                None,
                &rect.to_rounded_rect(radius),
            );
            // Contrast stroke, default thumbs only: an author-specified
            // scrollbar-color is rendered exactly as given.
            if custom_thumb.is_none() {
                let stroke_width = self.scale;
                let stroke_rect = rect.inset(-stroke_width / 2.0);
                scene.stroke(
                    &Stroke::new(stroke_width),
                    self.transform,
                    stroke_color.multiply_alpha(opacity),
                    None,
                    &stroke_rect.to_rounded_rect(radius - stroke_width / 2.0),
                );
            }
        }
    }

    fn draw_inline_layout(&self, scene: &mut impl PaintScene, pos: Point, clip_rect: Rect) {
        if self.node.flags.is_inline_root() {
            let text_layout = self.element
                .inline_layout_data
                .as_ref()
                .unwrap_or_else(|| {
                    panic!("Tried to render node marked as inline root that does not have an inline layout: {:?}", self.node);
                });

            let layout_scale = text_layout.layout.scale() as f64;
            // Honor CSS Box Alignment (`align-content`) for inline roots such as
            // `<button>` or fixed-height block containers.
            let align_content = self.style.get_position().align_content.primary();
            let y_align_px = if align_content == style::values::specified::align::AlignFlags::CENTER
            {
                let text_h_px = (text_layout.layout.height() as f64) * (self.scale / layout_scale);
                (self.frame.content_box.height() - text_h_px).max(0.0) * 0.5
            } else if align_content == style::values::specified::align::AlignFlags::END
                || align_content == style::values::specified::align::AlignFlags::FLEX_END
            {
                let text_h_px = (text_layout.layout.height() as f64) * (self.scale / layout_scale);
                (self.frame.content_box.height() - text_h_px).max(0.0)
            } else {
                0.0
            };
            // Box offsets are CSS pixels; glyphs, backgrounds and selections
            // are in Parley's stored space. Convert only the latter, after
            // translating to the content origin.
            let transform = self.transform
                * Affine::translate((pos.x * self.scale, pos.y * self.scale + y_align_px))
                * Affine::scale(self.scale / layout_scale);

            let y_clip =
                crate::text::line_y_clip_range(transform, self.context.initial_y, clip_rect);

            // When an inline root contains only plain text children (no inline
            // elements or ::before/::after pseudo-elements), every glyph run
            // belongs to the root itself, so `draw_inline_backgrounds` would be
            // a no-op and we can skip the extra pass over all lines.
            let is_plain_text_root = self.node.before().is_none()
                && self.node.after().is_none()
                && self.node.layout_dom_children().iter().all(|&child_id| {
                    matches!(
                        self.context.dom.get_node(child_id).map(|n| &n.data),
                        Some(NodeData::Text(_))
                    )
                });

            // Render inline element backgrounds (e.g. `<span style="background: ...">`)
            // behind the text and selection highlight.
            let has_inline_text_shadow = if is_plain_text_root {
                false
            } else {
                crate::text::draw_inline_backgrounds(
                    scene,
                    text_layout.layout.lines(),
                    self.context.dom,
                    transform,
                    self.node.id,
                    y_clip,
                )
            };

            // Render text selection highlight (if any) using cached selection ranges
            if let Some(&(sel_start, sel_end)) = self.context.selection_ranges.get(&self.node.id) {
                crate::text::draw_text_selection(
                    scene,
                    &text_layout.layout,
                    transform,
                    sel_start,
                    sel_end,
                );
            }

            let has_text_shadow =
                has_inline_text_shadow || crate::text::has_unblurred_text_shadow(self.style);

            // Render text
            crate::text::stroke_text(
                scene,
                text_layout.layout.lines(),
                self.context.dom,
                transform,
                layout_scale,
                has_text_shadow,
                Some((self.node.id, self.style)),
                y_clip,
            );
        }
    }

    fn draw_text_input_text(&self, scene: &mut impl PaintScene, pos: Point, clip_rect: Rect) {
        // Render the text in text inputs
        if let Some(input_data) = self.text_input {
            // For single-line inputs, add an offset to vertically center the text input layout
            // within the content box of it's node.
            let editor_scale = input_data.editor.get_scale() as f64;
            let y_offset = self.node.text_input_v_centering_offset(editor_scale);
            let pos = Point {
                x: pos.x,
                y: pos.y + y_offset,
            };

            // Apply the scroll offset (stored in CSS pixels, scaled here to device pixels) so
            // that the caret stays visible. Single-line inputs scroll horizontally; multi-line
            // inputs scroll vertically.
            let scroll_offset = input_data.scroll_offset as f64 * self.scale;
            let (scroll_x, scroll_y) = if input_data.is_multiline {
                (0.0, scroll_offset)
            } else {
                (scroll_offset, 0.0)
            };

            let transform = self.transform
                * Affine::translate((pos.x * self.scale - scroll_x, pos.y * self.scale - scroll_y));
            let editor_transform = transform * Affine::scale(self.scale / editor_scale);

            if self.node.is_focussed() {
                // Render selection/caret
                for (rect, _line_idx) in input_data.editor.selection_geometry().iter() {
                    scene.fill(
                        Fill::NonZero,
                        editor_transform,
                        SELECTION_COLOR,
                        None,
                        &convert_rect(rect),
                    );
                }
                if (self.animation_time % 1.0) < 0.5
                    && let Some(cursor) = input_data.editor.cursor_geometry(1.5)
                {
                    let color = self.style.get_inherited_text().color;
                    let caret_color = match &self.style.get_inherited_ui().caret_color.0 {
                        ColorOrAuto::Auto => color,
                        ColorOrAuto::Color(caret_color) => caret_color.resolve_to_absolute(&color),
                    };

                    scene.fill(
                        Fill::NonZero,
                        editor_transform,
                        caret_color.as_srgb_color(),
                        None,
                        &convert_rect(&cursor),
                    );
                };
            }

            // Render the editable value, or its placeholder while empty. The
            // placeholder uses the inherited input color at reduced opacity;
            // dedicated ::placeholder styling can refine this later without
            // conflating placeholder text with the form value.
            let placeholder = input_data.editor.text() == "";
            let layout = if placeholder {
                input_data
                    .placeholder_editor
                    .as_ref()
                    .and_then(|editor| editor.try_layout())
                    .unwrap_or_else(|| input_data.editor.try_layout().unwrap())
            } else {
                input_data.editor.try_layout().unwrap()
            };
            let layout_scale = layout.scale() as f64;
            let text_transform = transform * Affine::scale(self.scale / layout_scale);
            let y_clip =
                crate::text::line_y_clip_range(text_transform, self.context.initial_y, clip_rect);
            let has_text_shadow = crate::text::has_unblurred_text_shadow(self.style);
            crate::text::stroke_text_with_alpha(
                scene,
                layout.lines(),
                self.context.dom,
                text_transform,
                layout_scale,
                if placeholder { 0.55 } else { 1.0 },
                has_text_shadow,
                Some((self.node.id, self.style)),
                y_clip,
            );
        }
    }

    fn draw_marker(&self, scene: &mut impl PaintScene, pos: Point) {
        if let Some(ListItemLayout {
            marker,
            position: ListItemLayoutPosition::Outside(layout),
        }) = self.list_item
        {
            // Right align and pad the bullet when rendering outside
            let x_padding = match marker {
                Marker::Char(_) => 8.0,
                Marker::String(_) => 0.0,
            };
            let x_offset = -(layout.full_width() / layout.scale() + x_padding);

            // Align the marker with the baseline of the first line of text in the list item
            let y_offset = if let Some(first_baseline) = self
                .element
                .inline_layout_data
                .as_ref()
                .and_then(|text_layout| {
                    text_layout
                        .layout
                        .lines()
                        .next()
                        .map(|line| line.metrics().baseline / text_layout.layout.scale())
                }) {
                first_baseline - layout.lines().next().unwrap().metrics().baseline / layout.scale()
            } else {
                0.0
            };

            let pos = Point {
                x: pos.x + x_offset as f64,
                y: pos.y + y_offset as f64,
            };

            let layout_scale = layout.scale() as f64;
            let transform = self.transform
                * Affine::translate((pos.x * self.scale, pos.y * self.scale))
                * Affine::scale(self.scale / layout_scale);

            let has_text_shadow = crate::text::has_unblurred_text_shadow(self.style);
            crate::text::stroke_text(
                scene,
                layout.lines(),
                self.context.dom,
                transform,
                layout_scale,
                has_text_shadow,
                Some((self.node.id, self.style)),
                None,
            );
        }
    }

    fn draw_children(
        &self,
        scene: &mut impl PaintScene,
        parent_style_transform: Affine,
        clip_rect: Rect,
    ) {
        // Negative z_index hoisted nodes

        if let Some(hoisted) = &self.node.stacking_context {
            for hoisted_child in hoisted.neg_z_hoisted_children() {
                self.draw_hoisted_child(
                    scene,
                    hoisted_child.node_id,
                    hoisted_child.position,
                    &hoisted_child.clips,
                    parent_style_transform,
                    clip_rect,
                );
            }
        }

        // Regular children
        if let Some(children) = &*self.node.paint_children.borrow() {
            for child_id in children {
                self.render_node(scene, *child_id, parent_style_transform, clip_rect);
            }
        }

        // Positive z_index hoisted nodes
        if let Some(hoisted) = &self.node.stacking_context {
            for hoisted_child in hoisted.pos_z_hoisted_children() {
                self.draw_hoisted_child(
                    scene,
                    hoisted_child.node_id,
                    hoisted_child.position,
                    &hoisted_child.clips,
                    parent_style_transform,
                    clip_rect,
                );
            }
        }
    }

    /// Paint a child that was hoisted into this stacking context, under the
    /// overflow clips of the ancestors it was hoisted past.
    ///
    /// Those ancestors' own clip layers are not on the stack here, because the
    /// hoist is exactly the act of leaving their subtree. Without re-applying
    /// them a `z-index` child of an `overflow: hidden` box paints outside it.
    ///
    /// The recorded clips are all axis-aligned in this stacking context's
    /// space, so they collapse into a single rectangle and a single layer
    /// rather than one layer per ancestor. Corner radii are lost in that
    /// collapse: a rounded clipper cuts a hoisted child square. That is a few
    /// pixels at each corner, against content escaping its container entirely.
    fn draw_hoisted_child(
        &self,
        scene: &mut impl PaintScene,
        node_id: NodeId,
        position: taffy::Point<f32>,
        ancestor_clips: &[taffy::Rect<f32>],
        parent_style_transform: Affine,
        clip_rect: Rect,
    ) {
        let pos = kurbo::Vec2 {
            x: position.x as f64 * self.scale,
            y: position.y as f64 * self.scale,
        };
        let transform = parent_style_transform.pre_translate(pos);

        let mut clips = ancestor_clips.iter();
        let Some(first) = clips.next() else {
            self.render_node(scene, node_id, transform, clip_rect);
            return;
        };
        let clip = clips.fold(scaled_rect(first, self.scale), |accumulated, clip| {
            accumulated.intersect(scaled_rect(clip, self.scale))
        });

        // Cull rather than clip when nothing of the child can survive. The
        // child is still inside a clip layer in that case, so this is an
        // optimisation and not the correctness argument.
        let child_clip_rect = clip_rect.intersect(parent_style_transform.transform_rect_bbox(clip));
        if child_clip_rect.width() <= 0.0 || child_clip_rect.height() <= 0.0 {
            return;
        }

        let layer_used = self.layer_manager.maybe_push_layer(
            scene,
            LayerSite::Overflow,
            true,
            1.0,
            parent_style_transform,
            &clip,
            None,
            None,
        );
        self.render_node(scene, node_id, transform, child_clip_rect);
        self.layer_manager.maybe_pop_layer(scene, layer_used);
    }

    #[cfg(feature = "svg")]
    fn draw_svg(&self, scene: &mut impl PaintScene) {
        use style::properties::generated::longhands::object_fit::computed_value::T as ObjectFit;

        let Some(svg) = self.svg else {
            return;
        };

        // Inline SVG uses the current CSS viewport and its own viewBox
        // mapping. DOM geometry and hit testing use the same transform.
        if self.element.name.ns.as_ref() == "http://www.w3.org/2000/svg"
            && self.element.name.local.as_ref() == "svg"
        {
            if let Some(transform) = self.node.svg_content_transform() {
                crate::scene_replay::render_svg_tree_cached(
                    scene,
                    svg,
                    self.transform * Affine::scale(self.scale) * transform,
                );
            }
            return;
        }

        let width = self.frame.content_box.width() as u32;
        let height = self.frame.content_box.height() as u32;
        let svg_size = svg.size();

        let x = self.frame.content_box.origin().x;
        let y = self.frame.content_box.origin().y;

        // let object_fit = self.style.clone_object_fit();
        let object_position = self.style.clone_object_position();

        // Apply object-fit algorithm
        let container_size = taffy::Size {
            width: width as f32,
            height: height as f32,
        };
        let object_size = taffy::Size {
            width: svg_size.width(),
            height: svg_size.height(),
        };
        let paint_size = compute_object_fit(container_size, Some(object_size), ObjectFit::Contain);

        // Compute object-position
        let x_offset = object_position.horizontal.resolve(
            CSSPixelLength::new(container_size.width - paint_size.width) / self.scale as f32,
        ) * self.scale as f32;
        let y_offset = object_position.vertical.resolve(
            CSSPixelLength::new(container_size.height - paint_size.height) / self.scale as f32,
        ) * self.scale as f32;
        let x = x + x_offset.px() as f64;
        let y = y + y_offset.px() as f64;

        let x_scale = paint_size.width as f64 / object_size.width as f64;
        let y_scale = paint_size.height as f64 / object_size.height as f64;

        let transform = self
            .transform
            .pre_translate(Vec2 { x, y })
            .pre_scale_non_uniform(x_scale, y_scale);

        crate::scene_replay::render_svg_tree_cached(scene, svg, transform);
    }

    fn draw_image(&self, scene: &mut impl PaintScene) {
        if let Some(image) = self.element.raster_image_data() {
            let width = self.frame.content_box.width() as u32;
            let height = self.frame.content_box.height() as u32;
            let x = self.frame.content_box.origin().x;
            let y = self.frame.content_box.origin().y;

            let object_fit = self.style.clone_object_fit();
            let object_position = self.style.clone_object_position();
            let image_rendering = self.style.clone_image_rendering();
            let quality = to_image_quality(image_rendering);

            // Apply object-fit algorithm
            let container_size = taffy::Size {
                width: width as f32,
                height: height as f32,
            };
            let object_size = taffy::Size {
                width: image.width as f32,
                height: image.height as f32,
            };
            let paint_size = compute_object_fit(container_size, Some(object_size), object_fit);

            // Compute object-position
            let x_offset = object_position.horizontal.resolve(
                CSSPixelLength::new(container_size.width - paint_size.width) / self.scale as f32,
            ) * self.scale as f32;
            let y_offset = object_position.vertical.resolve(
                CSSPixelLength::new(container_size.height - paint_size.height) / self.scale as f32,
            ) * self.scale as f32;
            let x = x + x_offset.px() as f64;
            let y = y + y_offset.px() as f64;

            let x_scale = paint_size.width as f64 / object_size.width as f64;
            let y_scale = paint_size.height as f64 / object_size.height as f64;
            let transform = self
                .transform
                .pre_translate(Vec2 { x, y })
                .pre_scale_non_uniform(x_scale, y_scale);

            scene.draw_image(to_peniko_image(image, quality).as_ref(), transform);
        }
    }

    #[cfg(feature = "custom-widget")]
    fn draw_custom_widget(&self, scene: &mut impl PaintScene) {
        if let Some(widget_scene) = self.custom_widget_scene {
            let x = self.frame.content_box.origin().x;
            let y = self.frame.content_box.origin().y;
            let transform = self.transform.then_translate(Vec2 { x, y });

            crate::scene_replay::replay_scene(scene, widget_scene, transform);
        }
    }

    fn draw_sub_document(&self, scene: &mut impl PaintScene) {
        if let Some(sub_doc) = self.element.sub_doc_data().map(|doc| doc.inner()) {
            let scale = self.scale;
            let width = self.frame.content_box.width() as u32;
            let height = self.frame.content_box.height() as u32;

            // TODO: Support arbitrary transforms of subdocuments
            let translation = self.transform.translation();
            let initial_x = translation.x + self.frame.content_box.origin().x;
            let initial_y = translation.y + self.frame.content_box.origin().y;
            // let transform = self.transform.then_translate(Vec2 { x, y });

            let painter = BlitzDomPainter::new(
                &sub_doc,
                scale,
                width,
                height,
                initial_x,
                initial_y,
                self.custom_widget_scenes,
                self.animation_time,
            );
            painter.paint_scene(scene);
        }
    }

    fn stroke_devtools(&self, scene: &mut impl PaintScene) {
        if self.devtools.show_layout {
            let shape = &self.frame.border_box;
            let stroke = Stroke::new(self.scale);

            let stroke_color = match self.node.style().display {
                taffy::Display::Block | taffy::Display::FlowRoot => {
                    Color::new([1.0, 0.0, 0.0, 1.0])
                }
                taffy::Display::Flex => Color::new([0.0, 1.0, 0.0, 1.0]),
                taffy::Display::Grid => Color::new([0.0, 0.0, 1.0, 1.0]),
                taffy::Display::None => Color::new([0.0, 0.0, 1.0, 1.0]),
            };

            scene.stroke(&stroke, self.transform, stroke_color, None, &shape);
        }
    }
}
impl<'dom, 'a> std::ops::Deref for ElementCx<'dom, 'a, '_> {
    type Target = BlitzDomPainter<'dom, 'a>;
    fn deref(&self) -> &Self::Target {
        self.context
    }
}

fn insets_from_taffy_rect(input: taffy::Rect<f64>) -> Insets {
    Insets {
        x0: input.left,
        y0: input.top,
        x1: input.right,
        y1: input.bottom,
    }
}

/// Convert Stylo and Taffy types into Kurbo types
fn create_css_rect(style: &ComputedValues, layout: &Layout, scale: f64) -> CssBox {
    // Resolve and rescale
    // We have to scale since document pixels are not same same as rendered pixels
    let width: f64 = layout.size.width as f64;
    let height: f64 = layout.size.height as f64;
    let border_box = Rect::new(0.0, 0.0, width * scale, height * scale);
    let border = insets_from_taffy_rect(layout.border.map(|p| p as f64 * scale));
    let padding = insets_from_taffy_rect(layout.padding.map(|p| p as f64 * scale));
    let outline_width = style.get_outline().outline_width.0.to_f64_px() * scale;
    let outline_offset = style.get_outline().outline_offset.to_f64_px() * scale;

    // Resolve the radii to a length. need to downscale since the radii are in document pixels
    let resolve_w = CSSPixelLength::new(width as _);
    let resolve_h = CSSPixelLength::new(height as _);
    let resolve_radii = |radius: &BorderCornerRadius| -> Vec2 {
        Vec2 {
            x: scale * radius.0.width.0.resolve(resolve_w).px() as f64,
            y: scale * radius.0.height.0.resolve(resolve_h).px() as f64,
        }
    };
    let s_border = style.get_border();
    let border_radii = NonUniformRoundedRectRadii {
        top_left: resolve_radii(&s_border.border_top_left_radius),
        top_right: resolve_radii(&s_border.border_top_right_radius),
        bottom_right: resolve_radii(&s_border.border_bottom_right_radius),
        bottom_left: resolve_radii(&s_border.border_bottom_left_radius),
    };

    CssBox::new(
        border_box,
        border,
        padding,
        outline_width,
        outline_offset,
        border_radii,
    )
}
