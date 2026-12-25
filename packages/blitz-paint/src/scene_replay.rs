use anyrender::{PaintScene, Scene, recording::RenderCommand};
use kurbo::Affine;

/// Replay a recorded [`anyrender::Scene`] into `scene` under `scene_transform`
/// without cloning the recorded scene or its command buffers.
#[cfg_attr(
    not(any(feature = "svg", feature = "custom-widget")),
    allow(dead_code)
)]
pub(crate) fn replay_scene(
    scene: &mut impl PaintScene,
    recorded: &Scene,
    scene_transform: Affine,
) {
    for cmd in &recorded.commands {
        match cmd {
            RenderCommand::PushLayer(cmd) => scene.push_layer(
                cmd.blend,
                cmd.alpha,
                scene_transform * cmd.transform,
                &cmd.clip,
                cmd.filter.clone(),
                cmd.backdrop_filter.clone(),
            ),
            RenderCommand::PushClipLayer(cmd) => {
                scene.push_clip_layer(scene_transform * cmd.transform, &cmd.clip)
            }
            RenderCommand::PopLayer => scene.pop_layer(),
            RenderCommand::Stroke(cmd) => scene.stroke(
                &cmd.style,
                scene_transform * cmd.transform,
                cmd.brush.as_ref(),
                cmd.brush_transform,
                &cmd.shape,
            ),
            RenderCommand::Fill(cmd) => scene.fill(
                cmd.fill,
                scene_transform * cmd.transform,
                cmd.brush.as_ref(),
                cmd.brush_transform,
                &cmd.shape,
            ),
            RenderCommand::GlyphRun(cmd) => scene.draw_glyphs(
                &cmd.font_data,
                cmd.font_size,
                cmd.hint,
                &cmd.normalized_coords,
                cmd.embolden,
                &cmd.style,
                cmd.brush.as_ref(),
                cmd.brush_alpha,
                scene_transform * cmd.transform,
                cmd.glyph_transform,
                cmd.glyphs.iter().copied(),
            ),
            RenderCommand::BoxShadow(cmd) => scene.draw_box_shadow(
                scene_transform * cmd.transform,
                cmd.rect,
                cmd.brush,
                cmd.radius,
                cmd.std_dev,
            ),
        }
    }
}

#[cfg(feature = "svg")]
mod svg_cache {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;
    use std::sync::{Arc, Weak};

    use anyrender::{PaintScene, Scene};
    use kurbo::Affine;

    use super::replay_scene;

    struct CachedSvgEntry {
        weak: Weak<usvg::Tree>,
        scene: Rc<Scene>,
    }

    thread_local! {
        static SVG_SCENE_CACHE: RefCell<HashMap<usize, CachedSvgEntry>> =
            RefCell::new(HashMap::new());
    }

    /// Render a `usvg::Tree` into `scene`, caching the recorded `anyrender::Scene`
    /// in SVG-local coordinates per live `Arc<usvg::Tree>`.
    ///
    /// Recording once avoids re-walking the SVG tree, rebuilding `BezPath`s, and
    /// re-decoding embedded raster images (PNG/JPEG/GIF/WebP) on every frame.
    pub(crate) fn render_svg_tree_cached(
        scene: &mut impl PaintScene,
        svg: &Arc<usvg::Tree>,
        transform: Affine,
    ) {
        let key = Arc::as_ptr(svg) as usize;

        let cached = SVG_SCENE_CACHE.with(|cache| {
            let cache = cache.borrow();
            cache.get(&key).and_then(|entry| {
                // Holding a Weak keeps the ArcInner allocation at `key` alive
                // until the Weak is dropped, so strong_count > 0 guarantees
                // this entry refers to the exact same Arc<usvg::Tree>.
                (entry.weak.strong_count() > 0).then(|| Rc::clone(&entry.scene))
            })
        });

        let cached = match cached {
            Some(cached) => cached,
            None => {
                let mut recorded = Scene::new();
                anyrender_svg::render_svg_tree(&mut recorded, svg, Affine::IDENTITY);
                let cached = Rc::new(recorded);
                let weak = Arc::downgrade(svg);

                SVG_SCENE_CACHE.with(|cache| {
                    let mut cache = cache.borrow_mut();
                    if cache.len() >= 128 {
                        cache.retain(|_, entry| entry.weak.strong_count() > 0);
                    }
                    cache.insert(
                        key,
                        CachedSvgEntry {
                            weak,
                            scene: Rc::clone(&cached),
                        },
                    );
                });

                cached
            }
        };

        replay_scene(scene, &cached, transform);
    }
}

#[cfg(feature = "svg")]
pub(crate) use svg_cache::render_svg_tree_cached;
