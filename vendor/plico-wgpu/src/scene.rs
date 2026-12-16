//! Supported shared paint replay. Unsupported operations are errors, never omissions.
use crate::renderer::backdrop::BackdropSampling;
use crate::{Draw, Error, Quad, QuadGeometry, Renderer, Result};
use kurbo::{Affine, Rect, Shape};
use peniko::Brush;
use plico_renderer::paint::prepared::{MatchingFillPrefix, PreparedCommands};
use plico_renderer::{PaintCommand, PaintShape, PrimitiveShape, Scene};
use std::cell::OnceCell;

mod analytic_clip;
mod damage_selection;
pub(crate) mod image_history;
pub use image_history::RetainedImages;
mod flat_opacity;
pub(crate) mod path_gradient;
mod prepared_cache;
mod replay_runs;
mod resources;
pub(crate) use prepared_cache::PreparedCache;
use prepared_cache::PreparedKey;

#[derive(Clone, Copy)]
enum SceneSource<'a> {
    Retained(&'a Scene),
    Isolated(&'a Scene),
    Layer(&'a [PaintCommand]),
}

impl SceneSource<'_> {
    fn matches(self, retained: &Scene) -> bool {
        match self {
            Self::Retained(scene) | Self::Isolated(scene) => {
                retained.matches_retained_commands(scene)
            }
            Self::Layer(commands) => retained.commands.matches_retained_slice(commands),
        }
    }

    fn into_owned(self) -> Scene {
        match self {
            Self::Retained(scene) | Self::Isolated(scene) => scene.clone(),
            Self::Layer(commands) => {
                let mut scene = Scene::new();
                scene.commands.extend(commands.iter().cloned());
                scene
            }
        }
    }
}

fn backdrop_input_bounds(effect: &plico_renderer::ShaderEffect, output: Rect) -> Rect {
    let reach = f64::from(BackdropSampling::new(effect).reach);
    output.inflate(reach, reach)
}

/// Reborrow either an existing draw slice or a prepared payload without materialization.
#[derive(Clone, Copy)]
pub(crate) enum DrawSource<'a> {
    Borrowed(&'a [Draw<'a>]),
    Prepared(&'a PreparedScene),
}
impl<'a> DrawSource<'a> {
    pub(crate) fn len(self) -> usize {
        match self {
            Self::Borrowed(items) => items.len(),
            Self::Prepared(scene) => scene.draw_count(),
        }
    }
    pub(crate) fn iter(self) -> impl ExactSizeIterator<Item = Draw<'a>> + Clone {
        let mut runs = match self {
            Self::Borrowed(_) => &[][..],
            Self::Prepared(scene) => scene.replay_runs.as_slice(),
        };
        let mut inserted = 0;
        (0..self.len()).map(move |index| match self {
            Self::Borrowed(items) => items[index],
            Self::Prepared(scene) => {
                // Ranges and skipped indices (nth) move forward. Resolve each
                // top-level fragment boundary once rather than once per draw.
                while let Some((run, tail)) = runs.split_first() {
                    if index < run.start {
                        break;
                    }
                    if index < run.end() {
                        return run.scene.draw_at(index - run.start);
                    }
                    runs = tail;
                    inserted = run.inserted;
                }
                scene.local_draw_at(index - inserted)
            }
        })
    }

    /// Preserve indices in the supplied painter order, including when damage
    /// culling has already selected a subset of the draws.
    pub(crate) fn layers(self) -> impl Iterator<Item = (usize, &'a PreparedLayer)> {
        let (prepared, borrowed) = match self {
            Self::Prepared(scene) => (Some(scene), &[][..]),
            Self::Borrowed(items) => (None, items),
        };
        prepared
            .into_iter()
            .flat_map(|scene| {
                scene
                    .layer_indices
                    .iter()
                    .copied()
                    .zip(&scene.payloads.layers)
            })
            .chain(
                borrowed
                    .iter()
                    .enumerate()
                    .filter_map(|(index, draw)| match draw {
                        Draw::Layer(layer) => Some((index, *layer)),
                        _ => None,
                    }),
            )
    }

    pub(crate) fn select_damage(self, regions: &[[u32; 4]], selected: &mut Vec<Draw<'a>>) {
        debug_assert!(selected.is_empty());
        match self {
            Self::Borrowed(items) => selected.extend(
                items
                    .iter()
                    .copied()
                    .filter(|draw| crate::renderer::draw_intersects(draw, regions)),
            ),
            Self::Prepared(scene) => scene.append_damage_draws(regions, selected),
        }
    }
}

/// Retained prepared draws. Font layouts remain owned until the frame is discarded.
pub struct PreparedScene {
    key: PreparedKey,
    isolated_snapshot: bool,
    draws: Vec<PreparedDraw>,
    damage_blocks: OnceCell<Box<[Option<Rect>]>>,
    damage_visited: std::cell::Cell<bool>,
    image_sources: OnceCell<Option<Box<[u64]>>>,
    image_sources_visited: std::cell::Cell<bool>,
    image_source_snapshot: OnceCell<std::num::NonZeroU64>,
    has_image_sources: bool,
    payloads: Payloads,
    layer_indices: Vec<usize>,
    has_effects: bool,
    reusable_raster: bool,
    content_bounds: OnceCell<Option<Rect>>,
    replay_runs: Vec<ReplayRun>,
    gpu_path_gradients: Vec<usize>,
    source: Scene,
    flattened: PreparedCommands,
    reused_fills: Option<MatchingFillPrefix>,
    ink: Vec<Option<Rect>>,
    backdrop_groups: Vec<(usize, Rect, Rect)>,
    backdrop_shaders: Vec<BackdropRead>,
    has_external_surface: OnceCell<bool>,
    backdrop_bounds: Option<Rect>,
    backdrop_size: [u32; 2],
    #[cfg(all(target_os = "linux", feature = "system-text"))]
    paragraph_generation: Option<u64>,
}
struct BackdropRead {
    command: usize,
    id: plico_renderer::ShaderEffectId,
    rect: [f32; 4],
    sampling: BackdropSampling,
    region: [u32; 4],
}

/// An independently clipped sequence, replayed directly in painter order.
struct ReplayRun {
    scene: std::rc::Rc<PreparedScene>,
    // The command that requested this run. The prepared scene can have been
    // reused from an equal snapshot with different command storage.
    source_command: usize,
    bounds: Option<Rect>,
    start: usize,
    inserted: usize,
}

impl ReplayRun {
    fn end(&self) -> usize {
        self.start + self.scene.draw_count()
    }
}

/// An isolated source-over or additive group. Children are drawn into a transparent GPU
/// texture, then alpha/clip are applied once to the completed group.
#[derive(Clone)]
pub struct PreparedLayer {
    pub(crate) scene: std::rc::Rc<PreparedScene>,
    pub(crate) quad: Quad,
    pub(crate) alpha: f32,
    pub(crate) additive: bool,
    pub(crate) blur: Option<plico_renderer::filter::GaussianBlur>,
    pub(crate) source_ink: Option<[u32; 4]>,
}

impl PreparedLayer {
    pub(crate) fn raster_filter(&self) -> Option<plico_renderer::filter::GaussianBlur> {
        // At sigma 0.2685, the normalized weight of all non-center taps
        // moves a channel by at most 0.4951 RGBA8 levels, even at full
        // contrast. Each axis quantizes back to the original pixel.
        // Keep the prepared source and clip unchanged.
        self.blur.filter(|blur| blur.sigma > 0.2685)
    }

    pub(crate) fn backdrop_context_bounds(&self) -> Rect {
        let output = device_rect(self.quad.rect);
        self.scene
            .backdrop_bounds()
            .map_or(output, |input| input.union(output))
    }
}

fn device_rect([x, y, width, height]: [f32; 4]) -> Rect {
    Rect::new(x as f64, y as f64, (x + width) as f64, (y + height) as f64)
}
#[derive(Default)]
struct Payloads {
    quads: QuadPayloads,
    layers: Vec<PreparedLayer>,
    effects: Vec<(plico_renderer::ShaderEffect, Quad)>,
    images: Vec<crate::image::ImageQuad>,
    coverage_paths: Vec<crate::image::CoveragePath>,
    masks: Vec<std::rc::Rc<crate::mask::CoverageMask<crate::mask::CoveragePixels>>>,
    external_images: Vec<crate::image::ExternalImageQuad>,
    #[cfg(all(target_os = "linux", feature = "system-text"))]
    text: Vec<PreparedText>,
}

/// Large, unchanged root ranges share the same immutable instance inputs.
#[derive(Default)]
struct QuadPayloads {
    leading: Option<(std::rc::Rc<RootQuads>, usize)>,
    tail: Vec<Quad>,
}

const QUAD_BLOCK_LEN: usize = 64;

struct RootQuads {
    quads: Vec<Quad>,
    // Unclipped, AA-inflated bounds in the same painter order as the
    // corresponding blocks. Unknown bounds still go through draw filtering.
    bounds: Vec<Option<Rect>>,
}

impl QuadPayloads {
    fn leading_len(&self) -> usize {
        self.leading.as_ref().map_or(0, |(_, len)| *len)
    }

    fn push(&mut self, quad: Quad) -> usize {
        let index = self.leading_len() + self.tail.len();
        self.tail.push(quad);
        index
    }

    fn allocated_bytes(&self) -> usize {
        let leading = self.leading.as_ref().map_or(0, |(root, _)| {
            root.quads.capacity() * std::mem::size_of::<Quad>()
                + root.bounds.capacity() * std::mem::size_of::<Option<Rect>>()
        });
        leading + self.tail.capacity() * std::mem::size_of::<Quad>()
    }

    fn keep_leading(&mut self, len: usize) {
        if self.leading.is_none() && len >= QUAD_BLOCK_LEN {
            let tail = self.tail.split_off(len);
            let quads = std::mem::replace(&mut self.tail, tail);
            let bounds = quads
                .chunks(QUAD_BLOCK_LEN)
                .map(|block| {
                    let empty = Rect::new(
                        f64::INFINITY,
                        f64::INFINITY,
                        f64::NEG_INFINITY,
                        f64::NEG_INFINITY,
                    );
                    block.iter().try_fold(empty, |result, quad| {
                        let bounds = device_rect(quad.rect).inflate(1., 1.);
                        bounds.is_finite().then(|| result.union(bounds))
                    })
                })
                .collect();
            self.leading = Some((std::rc::Rc::new(RootQuads { quads, bounds }), len));
        }
    }
}

impl std::ops::Index<usize> for QuadPayloads {
    type Output = Quad;

    fn index(&self, index: usize) -> &Self::Output {
        if let Some((quads, len)) = &self.leading
            && index < *len
        {
            return &quads.quads[index];
        }
        &self.tail[index - self.leading_len()]
    }
}

impl std::ops::IndexMut<usize> for QuadPayloads {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        // Clip radii are assigned as new draws are encoded, never to the
        // already resolved, immutable prefix.
        let tail_index = index - self.leading_len();
        &mut self.tail[tail_index]
    }
}
#[cfg(all(target_os = "linux", feature = "system-text"))]
#[derive(Clone)]
struct PreparedText {
    index: usize,
    layout: std::rc::Rc<crate::text::GlyphLayout>,
    origin: [f64; 2],
    scale: f64,
    vertical_ratio: f64,
    text_offset: [f64; 2],
    unhinted: bool,
    color: [f32; 4],
    clip: [f32; 4],
    clip_radii: [f32; 4],
    clip_contour: Option<[f32; 4]>,
}
#[cfg(all(target_os = "linux", feature = "system-text"))]
impl PreparedText {
    fn run(&self) -> crate::text::TextRun<'_> {
        let mut run = crate::text::TextRun::new(&self.layout, self.origin, self.color);
        run.scale = self.scale;
        run.vertical_ratio = self.vertical_ratio;
        run.text_offset = self.text_offset;
        run.unhinted = self.unhinted;
        run.continuous = self.unhinted;
        run.clip = Some(self.clip);
        run.clip_radii = self.clip_radii;
        run.clip_contour = self.clip_contour;
        run.clip_antialias = true;
        run
    }
}
enum PreparedDraw {
    Quad(usize),
    Erase(usize),
    Layer(usize),
    Effect(usize),
    Image(usize),
    PositionedGlyph(usize),
    CoveragePath(usize),
    ExternalImage(usize),
    SetMask(usize),
    ResetMask,
    #[cfg(all(target_os = "linux", feature = "system-text"))]
    Text(usize),
}
fn stash<T>(table: &mut Vec<T>, value: T) -> usize {
    let index = table.len();
    table.push(value);
    index
}
fn image_draw(payloads: &mut Payloads, image: crate::image::ImageQuad) -> PreparedDraw {
    PreparedDraw::Image(stash(&mut payloads.images, image))
}
fn mask_draw(
    payloads: &mut Payloads,
    mask: std::rc::Rc<crate::mask::CoverageMask<crate::mask::CoveragePixels>>,
) -> PreparedDraw {
    PreparedDraw::SetMask(stash(&mut payloads.masks, mask))
}
fn external_image_draw(
    payloads: &mut Payloads,
    image: crate::image::ExternalImageQuad,
) -> PreparedDraw {
    PreparedDraw::ExternalImage(stash(&mut payloads.external_images, image))
}
fn layer_draw(payloads: &mut Payloads, layer: PreparedLayer) -> PreparedDraw {
    PreparedDraw::Layer(stash(&mut payloads.layers, layer))
}
impl PreparedDraw {
    fn set_clip_contour(&self, payloads: &mut Payloads, clip: analytic_clip::AnalyticClip) {
        let set = |quad: &mut Quad| clip.apply(quad);
        match self {
            Self::Quad(index) | Self::Erase(index) => set(&mut payloads.quads[*index]),
            Self::Layer(index) => set(&mut payloads.layers[*index].quad),
            Self::Effect(index) => set(&mut payloads.effects[*index].1),
            Self::Image(index) | Self::PositionedGlyph(index) => {
                set(&mut payloads.images[*index].quad)
            }
            Self::CoveragePath(index) => set(&mut payloads.coverage_paths[*index].quad),
            Self::ExternalImage(index) => set(&mut payloads.external_images[*index].quad),
            Self::SetMask(_) | Self::ResetMask => {}
            #[cfg(all(target_os = "linux", feature = "system-text"))]
            Self::Text(index) => {
                payloads.text[*index].clip_radii = clip.radii;
                payloads.text[*index].clip_contour = clip.contour_rect();
            }
        }
    }

    fn ink_bounds(&self, payloads: &Payloads) -> Rect {
        match self {
            Self::SetMask(_) | Self::ResetMask => Rect::ZERO,
            Self::Quad(i) | Self::Erase(i) => device_rect(payloads.quads[*i].rect),
            Self::Layer(i) => device_rect(payloads.layers[*i].quad.rect),
            Self::Effect(i) => device_rect(payloads.effects[*i].1.rect),
            Self::Image(i) | Self::PositionedGlyph(i) => device_rect(payloads.images[*i].quad.rect),
            Self::CoveragePath(i) => device_rect(payloads.coverage_paths[*i].quad.rect),
            Self::ExternalImage(i) => device_rect(payloads.external_images[*i].quad.rect),
            #[cfg(all(target_os = "linux", feature = "system-text"))]
            Self::Text(i) => payloads.text[*i]
                .run()
                .ink_bounds()
                .map_or(Rect::ZERO, |[left, top, right, bottom]| {
                    Rect::new(left, top, right, bottom)
                }),
        }
    }
}
/// CPU vector storage owned by this prepared scene, excluding nested scenes,
/// command snapshots, shared font/image/shader backing resources and GPU/driver allocations.
#[derive(Clone, Copy, Debug, Default)]
pub struct PreparedStorageStats {
    /// Painter-order entry count.
    pub draws: usize,
    /// Allocated capacity of the painter-order stream in bytes.
    pub order_bytes: usize,
    /// Allocated capacity of typed payload tables in bytes.
    pub payload_bytes: usize,
    /// Allocated capacity of per-command ink bounds in bytes.
    pub ink_bytes: usize,
}
impl PreparedScene {
    fn has_external_surface(&self) -> bool {
        *self.has_external_surface.get_or_init(|| {
            self.flattened
                .iter_from(0)
                .any(|cmd| matches!(cmd, PaintCommand::ExternalSurface { .. }))
        })
    }

    /// The input footprint of backdrop effects, including effects in child layers.
    pub(crate) fn backdrop_bounds(&self) -> Option<Rect> {
        self.backdrop_bounds
    }
    pub(crate) fn reads_backdrop(&self) -> bool {
        self.backdrop_bounds.is_some()
    }
    pub(crate) fn occlusion_cullable(&self) -> bool {
        !self.has_effects
    }
    pub(crate) fn reusable_raster(&self) -> bool {
        self.reusable_raster
    }
    pub(crate) fn is_atlas_leaf(&self) -> bool {
        // Directly replayed fragments contain only fills and balanced clips.
        self.payloads.layers.is_empty()
            && self.payloads.effects.is_empty()
            && self.payloads.external_images.is_empty()
    }
    /// Cache the clipped submitted ink when a parent first needs bounds.
    fn content_bounds(&self) -> Option<Rect> {
        *self
            .content_bounds
            .get_or_init(|| self.compute_content_bounds())
    }

    fn compute_content_bounds(&self) -> Option<Rect> {
        let mut mask = None;
        let mut result = self
            .replay_runs
            .iter()
            .filter_map(|run| run.bounds)
            .reduce(|a, b| a.union(b));
        let leading = self.payloads.quads.leading_len();
        for index in 0..leading + self.draws.len() {
            let draw = if index < leading {
                &PreparedDraw::Quad(index)
            } else {
                &self.draws[index - leading]
            };
            let clip = match draw {
                PreparedDraw::SetMask(value) => {
                    mask = Some(self.payloads.masks[*value].bounds());
                    continue;
                }
                PreparedDraw::ResetMask => {
                    mask = None;
                    continue;
                }
                PreparedDraw::Quad(i) | PreparedDraw::Erase(i) => self.payloads.quads[*i].clip,
                PreparedDraw::Layer(i) => self.payloads.layers[*i].quad.clip,
                PreparedDraw::Effect(i) => self.payloads.effects[*i].1.clip,
                PreparedDraw::Image(i) | PreparedDraw::PositionedGlyph(i) => {
                    self.payloads.images[*i].quad.clip
                }
                PreparedDraw::CoveragePath(i) => self.payloads.coverage_paths[*i].quad.clip,
                PreparedDraw::ExternalImage(i) => self.payloads.external_images[*i].quad.clip,
                #[cfg(all(target_os = "linux", feature = "system-text"))]
                PreparedDraw::Text(i) => Some(self.payloads.text[*i].clip),
            };
            // Quad vertices extend one pixel beyond the nominal rectangle.
            let mut ink = draw.ink_bounds(&self.payloads);
            if ink.is_zero_area() {
                continue;
            }
            ink = ink.inflate(1., 1.);
            if let Some([x, y, w, h]) = clip {
                ink = ink.intersect(Rect::new(
                    x as f64,
                    y as f64,
                    (x + w) as f64,
                    (y + h) as f64,
                ));
            }
            if let Some(mask) = mask {
                ink = ink.intersect(mask);
            }
            if !ink.is_zero_area() {
                result = Some(result.map_or(ink, |r| r.union(ink)));
            }
        }
        result
    }

    /// Estimate damage using this exact flattened stream and native ink geometry.
    /// Advancing a tracker does not draw pixels. The owner must invalidate it
    /// whenever the corresponding target was not successfully updated, and on
    /// background/resource changes not represented by scene commands.
    pub fn update_damage(
        &self,
        tracker: &mut plico_renderer::damage::SceneDamageTracker,
        size: [u32; 2],
    ) -> plico_renderer::DamageRegion {
        self.update_damage_with_retained_backdrops(tracker, size, |_| Vec::new())
    }

    fn update_damage_with_retained_backdrops(
        &self,
        tracker: &mut plico_renderer::damage::SceneDamageTracker,
        size: [u32; 2],
        retained_backdrops: impl FnOnce(&[usize]) -> Vec<usize>,
    ) -> plico_renderer::DamageRegion {
        tracker.set_isolated_gaussian_damage(true);
        tracker.update_with_fill_prefix(
            &self.flattened,
            size,
            self.reused_fills.as_ref(),
            |index, _| self.ink_at(index),
            |index, command| match command {
                PaintCommand::Shader { effect, transform } if effect.reads_backdrop() => {
                    if let Ok(slot) = self
                        .backdrop_shaders
                        .binary_search_by_key(&index, |read| read.command)
                    {
                        let read = &self.backdrop_shaders[slot];
                        let [x, y, width, height] = if size == self.backdrop_size {
                            read.region
                        } else {
                            read.sampling.region(read.rect, size)
                        };
                        return Some(Rect::new(
                            f64::from(x),
                            f64::from(y),
                            f64::from(x + width),
                            f64::from(y + height),
                        ));
                    }
                    let [width, height] = effect.logical_size();
                    Some(backdrop_input_bounds(
                        effect,
                        transform.transform_rect_bbox(Rect::new(
                            0.,
                            0.,
                            f64::from(width),
                            f64::from(height),
                        )),
                    ))
                }
                _ => None,
            },
            |index| {
                self.backdrop_groups
                    .binary_search_by_key(&index, |&(command, _, _)| command)
                    .ok()
                    .map(|slot| {
                        let (_, input, output) = self.backdrop_groups[slot];
                        (Some(input), output)
                    })
                    .or_else(|| self.ink_at(index).map(|output| (None, output)))
            },
            retained_backdrops,
        )
    }

    /// CPU vector capacities for this scene only; not process RSS.
    pub fn storage_stats(&self) -> PreparedStorageStats {
        use std::mem::size_of;
        let data = &self.payloads;
        let bytes = data.quads.allocated_bytes()
            + data.layers.capacity() * size_of::<PreparedLayer>()
            + data.effects.capacity() * size_of::<(plico_renderer::ShaderEffect, Quad)>()
            + data.images.capacity() * size_of::<crate::image::ImageQuad>()
            + data.coverage_paths.capacity() * size_of::<crate::image::CoveragePath>()
            + data.masks.capacity()
                * size_of::<std::rc::Rc<crate::mask::CoverageMask<crate::mask::CoveragePixels>>>()
            + data.external_images.capacity() * size_of::<crate::image::ExternalImageQuad>();
        #[cfg(all(target_os = "linux", feature = "system-text"))]
        let bytes = bytes + data.text.capacity() * size_of::<PreparedText>();
        PreparedStorageStats {
            draws: self.draw_count(),
            order_bytes: self.draws.capacity() * size_of::<PreparedDraw>()
                + self.replay_runs.capacity() * size_of::<ReplayRun>()
                + (self.layer_indices.capacity() + self.gpu_path_gradients.capacity())
                    * size_of::<usize>(),
            payload_bytes: bytes
                + self
                    .image_sources
                    .get()
                    .and_then(Option::as_deref)
                    .map_or(0, std::mem::size_of_val),
            ink_bytes: self.ink.capacity() * size_of::<Option<Rect>>()
                + self
                    .damage_blocks
                    .get()
                    .map_or(0, |blocks| blocks.len() * size_of::<Option<Rect>>())
                + self.backdrop_groups.capacity() * size_of::<(usize, Rect, Rect)>()
                + self.backdrop_shaders.capacity() * size_of::<BackdropRead>(),
        }
    }
    pub fn draws(&self) -> Vec<Draw<'_>> {
        self.draw_iter().collect()
    }
    /// Traverse immutable prepared draws without allocating a temporary command vector.
    pub fn draw_iter(&self) -> impl ExactSizeIterator<Item = Draw<'_>> + Clone {
        DrawSource::Prepared(self).iter()
    }
    fn draw_count(&self) -> usize {
        self.payloads.quads.leading_len()
            + self.draws.len()
            + self.replay_runs.last().map_or(0, |run| run.inserted)
    }

    fn draw_at(&self, index: usize) -> Draw<'_> {
        let previous_run = self.replay_runs.partition_point(|run| run.start <= index);
        let index = if let Some(run) = previous_run
            .checked_sub(1)
            .and_then(|index| self.replay_runs.get(index))
        {
            if index < run.end() {
                return run.scene.draw_at(index - run.start);
            }
            index - run.inserted
        } else {
            index
        };
        self.local_draw_at(index)
    }

    fn local_draw_at(&self, index: usize) -> Draw<'_> {
        let data = &self.payloads;
        let leading = data.quads.leading_len();
        if index < leading {
            return Draw::Quad(&data.quads[index]);
        }
        self.draw_for(&self.draws[index - leading])
    }

    fn draw_for(&self, draw: &PreparedDraw) -> Draw<'_> {
        let data = &self.payloads;
        match draw {
            PreparedDraw::Quad(i) => Draw::Quad(&data.quads[*i]),
            PreparedDraw::Erase(i) => Draw::Erase(&data.quads[*i]),
            PreparedDraw::Layer(i) => Draw::Layer(&data.layers[*i]),
            PreparedDraw::Effect(i) => {
                let (effect, q) = &data.effects[*i];
                Draw::Effect(effect, q)
            }
            PreparedDraw::Image(i) => Draw::Image(&data.images[*i]),
            PreparedDraw::PositionedGlyph(i) => {
                Draw::PositionedGlyph(crate::image::PositionedGlyph(&data.images[*i]))
            }
            PreparedDraw::CoveragePath(i) => Draw::CoveragePath(&data.coverage_paths[*i]),
            PreparedDraw::ExternalImage(i) => Draw::ExternalImage(&data.external_images[*i]),
            PreparedDraw::SetMask(mask) => Draw::SetCoverage(&data.masks[*mask]),
            PreparedDraw::ResetMask => Draw::ResetMask,
            #[cfg(all(target_os = "linux", feature = "system-text"))]
            PreparedDraw::Text(i) => Draw::Text(data.text[*i].run()),
        }
    }

    fn ink_at(&self, index: usize) -> Option<Rect> {
        let leading = self.payloads.quads.leading_len();
        if index < leading {
            Some(device_rect(self.payloads.quads[index].rect))
        } else {
            self.ink[index - leading]
        }
    }
}
fn root_clip_key(rect: Rect) -> [u64; 4] {
    [
        rect.x0.to_bits(),
        rect.y0.to_bits(),
        rect.x1.to_bits(),
        rect.y1.to_bits(),
    ]
}

fn unsupported(index: usize, reason: impl Into<String>) -> Error {
    Error::Unsupported {
        command: index,
        reason: reason.into(),
    }
}
#[cfg(any(
    all(target_arch = "wasm32", feature = "web"),
    all(
        any(target_os = "linux", target_os = "windows", target_os = "macos"),
        feature = "system-text"
    )
))]
fn paragraph_raster(
    request: &std::sync::Arc<plico_text::ParagraphRequest>,
    scale: f64,
    index: usize,
) -> Result<(std::sync::Arc<plico_text::ParagraphRequest>, f64)> {
    let density = request.raster_scale_hint.unwrap_or(scale);
    if !density.is_finite() || density <= 0. {
        return Err(unsupported(index, "invalid paragraph raster density"));
    }
    let request = if request.raster_scale_hint.is_some() || request.raster_unhinted {
        let mut request = (**request).clone();
        request.raster_scale_hint = None;
        request.raster_unhinted = false;
        std::sync::Arc::new(request)
    } else {
        request.clone()
    };
    Ok((request, density))
}
pub(crate) fn uniform(transform: Affine, index: usize) -> Result<(f64, [f64; 2])> {
    let [a, b, c, d, e, f] = transform.as_coeffs();
    if ![a, b, c, d, e, f].iter().all(|v| v.is_finite())
        || a <= 0.
        || b.abs() > 1e-9
        || c.abs() > 1e-9
        || (a - d).abs() > 1e-9
    {
        return Err(unsupported(
            index,
            "only positive uniform scale and translation are supported",
        ));
    }
    Ok((a, [e, f]))
}
/// Corner radii in the shared Quad order: top-left, top-right, bottom-right,
/// bottom-left. Uniform single-radius callers pass `[radius; 4]`.
fn geometry(shape: &PaintShape) -> Option<(Rect, [f64; 4])> {
    match shape.primitive() {
        Some(PrimitiveShape::Rect(rect)) => Some((rect, [0.; 4])),
        Some(PrimitiveShape::RoundedRect(round)) => {
            let radii = round.radii();
            Some((
                round.rect(),
                [
                    radii.top_left,
                    radii.top_right,
                    radii.bottom_right,
                    radii.bottom_left,
                ],
            ))
        }
        None | Some(PrimitiveShape::CircularArc(_)) => None,
    }
}

/// Restrict a nested mask to the active clip, as MyGO rasterizes into the
/// clip's scissor. Preserve a pixel for antialiased analytic edges and keep
/// the root viewport (including any filter halo) as the outer limit.
fn clip_raster_viewport(
    root: Rect,
    clip: Rect,
    parent: Option<&crate::mask::CoverageMask<crate::mask::CoveragePixels>>,
) -> Rect {
    if clip.is_zero_area() {
        return clip;
    }
    let viewport = root.intersect(clip.inflate(1., 1.));
    parent.map_or(viewport, |parent| viewport.intersect(parent.bounds()))
}

// Mask cache storage includes raster padding. Analytical clips retain their
// exact transformed bounds separately, like MyGO's clip.scissor + maskArea;
// arbitrary paths keep the conservative raster extent for AA correctness.
fn mask_clip_bounds(shape: &PaintShape, transform: Affine, storage: Rect) -> Rect {
    shape.primitive().map_or(storage, |_| {
        transform
            .transform_rect_bbox(shape.bounding_box())
            .intersect(storage)
    })
}
fn quad(rect: Rect, radii: [f64; 4], transform: Affine, clip: Rect, index: usize) -> Result<Quad> {
    let (scale, [tx, ty]) = uniform(transform, index)?;
    let mut q = Quad::new(
        [
            (rect.x0 * scale + tx) as f32,
            (rect.y0 * scale + ty) as f32,
            (rect.width() * scale) as f32,
            (rect.height() * scale) as f32,
        ],
        [0.; 4],
    );
    q.radii = radii.map(|radius| (radius * scale) as f32);
    q.clip_antialias = true;
    q.clip = Some([
        clip.x0 as f32,
        clip.y0 as f32,
        clip.width() as f32,
        clip.height() as f32,
    ]);
    Ok(q)
}

fn continuous_box(command: &PaintCommand, clip: Rect, index: usize) -> Result<Option<Quad>> {
    let PaintCommand::Fill {
        fill,
        transform,
        brush: Brush::Solid(color),
        brush_transform: None,
        shape,
    } = command
    else {
        return Ok(None);
    };
    let Some(border) = shape.continuous_geometry() else {
        return Ok(None);
    };
    let required_fill = if border.width > 0. {
        peniko::Fill::EvenOdd
    } else {
        peniko::Fill::NonZero
    };
    if *fill != required_fill {
        return Ok(None);
    }
    let Ok((scale, _)) = uniform(*transform, index) else {
        return Ok(None);
    };
    let radius = f64::from(border.radius);
    let mut q = quad(border.rect, [radius; 4], *transform, clip, index)?;
    q.shadow_smoothing = border.smoothing;
    q.colors = [color.components; 2];
    q.border_width = (f64::from(border.width) * scale) as f32;
    Ok(Some(q))
}

fn oriented_rounded_fill(command: &PaintCommand, clip: Rect, index: usize) -> Result<Option<Quad>> {
    let PaintCommand::Fill {
        shape,
        transform,
        brush: Brush::Solid(color),
        brush_transform: None,
        ..
    } = command
    else {
        return Ok(None);
    };
    if shape.snaps_to_pixels() || !transform.is_finite() {
        return Ok(None);
    }
    let Some(PrimitiveShape::RoundedRect(rounded)) = shape.primitive() else {
        return Ok(None);
    };
    let [a, b, c, d, _, _] = transform.as_coeffs();
    if b == 0. && c == 0. && a > 0. {
        return Ok(None);
    }
    let scale = a.hypot(b);
    // An orthonormal basis scaled equally in both directions preserves
    // circular corner radii and lets the SDF work in physical-pixel units.
    if !scale.is_finite()
        || scale < 1e-6
        || (c + b).abs() > scale * 1e-9
        || (d - a).abs() > scale * 1e-9
    {
        return Ok(None);
    }
    let rect = rounded.rect();
    if rect.width() <= 0. || rect.height() <= 0. {
        return Ok(None);
    }
    let corners = rounded.radii();
    let radii = [
        corners.top_left,
        corners.top_right,
        corners.bottom_right,
        corners.bottom_left,
    ];
    let bounds = transform.transform_rect_bbox(rect);
    let mut result = quad(
        bounds,
        radii.map(|radius| radius * scale),
        Affine::IDENTITY,
        clip,
        index,
    )?;
    result.geometry = QuadGeometry::Rotated([
        (a / scale) as f32,
        (b / scale) as f32,
        (rect.width() * scale) as f32,
        (rect.height() * scale) as f32,
    ]);
    result.colors = [color.components; 2];
    Ok(Some(result))
}

fn elliptical_ring(command: &PaintCommand, clip: Rect, index: usize) -> Result<Option<Quad>> {
    let PaintCommand::Stroke {
        shape,
        transform,
        brush: Brush::Solid(color),
        brush_transform: None,
        style,
    } = command
    else {
        return Ok(None);
    };
    if shape.snaps_to_pixels()
        || !style.dash_pattern.is_empty()
        || !style.width.is_finite()
        || style.width <= 0.
        || !style.miter_limit.is_finite()
        || style.miter_limit < 1.
        || !transform.is_finite()
    {
        return Ok(None);
    }
    let Some(PrimitiveShape::RoundedRect(circle)) = shape.primitive() else {
        return Ok(None);
    };
    let width = circle.rect().width();
    let radius = width / 2.;
    if radius <= 0.
        || (circle.rect().height() - width).abs() > radius * 1e-12
        || circle
            .radii()
            .as_single_radius()
            .is_none_or(|r| r < radius * (1. - 1e-12))
    {
        return Ok(None);
    }
    let [a, b, c, d, _, _] = transform.as_coeffs();
    let x = a.hypot(b);
    let y = c.hypot(d);
    // An orthogonal basis allows independent scales and reflections. Sheared
    // and degenerate transforms retain the general path fallback.
    if x.min(y) < 1e-6 || (a * c + b * d).abs() > x * y * 1e-9 {
        return Ok(None);
    }
    let (minor, major, axis) = if x <= y {
        (x, y, [a / x, b / x])
    } else {
        (y, x, [c / y, d / y])
    };
    let outer = radius + style.width / 2.;
    let inner = (radius - style.width / 2.).max(0.);
    let inner_ratio = (inner / outer) as f32;
    if !(0. ..1.).contains(&inner_ratio)
        || !(1e-5..1e6).contains(&(minor * outer))
        || !(1e-5..1e6).contains(&(major * outer))
    {
        return Ok(None);
    }
    let center = *transform * circle.rect().center();
    let half_size = kurbo::Vec2::new(a.hypot(c) * outer, b.hypot(d) * outer);
    let rect = Rect::from_points(center - half_size, center + half_size);
    let mut result = quad(rect, [0.; 4], Affine::IDENTITY, clip, index)?;
    result.geometry = QuadGeometry::EllipticalRing {
        axes: [
            axis[0] as f32,
            axis[1] as f32,
            (1. / (minor * outer)) as f32,
            (1. / (major * outer)) as f32,
        ],
        inner_ratio,
    };
    result.colors = [color.components; 2];
    Ok(Some(result))
}

fn circular_arc(command: &PaintCommand, clip: Rect, index: usize) -> Result<Option<Quad>> {
    let PaintCommand::Stroke {
        shape,
        transform,
        brush: Brush::Solid(color),
        brush_transform: None,
        style,
    } = command
    else {
        return Ok(None);
    };
    let Some(PrimitiveShape::CircularArc(arc)) = shape.primitive() else {
        return Ok(None);
    };
    let half_width = style.width / 2.;
    let sweep = arc.sweep_angle.abs();
    if !style.dash_pattern.is_empty()
        || style.start_cap != style.end_cap
        || !matches!(style.start_cap, kurbo::Cap::Butt | kurbo::Cap::Round)
        || !style.miter_limit.is_finite()
        || style.miter_limit < 1.
        || !(0. ..arc.radii.x).contains(&half_width)
        || half_width == 0.
        || !(0. ..std::f64::consts::TAU).contains(&sweep)
        || sweep == 0.
        || !transform.is_finite()
    {
        return Ok(None);
    }
    let [a, b, c, d, _, _] = transform.as_coeffs();
    let scale = a.hypot(b);
    let outer = (arc.radii.x + half_width) * scale;
    if !(1e-5..1e6).contains(&outer) || (c + b).abs() > scale * 1e-9 || (d - a).abs() > scale * 1e-9
    {
        return Ok(None);
    }
    let center = *transform * arc.center;
    let start = arc.start_angle + arc.x_rotation + b.atan2(a) + arc.sweep_angle.min(0.);
    // Leave subpixel stroke widths to the area rasterizer.
    if !start.is_finite() || !center.is_finite() || half_width * scale < 0.5 {
        return Ok(None);
    }
    let (sy, sx) = start.sin_cos();
    let (ey, ex) = (start + sweep).sin_cos();
    let start_dir = kurbo::Vec2::new(sx, sy);
    let end_dir = kurbo::Vec2::new(ex, ey);
    let radius = arc.radii.x * scale;
    let half_width = half_width * scale;
    let round = style.start_cap == kurbo::Cap::Round;
    let long = sweep > std::f64::consts::PI;
    let end_bounds = |dir| {
        if round {
            kurbo::Circle::new(center + dir * radius, half_width).bounding_box()
        } else {
            Rect::from_points(center + dir * (radius - half_width), center + dir * outer)
        }
    };
    let mut bounds = end_bounds(start_dir).union(end_bounds(end_dir));
    for (x, y) in [(1., 0.), (0., 1.), (-1., 0.), (0., -1.)] {
        let dir = kurbo::Vec2::new(x, y);
        let from_start = start_dir.cross(dir);
        let from_end = dir.cross(end_dir);
        let inside = if long {
            from_start.max(from_end) >= 0.
        } else {
            from_start.min(from_end) >= 0.
        };
        if inside {
            bounds = bounds.union_pt(center + dir * outer);
        }
    }
    let mut result = quad(bounds, [0.; 4], Affine::IDENTITY, clip, index)?;
    result.geometry = QuadGeometry::CircularArc {
        directions: [sx as f32, sy as f32, ex as f32, ey as f32],
        center: [(center.x - bounds.x0) as f32, (center.y - bounds.y0) as f32],
        radius: radius as f32,
        half_width: half_width as f32,
        round,
        long,
    };
    result.colors = [color.components; 2];
    Ok(Some(result))
}

fn axis_scales(transform: Affine, index: usize) -> Result<([f64; 2], [f64; 2])> {
    let [sx, b, c, sy, tx, ty] = transform.as_coeffs();
    if ![sx, b, c, sy, tx, ty].iter().all(|value| value.is_finite())
        || sx <= 0.
        || sy <= 0.
        || b.abs() > 1e-9
        || c.abs() > 1e-9
    {
        return Err(unsupported(
            index,
            "only positive axis-aligned scale and translation are supported",
        ));
    }
    Ok(([sx, sy], [tx, ty]))
}
fn rectangular_quad(rect: Rect, transform: Affine, clip: Rect, index: usize) -> Result<Quad> {
    let ([sx, sy], [tx, ty]) = axis_scales(transform, index)?;
    let mut q = Quad::new(
        [
            (rect.x0 * sx + tx) as f32,
            (rect.y0 * sy + ty) as f32,
            (rect.width() * sx) as f32,
            (rect.height() * sy) as f32,
        ],
        [0.; 4],
    );
    q.clip_antialias = true;
    q.clip = Some([
        clip.x0 as f32,
        clip.y0 as f32,
        clip.width() as f32,
        clip.height() as f32,
    ]);
    Ok(q)
}

fn snap_quad_rect(q: &mut Quad) {
    let x0 = q.rect[0].round();
    let y0 = q.rect[1].round();
    let x1 = (q.rect[0] + q.rect[2]).round();
    let y1 = (q.rect[1] + q.rect[3]).round();
    q.rect = [x0, y0, x1 - x0, y1 - y0];
}

fn shadow_quad(
    rect: Rect,
    radius: f64,
    std_dev: f64,
    transform: Affine,
    clip: Rect,
    index: usize,
    snap_to_pixels: bool,
) -> Result<Quad> {
    let (scale, _) = uniform(transform, index)?;
    // MyGO snaps the cast shape, then adds the blur margin. Snapping the
    // already-inflated allocation instead changes the cast by up to one pixel
    // and makes a circular knob's shadow visibly heavier on one side.
    let mut q = quad(rect, [radius; 4], transform, clip, index)?;
    if snap_to_pixels {
        snap_quad_rect(&mut q);
    }
    let sigma = (std_dev * scale) as f32;
    let margin = 4. * sigma;
    q.rect = [
        q.rect[0] - margin,
        q.rect[1] - margin,
        q.rect[2] + 2. * margin,
        q.rect[3] + 2. * margin,
    ];
    q.shadow_sigma = sigma;
    Ok(q)
}
fn brush(q: &mut Quad, brush: &Brush, local: Rect, index: usize) -> Result<()> {
    match brush {
        Brush::Solid(color) => q.colors = [color.components; 2],
        Brush::Gradient(gradient) => {
            use peniko::{Extend, GradientKind};
            let GradientKind::Linear(line) = &gradient.kind else {
                return Err(unsupported(index, "nonlinear gradient"));
            };
            if gradient.stops.len() != 2
                || gradient.stops[0].offset != 0.
                || gradient.stops[1].offset != 1.
                || gradient.extend != Extend::Pad
                || gradient.interpolation_cs != peniko::color::ColorSpaceTag::Srgb
                || gradient
                    .stops
                    .iter()
                    .any(|s| !s.color.flags.missing().is_empty())
            {
                return Err(unsupported(
                    index,
                    "gradient requires two endpoint stops, sRGB interpolation and pad extension",
                ));
            }
            let a = gradient.stops[0]
                .color
                .to_alpha_color::<peniko::color::Srgb>();
            let b = gradient.stops[1]
                .color
                .to_alpha_color::<peniko::color::Srgb>();
            if a.components
                .iter()
                .chain(b.components.iter())
                .any(|v| !v.is_finite() || !(0. ..=1.).contains(v))
            {
                return Err(unsupported(
                    index,
                    "gradient needs color-space/gamut fallback",
                ));
            }
            q.gradient_premultiplied = gradient.interpolation_alpha_space
                == peniko::InterpolationAlphaSpace::Premultiplied;
            q.colors = [a.components, b.components];
            q.gradient = [
                ((line.start.x - local.x0) / local.width()) as f32,
                ((line.start.y - local.y0) / local.height()) as f32,
                ((line.end.x - local.x0) / local.width()) as f32,
                ((line.end.y - local.y0) / local.height()) as f32,
            ];
        }
        _ => return Err(unsupported(index, "image brush")),
    }
    Ok(())
}
impl Renderer {
    /// Compile supported shared commands while preserving order and clip scopes.
    /// Fails atomically: no partial frame is submitted if an operation is unsupported.
    #[tracing::instrument(
        level = "debug",
        target = "plico::perf",
        name = "wgpu.prepare_scene",
        skip_all
    )]
    pub fn prepare_scene(
        &mut self,
        scene: &Scene,
        size: [u32; 2],
    ) -> Result<std::rc::Rc<PreparedScene>> {
        self.validate_frame(0, size, [0.; 4], 0.)?;
        #[cfg(all(target_os = "linux", feature = "system-text"))]
        self.begin_font_prefetch();
        let prepared = self.prepare_scene_with_clip(
            SceneSource::Retained(scene),
            size,
            Rect::new(0., 0., size[0] as f64, size[1] as f64),
            None,
        );
        match &prepared {
            Ok(root) => self.prepared_cache.publish(root),
            Err(_) => self.prepared_cache.discard_staged(),
        }
        prepared
    }
    fn prepare_scene_with_clip(
        &mut self,
        source: SceneSource<'_>,
        size: [u32; 2],
        root_clip: Rect,
        preferred: Option<&std::rc::Rc<PreparedScene>>,
    ) -> Result<std::rc::Rc<PreparedScene>> {
        if self.scene_prepare_depth > 16 {
            return Err(unsupported(0, "layer preparation depth exceeds 16"));
        }
        self.scene_prepare_depth += 1;
        let result = self.prepare_scene_inner(source, size, root_clip, preferred);
        self.scene_prepare_depth -= 1;
        result
    }
    fn prepare_scene_inner(
        &mut self,
        source: SceneSource<'_>,
        size: [u32; 2],
        root_clip: Rect,
        preferred: Option<&std::rc::Rc<PreparedScene>>,
    ) -> Result<std::rc::Rc<PreparedScene>> {
        // Root and child layers at the same viewport can have different paint
        // content. Scope depth partitions the probe without replacing the exact
        // comparison of retained commands.
        let key = (size, root_clip_key(root_clip), self.scene_prepare_depth);
        #[cfg(all(target_os = "linux", feature = "system-text"))]
        let paragraph_generation = self.paragraph_generation();
        let preferred = preferred.filter(|scene| scene.key == key);
        let snapshot = match source {
            SceneSource::Isolated(scene) => Some(scene),
            _ => None,
        };
        if let Some(cached) = self
            .prepared_cache
            .find(key, preferred, snapshot, |prepared| {
                #[cfg(all(target_os = "linux", feature = "system-text"))]
                if prepared.paragraph_generation != paragraph_generation {
                    return false;
                }
                source.matches(&prepared.source)
            })
        {
            self.scene_cache_hits += 1;
            return Ok(cached);
        }
        let isolated_snapshot = snapshot.is_some();
        let source = source.into_owned();
        let previous = preferred
            .cloned()
            .or_else(|| self.prepared_cache.previous(key));
        let retained = previous.as_ref().map(|previous| {
            let (minimum, count) = previous
                .payloads
                .quads
                .leading
                .as_ref()
                .map_or((QUAD_BLOCK_LEN, 0), |(quads, count)| {
                    (QUAD_BLOCK_LEN.max(quads.quads.len().div_ceil(2)), *count)
                });
            (&previous.source, &previous.flattened, minimum..=count)
        });
        let flattened = PreparedCommands::expand_for_replay(&source, retained, true);
        let scene = &flattened;
        let compatible_previous = previous.as_ref();
        #[cfg(all(target_os = "linux", feature = "system-text"))]
        let compatible_previous = compatible_previous
            .filter(|prepared| prepared.paragraph_generation == paragraph_generation);
        #[cfg(all(target_os = "linux", feature = "system-text"))]
        let mut previous_text = compatible_previous
            .iter()
            .flat_map(|prepared| prepared.payloads.text.iter())
            .peekable();
        let mut clips = vec![root_clip];
        let mut analytic_clips: Vec<Option<analytic_clip::AnalyticClip>> = vec![None];
        let mut masks: Vec<
            Option<std::rc::Rc<crate::mask::CoverageMask<crate::mask::CoveragePixels>>>,
        > = vec![None];
        let mut draws = Vec::new();
        let mut payloads = Payloads::default();
        let mut has_child_image_sources = false;
        let mut layer_indices = Vec::new();
        let mut pending_paths = Vec::new();
        let mut transformed_paths = Vec::new();
        let mut positioned_glyphs = Vec::new();
        let mut backdrop_groups = Vec::new();
        let mut backdrop_shaders = Vec::new();
        let mut skip_children = 0;
        let mut root_fills = 0;
        let mut reused_fills = None;
        if let Some(previous) = &previous
            && let Some((quads, count)) = &previous.payloads.quads.leading
        {
            // The shared root range has no clips, resources or backdrop reads.
            let prefix = scene.matching_fill_prefix(&previous.flattened, *count);
            root_fills = prefix.count();
            if root_fills >= QUAD_BLOCK_LEN && root_fills * 2 >= quads.quads.len() {
                payloads.quads.leading = Some((quads.clone(), root_fills));
                reused_fills = Some(prefix);
            } else {
                root_fills = 0;
            }
        }
        let reused_root_fills = root_fills;
        let mut previous_runs = replay_runs::ReplayRunLookup::new(previous.as_deref());
        let mut replay_runs = Vec::new();
        let mut gpu_path_gradients = Vec::new();
        let mut inserted = 0;
        let mut ink = vec![None; scene.len() - reused_root_fills];
        let mut shared = compatible_previous
            .filter(|_| self.scene_prepare_depth == 1)
            .and_then(|old| replay_runs::projection(old, scene));
        let mut commands = scene.iter_from(reused_root_fills).enumerate();
        while let Some((offset, command)) = commands.nth(std::mem::take(&mut skip_children)) {
            let index = offset + reused_root_fills;
            if clips.len() == 1
                && let Some(span) = shared.take_if(|span| span.start == index)
            {
                let count = span.commands.len();
                let prepared = span.prepare(self, size, root_clip)?;
                // Keep per-command ink for damage tracking, even though the
                // ordered draw stream can reference this whole range at once.
                for (i, slot) in ink[offset..offset + count].iter_mut().enumerate() {
                    *slot = prepared.ink_at(i);
                }
                let start = reused_root_fills + draws.len() + inserted;
                inserted += prepared.draw_count();
                has_child_image_sources |= prepared.has_image_sources;
                replay_runs.push(ReplayRun {
                    bounds: prepared.content_bounds().map(|r| r.inflate(1., 1.)),
                    scene: prepared,
                    source_command: index,
                    start,
                    inserted,
                });
                skip_children = count - 1;
                continue;
            }
            let ink_slot = &mut ink[index - reused_root_fills];
            let clip = *clips.last().unwrap();
            let first_draw = draws.len();
            // Lower picture filters to the existing SVG/brush geometry paths.
            // Keep the sampling flag on this draw, including affine masked images.
            let mut rotation_ticks = 0;
            let mut spinning = false;
            let mut grayscale = false;
            let mut tint = None;
            let picture;
            let command = if let PaintCommand::FilteredPicture {
                source,
                transform,
                tint: mask_color,
                grayscale: gray,
            } = command
            {
                grayscale = *gray;
                tint = mask_color.map(|c| crate::image::ImageTint::Color(c.components));
                picture = match source {
                    plico_renderer::PictureSource::Bitmap(image) => PaintCommand::Fill {
                        fill: peniko::Fill::NonZero,
                        transform: *transform,
                        brush: Brush::Image(image.clone()),
                        brush_transform: None,
                        shape: PaintShape::record(
                            &Rect::new(0., 0., image.image.width.into(), image.image.height.into()),
                            0.1,
                        ),
                    },
                    plico_renderer::PictureSource::RotatedSvg(document, ticks)
                    | plico_renderer::PictureSource::SpinningSvg(document, ticks) => {
                        spinning = matches!(source, plico_renderer::PictureSource::SpinningSvg(..));
                        rotation_ticks = *ticks;
                        PaintCommand::Svg {
                            document: document.clone(),
                            transform: *transform,
                        }
                    }
                    plico_renderer::PictureSource::Svg(document) => PaintCommand::Svg {
                        document: document.clone(),
                        transform: *transform,
                    },
                };
                &picture
            } else {
                command
            };
            let image_path = match command {
                PaintCommand::Fill {
                    shape,
                    transform,
                    brush: Brush::Image(image),
                    brush_transform,
                    ..
                } => Some((shape, transform, image, brush_transform, false)),
                PaintCommand::Stroke {
                    shape,
                    transform,
                    brush: Brush::Image(image),
                    brush_transform,
                    ..
                } => Some((shape, transform, image, brush_transform, true)),
                _ => None,
            };
            if let Some((shape, transform, image, brush_transform, stroke)) = image_path {
                let axis = |t: Affine| {
                    let [a, b, c, d, e, f] = t.as_coeffs();
                    [a, b, c, d, e, f].iter().all(|v| v.is_finite())
                        && a > 0.
                        && d > 0.
                        && b == 0.
                        && c == 0.
                };
                let fast = !stroke
                    && geometry(shape).is_some_and(|(_, radii)| {
                        axis(*transform)
                            && (radii.iter().all(|r| *r == 0.)
                                || (transform.as_coeffs()[0] - transform.as_coeffs()[3]).abs()
                                    < 1e-9)
                    })
                    && axis(brush_transform.unwrap_or(Affine::IDENTITY));
                if !fast {
                    let source = *transform * brush_transform.unwrap_or(Affine::IDENTITY);
                    let coefficients = source.as_coeffs();
                    let det = source.determinant();
                    if !coefficients.iter().all(|v| v.is_finite())
                        || !det.is_finite()
                        || det.abs() < 1e-12
                        || image.image.width == 0
                        || image.image.height == 0
                    {
                        return Err(unsupported(
                            index,
                            "invalid affine image transform or dimensions",
                        ));
                    }
                    let uv = Affine::scale_non_uniform(
                        1. / image.image.width as f64,
                        1. / image.image.height as f64,
                    ) * source.inverse();
                    let uv = uv.as_coeffs().map(|value| value as f32);
                    let parent = masks.last().unwrap().clone();
                    let mut mask_command = command.clone();
                    match &mut mask_command {
                        PaintCommand::Fill {
                            brush,
                            brush_transform,
                            ..
                        }
                        | PaintCommand::Stroke {
                            brush,
                            brush_transform,
                            ..
                        } => {
                            *brush = peniko::Color::WHITE.into();
                            *brush_transform = None;
                        }
                        _ => unreachable!(),
                    }
                    let coverage = self
                        .paths
                        .raster_for_scene(
                            &mask_command,
                            Rect::new(
                                f64::NEG_INFINITY,
                                f64::NEG_INFINITY,
                                f64::INFINITY,
                                f64::INFINITY,
                            ),
                            clip,
                            true,
                        )
                        .map_err(|error| match error {
                            Error::Unsupported { reason, .. } => unsupported(index, reason),
                            other => other,
                        })?;
                    if let Some(raster) = coverage {
                        let crate::path::RasterImage::Coverage(coverage) = raster.image else {
                            unreachable!("white mask produces coverage pixels");
                        };
                        let mask =
                            self.masks
                                .intersect(coverage, raster.bounds, parent.as_deref())?;
                        let bounds = mask.bounds();
                        let q = quad(bounds, [0.; 4], Affine::IDENTITY, clip, index)?;
                        *ink_slot = Some(bounds);
                        draws.push(mask_draw(&mut payloads, mask));
                        draws.push(image_draw(
                            &mut payloads,
                            crate::image::ImageQuad {
                                grayscale,
                                tint,
                                quad: q,
                                image: image.image.clone(),
                                uv: [0., 0., 1., 1.],
                                uv_transform: Some(uv),
                                quality: image.sampler.quality,
                                extend: [image.sampler.x_extend, image.sampler.y_extend],
                                alpha: image.sampler.alpha,
                            },
                        ));
                        draws.push(match parent {
                            Some(mask) => mask_draw(&mut payloads, mask),
                            None => PreparedDraw::ResetMask,
                        });
                    } else {
                        crate::image::validate_sampling(image.sampler.alpha, &uv)?;
                        self.validate_image_source(&image.image)?;
                        *ink_slot = Some(Rect::ZERO);
                    }
                    continue;
                }
            }
            let fallback = match command {
                PaintCommand::Fill {
                    shape,
                    transform,
                    brush: paint,
                    brush_transform,
                    ..
                } => {
                    geometry(shape).is_none()
                        || (!matches!(paint, Brush::Image(_))
                            && uniform(*transform, index).is_err())
                        || (matches!(paint, Brush::Gradient(_))
                            && (brush_transform.is_some_and(|t| t != Affine::IDENTITY)
                                || geometry(shape).is_some_and(|(rect, _)| {
                                    brush(
                                        &mut Quad::new([0., 0., 1., 1.], [0.; 4]),
                                        paint,
                                        rect,
                                        index,
                                    )
                                    .is_err()
                                })))
                }
                PaintCommand::Stroke {
                    shape,
                    transform,
                    style,
                    brush,
                    ..
                } => {
                    geometry(shape).is_none()
                        || uniform(*transform, index).is_err()
                        || !style.dash_pattern.is_empty()
                        || style.join == kurbo::Join::Bevel
                        || matches!(brush, Brush::Gradient(_))
                }
                _ => false,
            };
            if fallback {
                let analytic = match command {
                    PaintCommand::Stroke { shape, .. } => match shape.primitive() {
                        Some(PrimitiveShape::CircularArc(_)) => circular_arc(command, clip, index)?,
                        _ => elliptical_ring(command, clip, index)?,
                    },
                    _ => match continuous_box(command, clip, index)? {
                        Some(q) => Some(q),
                        None => oriented_rounded_fill(command, clip, index)?,
                    },
                };
                if let Some(mut q) = analytic {
                    if let Some(analytic) = *analytic_clips.last().unwrap() {
                        analytic.apply(&mut q);
                    }
                    let draw = PreparedDraw::Quad(payloads.quads.push(q));
                    *ink_slot = Some(draw.ink_bounds(&payloads));
                    draws.push(draw);
                    continue;
                }
                use crate::path::TransformedPath;
                let transformed = if tint.is_none() {
                    self.paths.raster_transformed(command, clip)?
                } else {
                    TransformedPath::Fallback
                };
                match transformed {
                    TransformedPath::Draw { raster, bounds, uv } => {
                        let mut q = quad(bounds, [0.; 4], Affine::IDENTITY, clip, index)?;
                        if let Some(analytic) = *analytic_clips.last().unwrap() {
                            analytic.apply(&mut q);
                        }
                        *ink_slot = Some(bounds);
                        // Keep the standalone texture for masks whose filter
                        // needs its own mip chain.
                        if raster.tint.is_some()
                            && !crate::image::ImageCache::supports_mipmaps(&raster.image)
                        {
                            transformed_paths.push(payloads.images.len());
                        }
                        draws.push(image_draw(
                            &mut payloads,
                            crate::image::ImageQuad {
                                grayscale,
                                tint: raster.tint,
                                quad: q,
                                image: raster.image,
                                uv: [0., 0., 1., 1.],
                                uv_transform: Some(uv.as_coeffs().map(|v| v as f32)),
                                quality: peniko::ImageQuality::Medium,
                                extend: [peniko::Extend::Pad; 2],
                                alpha: 1.,
                            },
                        ));
                        continue;
                    }
                    TransformedPath::Hidden => {
                        *ink_slot = Some(Rect::ZERO);
                        continue;
                    }
                    TransformedPath::Fallback => {}
                }
                let recolors_path = tint.is_none()
                    && path_gradient::AnimatedGradient::uses_gradient(command)
                    && previous.as_ref().is_some_and(|previous| {
                        previous.flattened.get(index).is_some_and(|old| {
                            path_gradient::AnimatedGradient::tracks_recolor(
                                command,
                                old,
                                previous.gpu_path_gradients.binary_search(&index).is_ok(),
                            )
                        })
                    });
                let path_gradient = recolors_path
                    .then(|| path_gradient::AnimatedGradient::new(command, root_clip))
                    .flatten();
                #[cfg(test)]
                let path_gradient = path_gradient.filter(|_| !self.force_cpu_path_gradients);
                if path_gradient.is_some() {
                    gpu_path_gradients.push(index);
                }
                let gradient_coverage_command = path_gradient
                    .as_ref()
                    .map(|_| path_gradient::AnimatedGradient::coverage_command(command));
                let raster = self
                    .paths
                    .raster_for_scene(
                        gradient_coverage_command.as_ref().unwrap_or(command),
                        root_clip,
                        clip,
                        tint.is_none(),
                    )
                    .map_err(|error| match error {
                        Error::Unsupported { reason, .. } => unsupported(index, reason),
                        other => other,
                    })?;
                if let Some(crate::path::Rasterized {
                    image,
                    bounds,
                    tint: path_tint,
                }) = raster
                {
                    let q = quad(bounds, [0.; 4], Affine::IDENTITY, clip, index)?;
                    match image {
                        crate::path::RasterImage::Coverage(image) => {
                            let Some(crate::image::ImageTint::PathCoverage(tint)) = path_tint
                            else {
                                unreachable!("a painted coverage raster has a path tint");
                            };
                            draws.push(PreparedDraw::CoveragePath(stash(
                                &mut payloads.coverage_paths,
                                crate::image::CoveragePath {
                                    quad: q,
                                    image,
                                    tint: path_gradient.as_ref().map_or(
                                        crate::image::CoverageTint::Path(tint),
                                        |gradient| {
                                            crate::image::CoverageTint::Gradient(Box::new(
                                                gradient.at(bounds),
                                            ))
                                        },
                                    ),
                                    grayscale,
                                },
                            )));
                        }
                        crate::path::RasterImage::Color(image) => {
                            if !self.has_image_texture(&image) {
                                pending_paths.push(payloads.images.len());
                            }
                            draws.push(image_draw(
                                &mut payloads,
                                crate::image::ImageQuad {
                                    grayscale,
                                    tint: tint.or(path_tint),
                                    quad: q,
                                    image,
                                    uv: [0., 0., 1., 1.],
                                    uv_transform: None,
                                    quality: peniko::ImageQuality::Low,
                                    extend: [peniko::Extend::Pad; 2],
                                    alpha: 1.,
                                },
                            ));
                        }
                    }
                } else {
                    *ink_slot = Some(Rect::ZERO);
                }
            } else {
                match command {
                    PaintCommand::FilteredPicture { .. } => {
                        unreachable!("picture already lowered")
                    }
                    PaintCommand::ExternalSurface {
                        surface,
                        transform,
                        alpha,
                    } => {
                        let [width, height] = surface.dimensions();
                        if surface.backend() != "wgpu"
                            || width == 0
                            || height == 0
                            || !alpha.is_finite()
                            || !(0. ..=1.).contains(alpha)
                        {
                            return Err(unsupported(index, "invalid external wgpu surface"));
                        }
                        if crate::external::surface_size(surface) != Some([width, height]) {
                            return Err(unsupported(index, "external surface resource mismatch"));
                        }
                        let rect = Rect::new(0., 0., f64::from(width), f64::from(height));
                        let q = rectangular_quad(rect, *transform, clip, index)?;
                        draws.push(external_image_draw(
                            &mut payloads,
                            crate::image::ExternalImageQuad {
                                quad: q,
                                surface: surface.clone(),
                                alpha: *alpha,
                            },
                        ));
                    }
                    PaintCommand::Erase {
                        transform,
                        shape,
                        opacity,
                    } => {
                        if !opacity.is_finite() || !(0. ..=1.).contains(opacity) {
                            return Err(unsupported(index, "invalid erase opacity"));
                        }
                        if *opacity == 0. || clip.width() <= 0. || clip.height() <= 0. {
                            *ink_slot = Some(Rect::ZERO);
                            continue;
                        }
                        let colors = [[0., 0., 0., *opacity]; 2];
                        if let Some((rect, radii)) = geometry(shape)
                            && let Ok(mut q) = quad(rect, radii, *transform, clip, index)
                        {
                            q.colors = colors;
                            draws.push(PreparedDraw::Erase(payloads.quads.push(q)));
                        } else {
                            let fill = PaintCommand::Fill {
                                fill: peniko::Fill::NonZero,
                                transform: *transform,
                                brush: peniko::Color::WHITE.into(),
                                brush_transform: None,
                                shape: shape.clone(),
                            };
                            let raster = self.paths.raster_coverage(&fill, clip).map_err(
                                |error| match error {
                                    Error::Unsupported { reason, .. } => unsupported(index, reason),
                                    other => other,
                                },
                            )?;
                            if let Some((image, bounds)) = raster {
                                let parent = masks.last().unwrap();
                                let mask =
                                    self.masks.intersect(image, bounds, parent.as_deref())?;
                                let bounds = mask.bounds();
                                let mut q = quad(bounds, [0.; 4], Affine::IDENTITY, clip, index)?;
                                q.colors = colors;
                                *ink_slot = Some(bounds);
                                draws.push(mask_draw(&mut payloads, mask));
                                draws.push(PreparedDraw::Erase(payloads.quads.push(q)));
                                draws.push(match parent {
                                    Some(mask) => mask_draw(&mut payloads, mask.clone()),
                                    None => PreparedDraw::ResetMask,
                                });
                            } else {
                                *ink_slot = Some(Rect::ZERO);
                            }
                        }
                    }
                    PaintCommand::Fill {
                        transform,
                        brush: paint,
                        brush_transform,
                        shape,
                        fill: _,
                    } => {
                        if !matches!(paint, Brush::Image(_))
                            && brush_transform.is_some_and(|t| t != Affine::IDENTITY)
                        {
                            return Err(unsupported(index, "brush transform"));
                        }
                        let (rect, radii) = geometry(shape).ok_or_else(|| {
                            unsupported(index, "arbitrary paths need a path raster backend")
                        })?;
                        if rect.width() <= 0. || rect.height() <= 0. {
                            continue;
                        }
                        if let Brush::Image(image) = paint {
                            let [a, b, c, d, e, f] = transform.as_coeffs();
                            if ![a, b, c, d, e, f].iter().all(|v| v.is_finite())
                                || a <= 0.
                                || d <= 0.
                                || b != 0.
                                || c != 0.
                                || (radii.iter().any(|r| *r > 0.) && (a - d).abs() > 1e-9)
                            {
                                return Err(unsupported(
                                    index,
                                    "rotated/sheared image or elliptical image corners",
                                ));
                            }
                            let mut q = quad(rect, radii, Affine::IDENTITY, clip, index)?;
                            q.rect = [
                                (rect.x0 * a + e) as f32,
                                (rect.y0 * d + f) as f32,
                                (rect.width() * a) as f32,
                                (rect.height() * d) as f32,
                            ];
                            q.radii = radii.map(|radius| (radius * a) as f32);
                            let [sx, by, cx, sy, tx, ty] =
                                brush_transform.unwrap_or(Affine::IDENTITY).as_coeffs();
                            if ![sx, by, cx, sy, tx, ty].iter().all(|v| v.is_finite())
                                || sx <= 0.
                                || sy <= 0.
                                || by != 0.
                                || cx != 0.
                            {
                                return Err(unsupported(index, "rotated/sheared image brush"));
                            }
                            let iw = image.image.width as f64 * sx;
                            let ih = image.image.height as f64 * sy;
                            let draw = crate::image::ImageQuad {
                                grayscale,
                                tint,
                                quad: q,
                                image: image.image.clone(),
                                uv_transform: None,
                                quality: image.sampler.quality,
                                extend: [image.sampler.x_extend, image.sampler.y_extend],
                                alpha: image.sampler.alpha,
                                uv: [
                                    ((rect.x0 - tx) / iw) as f32,
                                    ((rect.y0 - ty) / ih) as f32,
                                    (rect.width() / iw) as f32,
                                    (rect.height() / ih) as f32,
                                ],
                            };
                            let bounds = device_rect(draw.quad.rect);
                            if bounds.is_finite()
                                && bounds.intersect(clip.inflate(2., 2.)).is_zero_area()
                            {
                                draw.validate()?;
                                self.validate_image_source(&draw.image)?;
                                *ink_slot = Some(bounds);
                                continue;
                            }
                            draws.push(image_draw(&mut payloads, draw));
                        } else {
                            let mut q = quad(rect, radii, *transform, clip, index)?;
                            // Match MyGO's Painter.snap for analytical UI
                            // chrome. Text and arbitrary paths keep their
                            // subpixel positions; rectangles, rounded
                            // rectangles and their gradients get crisp,
                            // independently rounded physical edges.
                            if shape.snaps_to_pixels() {
                                snap_quad_rect(&mut q);
                            }
                            brush(&mut q, paint, rect, index)?;
                            draws.push(PreparedDraw::Quad(payloads.quads.push(q)));
                        }
                    }
                    PaintCommand::Stroke {
                        style,
                        transform,
                        brush: paint,
                        brush_transform,
                        shape,
                    } => {
                        if brush_transform.is_some_and(|t| t != Affine::IDENTITY)
                            || !style.dash_pattern.is_empty()
                        {
                            return Err(unsupported(index, "transformed/dashed stroke"));
                        }
                        let Brush::Solid(color) = paint else {
                            return Err(unsupported(index, "non-solid stroke"));
                        };
                        let (rect, radii) = geometry(shape).ok_or_else(|| {
                            unsupported(index, "arbitrary paths need a path raster backend")
                        })?;
                        let half = style.width * 0.5;
                        // The outer edge keeps the arc of every rounded corner.
                        // A round join rounds the square corners too; a miter
                        // join leaves them sharp. Bevels have no quad form.
                        let outer_radii = if style.join == kurbo::Join::Round {
                            radii.map(|radius| radius + half)
                        } else if style.join == kurbo::Join::Miter {
                            radii.map(|radius| if radius > 0. { radius + half } else { 0. })
                        } else {
                            return Err(unsupported(index, "beveled rectangle stroke"));
                        };
                        let mut q = quad(rect.inset(half), outer_radii, *transform, clip, index)?;
                        let physical_width = style.width * uniform(*transform, index)?.0;
                        // MyGO snaps box edges and rounds every non-zero border
                        // to at least one physical pixel. A fixed logical 0.5
                        // offset only aligns at 1×; at 1.25×/1.5× it otherwise
                        // spreads a checkbox rim across adjacent pixels.
                        q.border_width = if shape.snaps_to_pixels() {
                            snap_quad_rect(&mut q);
                            physical_width.round().max(1.) as f32
                        } else {
                            physical_width as f32
                        };
                        q.border_color = color.components;
                        draws.push(PreparedDraw::Quad(payloads.quads.push(q)));
                    }
                    PaintCommand::PushLayer {
                        blend,
                        alpha,
                        transform,
                        clip: shape,
                        filter,
                    } => {
                        if blend.mix != peniko::Mix::Normal
                            || !matches!(
                                blend.compose,
                                peniko::Compose::SrcOver
                                    | peniko::Compose::Plus
                                    | peniko::Compose::PlusLighter
                            )
                        {
                            return Err(unsupported(index, "layer blend mode/filter"));
                        }
                        let blur = filter
                            .map(|mut blur| {
                                if !blur.is_valid() {
                                    return Err(unsupported(index, "invalid layer blur sigma"));
                                }
                                let ([sx, sy], _) = axis_scales(*transform, index)?;
                                blur.sigma *= (sx * sy).sqrt() as f32;
                                if !blur.sigma.is_finite() || blur.sigma > 64. {
                                    return Err(unsupported(
                                        index,
                                        "blur sigma exceeds 64 physical pixels",
                                    ));
                                }
                                Ok(blur)
                            })
                            .transpose()?;
                        if !alpha.is_finite() || !(0. ..=1.).contains(alpha) {
                            return Err(unsupported(index, "invalid layer alpha"));
                        }
                        let mut depth = 1;
                        let mut end = None;
                        let children = scene.contiguous_tail_from(index + 1);
                        for (offset, command) in children.iter().enumerate() {
                            match command {
                                PaintCommand::PushLayer { .. } | PaintCommand::PushClip { .. } => {
                                    depth += 1
                                }
                                PaintCommand::PopLayer => {
                                    depth -= 1;
                                    if depth == 0 {
                                        end = Some(offset + index + 1);
                                        break;
                                    }
                                }
                                _ => {}
                            }
                        }
                        let end =
                            end.ok_or_else(|| unsupported(index, "unclosed isolated layer"))?;
                        // The child slice is consumed (or culled) by this layer.
                        // Jump past it and the closing command in the parent.
                        skip_children = end - index;
                        *ink_slot = Some(Rect::ZERO);
                        // The supported normal compositions leave the parent
                        // unchanged at zero opacity, even with a child filter.
                        if *alpha == 0. {
                            continue;
                        }
                        let parent = masks.last().unwrap().clone();
                        let mut layer_clip = clip;
                        let mut composite_mask = parent.clone();
                        if let Some(shape) = shape {
                            if let Some((rect, radii)) = geometry(shape)
                                && radii.iter().all(|r| *r == 0.)
                                && uniform(*transform, index).is_ok()
                            {
                                layer_clip =
                                    layer_clip.intersect(transform.transform_rect_bbox(rect));
                            } else {
                                let command = PaintCommand::Fill {
                                    fill: peniko::Fill::NonZero,
                                    transform: *transform,
                                    brush: peniko::Color::WHITE.into(),
                                    brush_transform: None,
                                    shape: shape.clone(),
                                };
                                let viewport =
                                    clip_raster_viewport(root_clip, clip, parent.as_deref());
                                if let Some((image, bounds)) =
                                    self.paths.raster_coverage(&command, viewport)?
                                {
                                    let mask =
                                        self.masks.intersect(image, bounds, parent.as_deref())?;
                                    let bounds = mask_clip_bounds(shape, *transform, mask.bounds());
                                    layer_clip = layer_clip.intersect(bounds);
                                    composite_mask = Some(mask);
                                } else {
                                    layer_clip = Rect::ZERO;
                                }
                            }
                        }
                        // A filter can pull source content into its output
                        // clip, but it cannot draw outside that clip.
                        if layer_clip.is_zero_area() {
                            continue;
                        }
                        let commands = &children[..end - index - 1];
                        let child = match commands {
                            [PaintCommand::Fragment { scene, transform }]
                                if *transform == Affine::IDENTITY =>
                            {
                                SceneSource::Isolated(scene)
                            }
                            _ => SceneSource::Layer(commands),
                        };
                        // The previous sibling at this position is a lookup
                        // hint. The exact match still permits reorder and reuse.
                        let preferred_child = previous
                            .as_ref()
                            .and_then(|scene| scene.payloads.layers.get(payloads.layers.len()))
                            .map(|layer| &layer.scene);
                        // The viewport is an output clip, not a limit on source
                        // samples needed by a filter. Carry its halo through
                        // nested groups and include it in prepared-cache identity.
                        let reach = blur.map_or(0., |b| (4. * b.sigma as f64).ceil());
                        let child = self
                            .prepare_scene_with_clip(
                                child,
                                size,
                                root_clip.inflate(reach, reach),
                                preferred_child,
                            )
                            .map_err(|error| match error {
                                Error::Unsupported { command, reason } => {
                                    unsupported(index + 1 + command, reason)
                                }
                                other => other,
                            })?;
                        let can_flatten = blur.is_none()
                            && blend.compose == peniko::Compose::SrcOver
                            && composite_mask.is_none()
                            && analytic_clips.last().unwrap().is_none();
                        #[cfg(test)]
                        let can_flatten = can_flatten && !self.force_full_opacity_pass;
                        if can_flatten
                            && let Some((fills, bounds)) =
                                flat_opacity::flat_opacity(&child, layer_clip, *alpha)
                        {
                            *ink_slot = Some(bounds);
                            draws.extend(
                                fills
                                    .into_iter()
                                    .map(|quad| PreparedDraw::Quad(payloads.quads.push(quad))),
                            );
                            continue;
                        }
                        // Filter sources still need their entire sampling halo.
                        // Unfiltered opacity groups only need the submitted ink;
                        // their clip often intentionally covers the whole window
                        // so children may overflow their parent's layout box.
                        let unfiltered_ink = blur.is_none().then(|| {
                            child
                                .content_bounds()
                                .unwrap_or(Rect::ZERO)
                                .intersect(layer_clip)
                        });
                        // Like MyGO's groupLayer, size a local opacity group
                        // from its clipped ink. Pool bucketing below keeps
                        // nearby content sizes on the same texture class.
                        // Keep the existing sizing rule for backdrop groups,
                        // whose raster must also hold the sampled backdrop.
                        let target_bounds = unfiltered_ink
                            .filter(|ink| {
                                !child.reads_backdrop() || ink.area() * 4. < layer_clip.area()
                            })
                            .unwrap_or(layer_clip);
                        #[cfg(test)]
                        let target_bounds = if self.force_full_opacity_pass {
                            layer_clip
                        } else {
                            target_bounds
                        };
                        if target_bounds.is_zero_area() {
                            continue;
                        }
                        let bounds = Rect::new(
                            target_bounds.x0.floor() - reach,
                            target_bounds.y0.floor() - reach,
                            target_bounds.x1.ceil() + reach,
                            target_bounds.y1.ceil() + reach,
                        );
                        let output_clip = layer_clip.intersect(bounds);
                        let local_sampling = !child.reads_backdrop()
                            && blur.is_none_or(|blur| {
                                blur.edge == plico_renderer::filter::BlurEdge::Transparent
                            });
                        let mut source_ink = None;
                        let bounds = if local_sampling && blur.is_some() {
                            let Some(ink) = child.content_bounds() else {
                                continue;
                            };
                            // Transparent edges can only spread submitted ink
                            // by the kernel radius. Preserve off-clip source
                            // pixels within that reach and dispatch no work for
                            // the second, empty halo around an expanded clip.
                            if child.payloads.layers.is_empty()
                                && child.payloads.effects.is_empty()
                                && child.payloads.external_images.is_empty()
                            {
                                // Include pixel rounding and device coverage at
                                // clipped edges when proving which samples are zero.
                                source_ink = Some(ink.inflate(1., 1.).expand());
                            }
                            let active = ink.inflate(reach, reach).expand().intersect(bounds);
                            if active.is_zero_area() {
                                continue;
                            }
                            active
                        } else {
                            bounds
                        };
                        // Pool by nearby sizes during animation. Extra pixels
                        // follow the originally visible area and retain its
                        // clip. For transparent Gaussian edges they are also
                        // beyond the original sampling halo.
                        let padded = if local_sampling {
                            padded_layer_bounds(bounds, self.layer_texture_limit())
                        } else {
                            bounds
                        };
                        let q = quad(padded, [0.; 4], Affine::IDENTITY, output_clip, index)?;
                        let source_ink = source_ink.and_then(|ink| {
                            let [x, y, width, height] = q.rect.map(f64::from);
                            let ink = ink.intersect(Rect::new(x, y, x + width, y + height));
                            (ink.width() > 0. && ink.height() > 0.).then_some([
                                (ink.x0 - x) as u32,
                                (ink.y0 - y) as u32,
                                (ink.x1 - x) as u32,
                                (ink.y1 - y) as u32,
                            ])
                        });
                        let layer = PreparedLayer {
                            scene: child,
                            quad: q,
                            alpha: *alpha,
                            additive: blend.compose != peniko::Compose::SrcOver,
                            blur,
                            source_ink,
                        };
                        if layer.scene.reads_backdrop() {
                            backdrop_groups.push((
                                index,
                                layer.backdrop_context_bounds(),
                                output_clip,
                            ));
                        }
                        // Damage follows the visible output, not the layer's
                        // layout clip or the extra padding in its texture slot.
                        *ink_slot = Some(unfiltered_ink.unwrap_or(bounds).intersect(output_clip));
                        if let Some(mask) = composite_mask {
                            draws.push(mask_draw(&mut payloads, mask));
                        }
                        layer_indices.push(reused_root_fills + draws.len() + inserted);
                        has_child_image_sources |= layer.scene.has_image_sources;
                        draws.push(layer_draw(&mut payloads, layer));
                        draws.push(match parent {
                            Some(mask) => mask_draw(&mut payloads, mask),
                            None => PreparedDraw::ResetMask,
                        });
                    }
                    PaintCommand::Fragment {
                        scene: run,
                        transform,
                    } if *transform == Affine::IDENTITY
                        && clips.len() == 1
                        && run.is_local_replay_run() =>
                    {
                        let (prepared, bounds) =
                            if let Some(cached) = previous_runs.find(replay_runs.len(), run) {
                                (cached.scene.clone(), cached.bounds)
                            } else {
                                let prepared = self.prepare_scene_with_clip(
                                    SceneSource::Retained(run),
                                    size,
                                    root_clip,
                                    None,
                                )?;
                                let bounds = prepared
                                    .content_bounds()
                                    .map(|bounds| bounds.inflate(1., 1.));
                                (prepared, bounds)
                            };
                        *ink_slot = bounds;
                        if prepared.draw_count() != 0 {
                            let start = reused_root_fills + draws.len() + inserted;
                            inserted += prepared.draw_count();
                            has_child_image_sources |= prepared.has_image_sources;
                            replay_runs.push(ReplayRun {
                                scene: prepared,
                                source_command: index,
                                bounds,
                                start,
                                inserted,
                            });
                        }
                    }
                    PaintCommand::PushClip {
                        transform,
                        clip: shape,
                    } => {
                        if clips.len() >= 128 {
                            return Err(unsupported(index, "clip depth exceeds 128"));
                        }
                        let previous = masks.last().unwrap().clone();
                        let hard = analytic_clip::hard_clip(shape, *transform, index);
                        if let Some(parent_analytic) = *analytic_clips.last().unwrap()
                            && !analytic_clip::clip_bounds(shape, *transform, index)
                                .is_some_and(|bounds| parent_analytic.opaque_over(bounds))
                        {
                            let analytic = hard
                                .and_then(|hard| parent_analytic.crop(hard))
                                .ok_or_else(|| {
                                    unsupported(index, "unreduced analytical clip scope")
                                })?;
                            clips.push(analytic.bounds);
                            analytic_clips.push((analytic.radii != [0.; 4]).then_some(analytic));
                            masks.push(previous);
                        } else if let Some(hard) = hard {
                            clips.push(clip.intersect(hard));
                            analytic_clips.push(None);
                            masks.push(previous);
                        } else if !self.force_no_analytic_clip_reduction
                            && previous.is_none()
                            && let Some(analytic) = analytic_clip::reduce_clip(
                                scene.contiguous_tail_from(index),
                                index,
                                shape,
                                *transform,
                                clip,
                            )
                        {
                            clips.push(analytic.bounds);
                            analytic_clips.push((analytic.radii != [0.; 4]).then_some(analytic));
                            masks.push(previous);
                        } else {
                            let command = PaintCommand::Fill {
                                fill: peniko::Fill::NonZero,
                                transform: *transform,
                                brush: peniko::Color::WHITE.into(),
                                brush_transform: None,
                                shape: shape.clone(),
                            };
                            let viewport =
                                clip_raster_viewport(root_clip, clip, previous.as_deref());
                            let raster = self.paths.raster_coverage(&command, viewport).map_err(
                                |error| match error {
                                    Error::Unsupported { reason, .. } => unsupported(index, reason),
                                    other => other,
                                },
                            )?;
                            if let Some((image, bounds)) = raster {
                                let mask =
                                    self.masks.intersect(image, bounds, previous.as_deref())?;
                                let bounds = mask_clip_bounds(shape, *transform, mask.bounds());
                                clips.push(clip.intersect(bounds));
                                analytic_clips.push(None);
                                masks.push(Some(mask.clone()));
                                draws.push(mask_draw(&mut payloads, mask));
                            } else {
                                clips.push(Rect::ZERO);
                                analytic_clips.push(None);
                                masks.push(previous);
                            }
                        }
                    }
                    PaintCommand::PopLayer => {
                        if clips.len() == 1 {
                            return Err(unsupported(index, "unbalanced clip pop"));
                        }
                        clips.pop();
                        analytic_clips.pop();
                        let old = masks.pop().unwrap();
                        let restored = masks.last().unwrap();
                        let same = match (&old, restored) {
                            (None, None) => true,
                            (Some(a), Some(b)) => std::rc::Rc::ptr_eq(a, b),
                            _ => false,
                        };
                        if !same {
                            draws.push(match restored {
                                Some(mask) => mask_draw(&mut payloads, mask.clone()),
                                None => PreparedDraw::ResetMask,
                            });
                        }
                    }
                    PaintCommand::GlyphRun { .. } => {
                        if let Some((image, bounds)) = self
                            .glyphs
                            .borrow_mut()
                            .raster(command, clip)
                            .map_err(|error| match error {
                                Error::Unsupported { reason, .. } => unsupported(index, reason),
                                other => other,
                            })?
                        {
                            *ink_slot = Some(bounds);
                            let Some(image) = image else {
                                continue;
                            };
                            let q = quad(bounds, [0.; 4], Affine::IDENTITY, clip, index)?;
                            if crate::raster_atlas::RasterAtlas::accepts(&image)
                                && q.rect[0].fract() == 0.
                                && q.rect[1].fract() == 0.
                                && q.rect[2..] == [image.width as f32, image.height as f32]
                            {
                                positioned_glyphs.push(draws.len());
                            }
                            draws.push(image_draw(
                                &mut payloads,
                                crate::image::ImageQuad {
                                    grayscale,
                                    tint,
                                    quad: q,
                                    image,
                                    uv: [0., 0., 1., 1.],
                                    uv_transform: None,
                                    quality: peniko::ImageQuality::Low,
                                    extend: [peniko::Extend::Pad; 2],
                                    alpha: 1.,
                                },
                            ));
                        }
                    }
                    PaintCommand::InsetBoxShadow {
                        transform,
                        bounds,
                        hole,
                        brush,
                        radius,
                        std_dev,
                        corner_smoothing,
                    } => {
                        if !std_dev.is_finite()
                            || *std_dev < 0.
                            || !radius.is_finite()
                            || *radius < 0.
                            || ![hole.x0, hole.y0, hole.x1, hole.y1]
                                .iter()
                                .all(|v| v.is_finite())
                        {
                            return Err(unsupported(index, "invalid inset shadow geometry"));
                        }
                        let (scale, _) = uniform(*transform, index)?;
                        let mut q = quad(*bounds, [*radius; 4], *transform, clip, index)?;
                        q.shadow_sigma = (std_dev * scale) as f32;
                        q.shadow_smoothing = *corner_smoothing;
                        q.shadow_hole = Some([
                            ((hole.x0 - bounds.x0) * scale) as f32,
                            ((hole.y0 - bounds.y0) * scale) as f32,
                            (hole.width() * scale) as f32,
                            (hole.height() * scale) as f32,
                        ]);
                        q.colors = [brush.components; 2];
                        draws.push(PreparedDraw::Quad(payloads.quads.push(q)));
                    }
                    PaintCommand::BoxShadow {
                        transform,
                        rect,
                        brush,
                        radius,
                        std_dev,
                        corner_smoothing,
                        snap_to_pixels,
                        cast,
                    } => {
                        if !std_dev.is_finite()
                            || *std_dev < 0.
                            || !radius.is_finite()
                            || *radius < 0.
                        {
                            return Err(unsupported(index, "invalid shadow radius or sigma"));
                        }
                        let mut q = shadow_quad(
                            *rect,
                            *radius,
                            *std_dev,
                            *transform,
                            clip,
                            index,
                            *snap_to_pixels,
                        )?;
                        if let Some((face, face_radius)) = cast {
                            let (scale, _) = uniform(*transform, index)?;
                            let face = transform.transform_rect_bbox(*face);
                            q.geometry = QuadGeometry::OuterShadowCutout {
                                rect: [
                                    (face.x0 - f64::from(q.rect[0])) as f32,
                                    (face.y0 - f64::from(q.rect[1])) as f32,
                                    face.width() as f32,
                                    face.height() as f32,
                                ],
                                radius: (face_radius * scale) as f32,
                            };
                        }
                        q.shadow_smoothing = *corner_smoothing;
                        q.colors = [brush.components; 2];
                        draws.push(PreparedDraw::Quad(payloads.quads.push(q)));
                    }
                    PaintCommand::Shader { effect, transform } => {
                        let [w, h] = effect.logical_size();
                        let mut q = rectangular_quad(
                            Rect::new(0., 0., w as f64, h as f64),
                            *transform,
                            clip,
                            index,
                        )?;
                        q.clip = Some([
                            clip.x0 as f32,
                            clip.y0 as f32,
                            clip.width() as f32,
                            clip.height() as f32,
                        ]);
                        if effect.reads_backdrop() {
                            let sampling = BackdropSampling::new(effect);
                            backdrop_shaders.push(BackdropRead {
                                command: index,
                                id: effect.id(),
                                rect: q.rect,
                                sampling,
                                region: sampling.region(q.rect, size),
                            });
                        }
                        draws.push(PreparedDraw::Effect(stash(
                            &mut payloads.effects,
                            (effect.clone(), q),
                        )));
                    }
                    PaintCommand::Svg {
                        document,
                        transform,
                    } => {
                        let size = document.0.size();
                        let mut q = rectangular_quad(
                            Rect::new(0., 0., size.width() as f64, size.height() as f64),
                            *transform,
                            clip,
                            index,
                        )?;
                        // Match MyGO's SVG path: snap all destination edges to
                        // physical pixels, raster at that exact size, then draw
                        // 1:1. Rasterizing ceil(scale*size) and resampling it
                        // into a fractional destination visibly softens small
                        // icons at 125%/150% scale or half-pixel centering.
                        snap_quad_rect(&mut q);
                        if q.rect[2] <= 0. || q.rect[3] <= 0. {
                            continue;
                        }
                        let raster = crate::svg::SvgRasterSize::new(
                            q.rect[2] as u32,
                            q.rect[3] as u32,
                            rotation_ticks,
                        )?;
                        let [width, height] = raster.output.map(|v| v as f32);
                        q.rect[0] -= (width - q.rect[2]) * 0.5;
                        q.rect[1] -= (height - q.rect[3]) * 0.5;
                        q.rect[2] = width;
                        q.rect[3] = height;
                        if Rect::new(
                            q.rect[0].into(),
                            q.rect[1].into(),
                            f64::from(q.rect[0]) + f64::from(width),
                            f64::from(q.rect[1]) + f64::from(height),
                        )
                        // Allow a pixel of AA on both the clip and the quad.
                        .intersect(clip.inflate(2., 2.))
                        .is_zero_area()
                        {
                            *ink_slot = Some(Rect::ZERO);
                            continue;
                        }
                        let rotation = if spinning {
                            raster.rotation_texture(document, q.rect)
                        } else {
                            None
                        };
                        let (raster, uv_transform) = match rotation {
                            Some((texture, uv)) => (texture, Some(uv)),
                            None => (raster, None),
                        };
                        let image = self.svgs.raster(
                            document,
                            raster,
                            tint.is_some() && uv_transform.is_none(),
                        )?;
                        let draw = match image {
                            crate::path::RasterImage::Coverage(image) => {
                                let Some(crate::image::ImageTint::Color(color)) = tint else {
                                    unreachable!("an SVG coverage raster has a color tint");
                                };
                                PreparedDraw::CoveragePath(stash(
                                    &mut payloads.coverage_paths,
                                    crate::image::CoveragePath {
                                        quad: q,
                                        image,
                                        tint: crate::image::CoverageTint::Image(color),
                                        grayscale,
                                    },
                                ))
                            }
                            crate::path::RasterImage::Color(image) => image_draw(
                                &mut payloads,
                                crate::image::ImageQuad {
                                    grayscale,
                                    tint,
                                    uv_transform,
                                    quality: if uv_transform.is_some() {
                                        peniko::ImageQuality::Medium
                                    } else {
                                        peniko::ImageQuality::Low
                                    },
                                    ..crate::image::ImageQuad::new(q, image)
                                },
                            ),
                        };
                        draws.push(draw);
                    }
                    PaintCommand::Paragraph { request, transform }
                    | PaintCommand::MovingParagraph {
                        request, transform, ..
                    } => {
                        #[cfg(any(
                            all(target_arch = "wasm32", feature = "web"),
                            all(
                                any(
                                    target_os = "linux",
                                    target_os = "windows",
                                    target_os = "macos"
                                ),
                                feature = "system-text"
                            )
                        ))]
                        let text_offset = match command {
                            PaintCommand::MovingParagraph { offset, .. } => *offset,
                            _ => [0.; 2],
                        };
                        #[cfg(all(target_os = "linux", feature = "system-text"))]
                        {
                            let clip = [
                                clip.x0 as f32,
                                clip.y0 as f32,
                                clip.width() as f32,
                                clip.height() as f32,
                            ];
                            while previous_text.next_if(|text| text.index < index).is_some() {}
                            let retained = previous_text.next_if(|text| text.index == index);
                            let ([scale, sy], origin) = axis_scales(*transform, index)?;
                            // Scrolling changes placement, not shaping. Reuse the previous
                            // layout even when a long document exceeds the paragraph LRU.
                            let prepared = if let Some(text) = retained
                                && let Some(previous) = compatible_previous
                                && let Some(
                                    PaintCommand::Paragraph {
                                        request: old,
                                        transform: prior,
                                    }
                                    | PaintCommand::MovingParagraph {
                                        request: old,
                                        transform: prior,
                                        ..
                                    },
                                ) = previous.flattened.get(index)
                                && old == request
                                && prior.as_coeffs()[..4] == transform.as_coeffs()[..4]
                            {
                                // The new subpixel phase can change snapped ink bounds.
                                if text.origin == origin && text.text_offset == text_offset {
                                    *ink_slot = previous.ink_at(index);
                                }
                                PreparedText {
                                    origin,
                                    text_offset,
                                    clip,
                                    clip_radii: [0.; 4],
                                    clip_contour: None,
                                    ..text.clone()
                                }
                            } else {
                                let moving_density = request.raster_scale_hint.is_some();
                                let unhinted = request.raster_unhinted;
                                let (request, density) = paragraph_raster(request, scale, index)?;
                                let layout = self.paragraph_layout(request.clone(), density)?;
                                if moving_density {
                                    self.prefetch_motion_font(&request, density, &layout);
                                }
                                PreparedText {
                                    index,
                                    layout,
                                    origin,
                                    scale: scale / density,
                                    vertical_ratio: sy / scale,
                                    text_offset,
                                    unhinted,
                                    color: request.color.map(|c| c as f32 / 255.),
                                    clip,
                                    clip_radii: [0.; 4],
                                    clip_contour: None,
                                }
                            };
                            draws.push(PreparedDraw::Text(stash(&mut payloads.text, prepared)));
                        }
                        #[cfg(all(target_os = "windows", feature = "system-text"))]
                        {
                            let ([scale, sy], [x, y]) = axis_scales(*transform, index)?;
                            let unhinted = request.raster_unhinted;
                            let (request, density) = paragraph_raster(request, scale, index)?;
                            let ratio = scale / density;
                            let ry = sy / density;
                            let (base_x, phase) = if ratio == 1. && !unhinted {
                                let (base, phase) =
                                    crate::text_phase::horizontal(x, text_offset[0]);
                                (base, f64::from(phase) * 0.25)
                            } else {
                                (x, 0.)
                            };
                            let base_y = if ry == 1. && !unhinted {
                                crate::text_phase::vertical(y, text_offset[1])
                            } else {
                                y
                            };
                            let Some(images) = self.windows_paragraph_images(
                                request.clone(),
                                density,
                                phase,
                                unhinted,
                                |[left, top, right, bottom]| {
                                    // Allow for native coordinate precision,
                                    // grid fitting and pixel snapping.
                                    let margin = 2. * scale + 2.;
                                    let estimate = Rect::new(
                                        x + f64::from(left) * scale,
                                        y + f64::from(top) * sy,
                                        x + f64::from(right) * scale,
                                        y + f64::from(bottom) * sy,
                                    )
                                    .inflate(margin, margin);
                                    let visible = !estimate.intersect(clip).is_zero_area();
                                    if !visible {
                                        *ink_slot = Some(estimate);
                                    }
                                    visible
                                },
                            )?
                            else {
                                continue;
                            };
                            let mut bounds: Option<Rect> = None;
                            for (image, origin) in images.iter() {
                                let left = base_x + f64::from(origin[0]) * ratio;
                                let top = base_y + f64::from(origin[1]) * ry;
                                let rect = Rect::new(
                                    left,
                                    top,
                                    left + f64::from(image.width) * ratio,
                                    top + f64::from(image.height) * ry,
                                );
                                bounds = Some(bounds.map_or(rect, |b| b.union(rect)));
                                if rect.intersect(clip).is_zero_area() {
                                    continue;
                                }
                                let q = quad(rect, [0.; 4], Affine::IDENTITY, clip, index)?;
                                draws.push(image_draw(
                                    &mut payloads,
                                    crate::image::ImageQuad::new(q, image.clone()),
                                ));
                            }
                            *ink_slot = Some(bounds.unwrap_or(Rect::ZERO));
                        }
                        #[cfg(all(target_os = "macos", feature = "system-text"))]
                        {
                            let ([scale, sy], [x, y]) = axis_scales(*transform, index)?;
                            let (request, density) = paragraph_raster(request, scale, index)?;
                            let ratio = scale / density;
                            let ry = sy / density;
                            let (base_x, phase) = if ratio == 1. {
                                let (base, phase) =
                                    crate::text_phase::horizontal(x, text_offset[0]);
                                (base, f64::from(phase) * 0.25)
                            } else {
                                (x, 0.)
                            };
                            let base_y = if ry == 1. {
                                crate::text_phase::vertical(y, text_offset[1])
                            } else {
                                y
                            };
                            let paragraph = self.macos_paragraph_images(
                                request.clone(),
                                density,
                                phase,
                                [
                                    (clip.x0 - base_x) / ratio,
                                    (clip.y0 - base_y) / ry,
                                    (clip.x1 - base_x) / ratio,
                                    (clip.y1 - base_y) / ry,
                                ],
                            )?;
                            let bounds = paragraph.ink;
                            let clip = if let Some(height) = paragraph.clip_height {
                                Rect::new(
                                    clip.x0,
                                    clip.y0,
                                    clip.x1,
                                    clip.y1.min(base_y + height * ry).max(clip.y0),
                                )
                            } else {
                                clip
                            };
                            *ink_slot = Some(if bounds == [0.; 4] {
                                Rect::ZERO
                            } else {
                                Rect::new(
                                    base_x + phase + bounds[0] * scale,
                                    base_y + bounds[1] * sy,
                                    base_x + phase + bounds[2] * scale,
                                    base_y + bounds[3] * sy,
                                )
                                .inflate(3., 3.)
                            });
                            for (image, origin) in paragraph.images.iter() {
                                let rect = Rect::new(
                                    base_x + f64::from(origin[0]) * ratio,
                                    base_y + f64::from(origin[1]) * ry,
                                    base_x
                                        + (f64::from(origin[0]) + f64::from(image.width)) * ratio,
                                    base_y + (f64::from(origin[1]) + f64::from(image.height)) * ry,
                                );
                                let q = quad(rect, [0.; 4], Affine::IDENTITY, clip, index)?;
                                draws.push(image_draw(
                                    &mut payloads,
                                    crate::image::ImageQuad::new(q, image.clone()),
                                ));
                            }
                        }
                        #[cfg(all(target_arch = "wasm32", feature = "web"))]
                        {
                            let ([scale, sy], [x, y]) = axis_scales(*transform, index)?;
                            let (request, density) = paragraph_raster(request, scale, index)?;
                            let ratio = scale / density;
                            let ry = sy / density;
                            let (base_x, phase) = if ratio == 1. {
                                crate::text_phase::horizontal(x, text_offset[0])
                            } else {
                                (x, 0)
                            };
                            let base_y = if ry == 1. {
                                crate::text_phase::vertical(y, text_offset[1])
                            } else {
                                y
                            };
                            if let Some((image, offset)) =
                                self.web_paragraph_image(request.clone(), density, phase)?
                            {
                                let rect = Rect::new(
                                    base_x + offset[0] * ratio,
                                    base_y + offset[1] * ry,
                                    base_x + (offset[0] + f64::from(image.width)) * ratio,
                                    base_y + (offset[1] + f64::from(image.height)) * ry,
                                );
                                let q = quad(rect, [0.; 4], Affine::IDENTITY, clip, index)?;
                                draws.push(image_draw(
                                    &mut payloads,
                                    crate::image::ImageQuad::new(q, image),
                                ));
                            }
                        }
                        #[cfg(not(any(
                            all(target_arch = "wasm32", feature = "web"),
                            all(
                                any(
                                    target_os = "linux",
                                    target_os = "windows",
                                    target_os = "macos"
                                ),
                                feature = "system-text"
                            )
                        )))]
                        {
                            let _ = (request, transform);
                            return Err(unsupported(
                                index,
                                "system paragraph provider unavailable",
                            ));
                        }
                    }
                    _ => {
                        return Err(unsupported(
                            index,
                            format!(
                                "{} command",
                                match command {
                                    PaintCommand::Fragment { .. } => "unflattened fragment",
                                    PaintCommand::ExternalSurface { .. } => "external surface",
                                    _ => "unknown",
                                }
                            ),
                        ));
                    }
                }
            }
            if let Some(analytic) = *analytic_clips.last().unwrap() {
                for draw in &draws[first_draw..] {
                    draw.set_clip_contour(&mut payloads, analytic);
                }
            }
            // Bounds come from the native geometry actually submitted, not a
            // second paragraph engine with potentially different metrics.
            if ink_slot.is_none()
                && let Some(draw) = draws.get(first_draw)
            {
                *ink_slot = Some(draw.ink_bounds(&payloads));
            }
            if reused_root_fills == 0
                && replay_runs.is_empty()
                && index == root_fills
                && draws.len() == index + 1
                && matches!(draws[index], PreparedDraw::Quad(quad) if quad == index)
                && matches!(command, PaintCommand::Fill { .. })
            {
                root_fills += 1;
            }
        }
        drop(commands);
        if clips.len() != 1 || analytic_clips.len() != 1 {
            return Err(unsupported(scene.len(), "unclosed clip scopes"));
        }
        let texture_limit = self.layer_texture_limit();
        self.paths
            .atlas
            .pack(&mut payloads.images, &transformed_paths, texture_limit);
        crate::raster_atlas::pack(&mut payloads.images, &mut pending_paths, texture_limit);
        if positioned_glyphs.len() >= 8 {
            for slot in positioned_glyphs {
                if let PreparedDraw::Image(image) = draws[slot] {
                    draws[slot] = PreparedDraw::PositionedGlyph(image);
                }
            }
        }
        if reused_root_fills == 0 && root_fills >= QUAD_BLOCK_LEN {
            payloads.quads.keep_leading(root_fills);
            // The first draws are one quad per command and their ink is
            // derivable from those quads. Keep only explicit tail entries.
            draws = draws.split_off(root_fills);
            ink = ink.split_off(root_fills);
        }
        let backdrop_bounds = backdrop_shaders
            .iter()
            .map(|read| {
                let reach = f64::from(read.sampling.reach);
                device_rect(read.rect).inflate(reach, reach)
            })
            .chain(
                payloads
                    .layers
                    .iter()
                    .filter_map(|layer| layer.scene.backdrop_bounds()),
            )
            .reduce(|a, b| a.union(b));
        let has_effects = !payloads.effects.is_empty()
            || payloads.layers.iter().any(|layer| layer.scene.has_effects);
        // Standalone shaders only see their retained uniforms, including
        // time. Only backdrop reads and external surfaces can change without
        // a new prepared scene and invalidate the submitted layer pixels.
        let reusable_raster = backdrop_bounds.is_none()
            && payloads.external_images.is_empty()
            && payloads
                .layers
                .iter()
                .all(|layer| layer.scene.reusable_raster());
        let has_image_sources = has_child_image_sources
            || !payloads.images.is_empty()
            || !payloads.coverage_paths.is_empty()
            || !payloads.masks.is_empty();
        let prepared = std::rc::Rc::new(PreparedScene {
            key,
            isolated_snapshot,
            draws,
            damage_blocks: OnceCell::new(),
            damage_visited: std::cell::Cell::new(false),
            image_sources: OnceCell::new(),
            image_sources_visited: std::cell::Cell::new(false),
            image_source_snapshot: OnceCell::new(),
            has_image_sources,
            payloads,
            layer_indices,
            has_effects,
            reusable_raster,
            content_bounds: OnceCell::new(),
            replay_runs,
            gpu_path_gradients,
            source,
            flattened,
            reused_fills,
            ink,
            backdrop_groups,
            backdrop_shaders,
            has_external_surface: OnceCell::new(),
            backdrop_bounds,
            backdrop_size: size,
            #[cfg(all(target_os = "linux", feature = "system-text"))]
            paragraph_generation: self.paragraph_generation(),
        });
        let storage = prepared.storage_stats();
        tracing::trace!(target:"plico::perf",draws=storage.draws,order_bytes=storage.order_bytes,payload_bytes=storage.payload_bytes,ink_bytes=storage.ink_bytes,reused_root_fills,"wgpu prepared scene storage");
        self.scene_preparations += 1;
        self.prepared_cache.stage(&prepared);
        Ok(prepared)
    }
}

fn padded_layer_bounds(bounds: Rect, limit: u32) -> Rect {
    let extent = |size: f64| {
        if size > f64::from(limit) {
            return size;
        }
        let size = size as u32;
        let step = if size < 64 { 8 } else { 16 };
        f64::from((size.div_ceil(step) * step).min(limit))
    };
    Rect::new(
        bounds.x0,
        bounds.y0,
        bounds.x0 + extent(bounds.width()),
        bounds.y0 + extent(bounds.height()),
    )
}

impl Renderer {
    /// Successful shared-scene preparations and immutable-snapshot cache hits.
    pub fn scene_prepare_stats(&self) -> (u64, u64) {
        (self.scene_preparations, self.scene_cache_hits)
    }
}

/// Validated immutable scene data; creating it does not advance damage history.
pub(crate) struct PreparedFrame {
    prepared: std::rc::Rc<PreparedScene>,
    size: [u32; 2],
    background: [f32; 4],
}

#[derive(Clone)]
pub(crate) struct SceneFramePlan {
    prepared: std::rc::Rc<PreparedScene>,
    size: [u32; 2],
    background: [f32; 4],
    regions: Option<Vec<[u32; 4]>>,
}
impl SceneFramePlan {
    const VIEWPORT_REDRAW_CUTOFF: f64 = 0.8;

    #[cfg(all(target_os = "linux", feature = "window"))]
    pub(crate) fn supports_preserved_target(&self) -> bool {
        self.prepared.reusable_raster()
    }
    #[cfg(feature = "surface")]
    pub(crate) fn can_draw_direct(&self, previous: Option<&Self>) -> bool {
        // Never read a swapchain image as a backdrop. Require a self-contained
        // snapshot so a later readback can reproduce the submitted pixels.
        if !self.prepared.reusable_raster() {
            return false;
        }
        let Some(regions) = &self.regions else {
            return true;
        };
        // Large scrolling viewports cost less to redraw directly and
        // restore the static strips than to copy a whole retained frame.
        // After a direct frame the retained pixels are stale inside its
        // damage, so only reuse the same viewport. Full direct frames
        // leave no valid strips. Other changes repair the target before reuse.
        let [[_, _, w, h]] = regions.as_slice() else {
            return false;
        };
        u64::from(*w) * u64::from(*h) * 2 >= u64::from(self.size[0]) * u64::from(self.size[1])
            && previous.is_none_or(|p| p.size == self.size && p.regions == self.regions)
    }

    /// Direct presentation left the retained target stale only in the last
    /// viewport. Repeated partial direct draws all used that same viewport.
    #[cfg(feature = "surface")]
    pub(crate) fn repair_after_direct(&mut self, previous: &Self) {
        let Some(current) = &self.regions else { return };
        let Some(stale) = previous
            .regions
            .as_deref()
            .filter(|_| self.size == previous.size && self.prepared.reusable_raster())
        else {
            self.require_full_redraw();
            return;
        };
        let repair =
            plico_renderer::damage::DamageRects::merge_scissors(self.size, &[stale, current]);
        self.regions = self.repair_scissors(repair);
    }

    fn repair_scissors(
        &self,
        repair: plico_renderer::damage::DamageRects,
    ) -> Option<Vec<[u32; 4]>> {
        if repair.coverage(self.size[0], self.size[1]) >= Self::VIEWPORT_REDRAW_CUTOFF {
            None
        } else {
            repair.scissors()
        }
    }

    #[cfg(feature = "surface")]
    pub(crate) fn require_full_redraw(&mut self) {
        self.regions = None;
    }

    #[cfg(feature = "surface")]
    pub(crate) fn read_pixels(&self, renderer: &mut Renderer) -> Result<Vec<u8>> {
        let encoder = renderer.encode_scene_target(self, None)?;
        renderer.read_frame(encoder, self.size)
    }

    pub(crate) fn unchanged(&self) -> bool {
        self.regions.as_ref().is_some_and(|r| r.is_empty())
    }
}

impl Renderer {
    #[tracing::instrument(
        level = "debug",
        target = "plico::perf",
        name = "wgpu.damage",
        skip_all
    )]
    fn scene_regions(
        &mut self,
        prepared: &PreparedScene,
        size: [u32; 2],
        background: [f32; 4],
        damage: bool,
    ) -> Option<Vec<[u32; 4]>> {
        let started = tracing::enabled!(target: "plico::perf::damage", tracing::Level::TRACE)
            .then(std::time::Instant::now);
        if !damage || self.scene_background != Some(background) {
            self.scene_damage.invalidate();
        }
        self.scene_background = Some(background);
        self.scene_damage.set_multi_rect_damage(true);
        let reads = &mut self.backdrop_read_keys;
        reads.clear();
        let pool = &mut self.backdrop_pool;
        let gaussian = &mut self.backdrop_gaussian;
        let use_fixed_gaussian = !self.force_generic_backdrop;
        let region =
            prepared.update_damage_with_retained_backdrops(&mut self.scene_damage, size, |clean| {
                if !prepared.backdrop_shaders.is_empty() && !prepared.has_external_surface() {
                    for read in &prepared.backdrop_shaders {
                        let capture_region = if size == prepared.backdrop_size {
                            read.region
                        } else {
                            read.sampling.region(read.rect, size)
                        };
                        let unchanged_region = clean
                            .binary_search(&read.command)
                            .is_ok()
                            .then_some(capture_region);
                        // A scene fragment can be appended twice with the same ID.
                        // Only an unambiguous reader can use its command index as a key.
                        reads
                            .entry(read.id)
                            .and_modify(|key| *key = None)
                            .or_insert(Some(crate::backdrop_gaussian::ReadKey {
                                command: read.command,
                                rect: read.rect,
                                sampling: read.sampling,
                                capture_region,
                                size,
                                unchanged_region,
                            }));
                    }
                }
                let mut retained = Vec::new();
                pool.prepare_frame(reads, &mut retained);
                if let Some(gaussian) = gaussian {
                    gaussian.prepare_frame(reads, use_fixed_gaussian.then_some(&mut retained));
                }
                retained.sort_unstable();
                retained
            });
        // Keep MyGO's half-frame cutoff for multiple scissors. With one
        // contiguous viewport on Linux integrated Vulkan, clipping out a
        // stationary sidebar still pays off at three quarters of the frame.
        let damage = self.scene_damage.damage_rects();
        let coverage = damage.coverage(size[0], size[1]);
        let cutoff = if cfg!(target_os = "linux")
            && damage.rects().len() == 1
            && self.adapter_info().backend == wgpu::Backend::Vulkan
            && self.adapter_info().device_type == wgpu::DeviceType::IntegratedGpu
        {
            SceneFramePlan::VIEWPORT_REDRAW_CUTOFF
        } else {
            0.5
        };
        let full_redraw =
            matches!(region, plico_renderer::DamageRegion::Full) || coverage >= cutoff;
        if let Some(started) = started {
            tracing::trace!(
                target: "plico::perf::damage",
                damage_ms = started.elapsed().as_secs_f64() * 1e3,
                damage_coverage = coverage,
                damage_rect_count = self.scene_damage.damage_rects().rects().len(),
                full_redraw,
                "wgpu scene damage"
            );
        }
        if full_redraw {
            return None;
        }
        damage.scissors()
    }

    /// GPU-only scene replay into a window view. Returns false when identical
    /// retained pixels allow skipping both rendering and presentation.
    pub fn render_scene_to_view(
        &mut self,
        scene: &Scene,
        size: [u32; 2],
        background: [f32; 4],
        damage: bool,
        destination: &wgpu::TextureView,
        format: wgpu::TextureFormat,
    ) -> Result<bool> {
        let plan = self.plan_scene_frame(scene, size, background, damage)?;
        if plan.unchanged() {
            return Ok(false);
        }
        self.submit_scene_plan(plan, destination, format)
            .map(|()| true)
    }

    /// Planning advances damage history. A window that fails acquisition must
    /// invalidate it; do not acquire/drop a swapchain image just to skip a frame.
    pub(crate) fn plan_scene_frame(
        &mut self,
        scene: &Scene,
        size: [u32; 2],
        background: [f32; 4],
        damage: bool,
    ) -> Result<SceneFramePlan> {
        let frame = self.prepare_scene_frame(scene, size, background)?;
        Ok(self.plan_prepared_frame(frame, damage))
    }
    /// Validate/prepare before deciding whether a surface is available. Dropping
    /// this value is harmless to the retained target and its damage baseline.
    pub(crate) fn prepare_scene_frame(
        &mut self,
        scene: &Scene,
        size: [u32; 2],
        background: [f32; 4],
    ) -> Result<PreparedFrame> {
        self.validate_frame(0, size, background, 0.)?;
        let prepared = self.prepare_scene(scene, size)?;
        Ok(PreparedFrame {
            prepared,
            size,
            background,
        })
    }
    /// Recognize a retained frame before waiting for a scarce drawable. This
    /// probe never advances history for a changed frame that may be abandoned.
    #[cfg(any(feature = "surface", test))]
    pub(crate) fn prepared_frame_unchanged(&self, frame: &PreparedFrame, damage: bool) -> bool {
        damage
            && self.scene_background == Some(frame.background)
            && self.scene_damage.matches_prepared_commands(
                &frame.prepared.flattened,
                frame.size[0],
                frame.size[1],
            )
    }
    /// A window with no pending encoder can keep the submitted target when
    /// the exact prepared scene still matches its damage history.
    #[cfg(any(feature = "surface", test))]
    pub(crate) fn skip_unchanged_prepared_frame(
        &mut self,
        frame: &PreparedFrame,
        damage: bool,
    ) -> bool {
        if !damage || self.scene_background != Some(frame.background) {
            return false;
        }
        let started = tracing::enabled!(target: "plico::perf::damage", tracing::Level::TRACE)
            .then(std::time::Instant::now);
        if !self
            .scene_damage
            .retain_unchanged_prepared(&frame.prepared.flattened, frame.size)
        {
            return false;
        }
        if let Some(started) = started {
            tracing::trace!(
                target: "plico::perf::damage",
                damage_ms = started.elapsed().as_secs_f64() * 1e3,
                damage_coverage = 0.,
                damage_rect_count = 0,
                full_redraw = false,
                "wgpu scene damage"
            );
        }
        true
    }

    /// Advance history only for a frame the caller is ready to encode. A later
    /// encoding/acquisition/submission failure must still invalidate history.
    pub(crate) fn plan_prepared_frame(
        &mut self,
        frame: PreparedFrame,
        damage: bool,
    ) -> SceneFramePlan {
        let PreparedFrame {
            prepared,
            size,
            background,
        } = frame;
        let regions = self.scene_regions(&prepared, size, background, damage);
        SceneFramePlan {
            prepared,
            size,
            background,
            regions,
        }
    }
    /// Encode before acquiring a scarce swapchain drawable. The encoder keeps
    /// its GPU resources alive; callers invalidate damage if acquisition fails.
    pub(crate) fn encode_scene_plan(
        &mut self,
        plan: SceneFramePlan,
    ) -> Result<wgpu::CommandEncoder> {
        self.encode_scene_target(&plan, None)
    }

    pub(crate) fn encode_scene_target(
        &mut self,
        plan: &SceneFramePlan,
        drawable: Option<crate::renderer::Drawable<'_>>,
    ) -> Result<wgpu::CommandEncoder> {
        let result = self.encode_prepared_regions(
            DrawSource::Prepared(&plan.prepared),
            plan.size,
            plan.background,
            0.,
            plan.regions.as_deref(),
            drawable,
        );
        if result.is_err() {
            self.invalidate_scene_damage();
        }
        result
    }
    pub(crate) fn submit_scene_plan(
        &mut self,
        plan: SceneFramePlan,
        destination: &wgpu::TextureView,
        format: wgpu::TextureFormat,
    ) -> Result<()> {
        let result = self
            .encode_scene_plan(plan)
            .and_then(|encoder| self.submit_to_view(encoder, destination, format));
        if result.is_err() {
            self.invalidate_scene_damage();
        }
        result
    }
    /// Forget retained presentation after target loss, external replacement or resource changes.
    pub fn invalidate_scene_damage(&mut self) {
        self.scene_damage.invalidate();
    }
    pub fn scene_damage_coverage(&self, size: [u32; 2]) -> f64 {
        self.scene_damage.damage_rects().coverage(size[0], size[1])
    }

    /// Offscreen full/partial scene replay. Damage is relative to this renderer's
    /// retained color target, never to a swapchain image with unknown contents.
    pub fn render_scene(
        &mut self,
        scene: &Scene,
        size: [u32; 2],
        background: [f32; 4],
        damage: bool,
    ) -> Result<Vec<u8>> {
        let plan = self.plan_scene_frame(scene, size, background, damage)?;
        let result = self
            .encode_scene_plan(plan)
            .and_then(|encoder| self.read_frame(encoder, size));
        if result.is_err() {
            self.invalidate_scene_damage();
        }
        result
    }
}

#[cfg(test)]
mod storage_profile {
    use super::*;

    #[cfg(feature = "surface")]
    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn direct_viewport_repair_updates_retained_pixels_after_scroll() {
        use peniko::{Color, Fill};
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let size = [200, 100];
        let background = [0.2, 0.3, 0.4, 0.7];
        let scene = |color, x: f64| {
            let mut scene = Scene::new();
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                color,
                None,
                &Rect::new(40., 0., 160., 100.),
            );
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                Color::from_rgba8(0, 255, 0, 128),
                None,
                &Rect::new(x, 10., x + 6., 20.),
            );
            scene
        };
        for x in [4., 36., 90.] {
            let initial = scene(Color::BLACK, x);
            renderer
                .render_scene(&initial, size, background, false)
                .unwrap();
            // Skip updating the retained target, as when scrolling directly to the surface.
            let direct = renderer
                .plan_scene_frame(&scene(Color::WHITE, x), size, background, true)
                .unwrap();
            let updated = scene(Color::WHITE, x + 3.);
            let mut next = renderer
                .plan_scene_frame(&updated, size, background, true)
                .unwrap();
            // The full-redraw cutoff is adapter-dependent. Model the
            // directly rendered viewport on all adapters.
            let mut viewport = direct;
            viewport.regions = Some(vec![[40, 0, 120, 100]]);
            assert!(viewport.can_draw_direct(None));
            next.repair_after_direct(&viewport);
            let regions = next.regions.as_ref().unwrap();
            assert_eq!(regions.len(), if x == 4. { 2 } else { 1 });
            let actual = next.read_pixels(&mut renderer).unwrap();
            let full = renderer
                .render_scene(&updated, size, background, false)
                .unwrap();
            assert!(actual == full, "x={x}");
        }
    }

    #[cfg(feature = "surface")]
    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn direct_viewport_requires_valid_static_pixels() {
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let frame = renderer
            .prepare_scene_frame(&Scene::new(), [200, 100], [0.; 4])
            .unwrap();
        let full = renderer.plan_prepared_frame(frame, true);
        let mut viewport = full.clone();
        viewport.regions = Some(vec![[20, 10, 160, 80]]);
        assert!(viewport.can_draw_direct(None));
        assert!(viewport.can_draw_direct(Some(&viewport)));
        assert!(!viewport.can_draw_direct(Some(&full)));
        assert!(full.can_draw_direct(Some(&viewport)));

        let mut changed = viewport.clone();
        changed.size = [201, 100];
        assert!(!viewport.can_draw_direct(Some(&changed)));
        for stale in [&changed, &full] {
            let mut repair = viewport.clone();
            repair.repair_after_direct(stale);
            assert!(repair.regions.is_none());
        }
        changed.size = viewport.size;
        changed.regions = Some(vec![[19, 10, 160, 80]]);
        assert!(!viewport.can_draw_direct(Some(&changed)));
        for damage in [
            vec![],
            vec![[0, 0, 40, 20]],
            vec![[0, 0, 150, 80], [155, 10, 20, 20]],
        ] {
            changed.regions = Some(damage);
            assert!(!changed.can_draw_direct(None));
        }
    }

    #[test]
    fn external_rect_accepts_independent_positive_pixel_scales() {
        let transform =
            Affine::translate((12.5, 7.25)) * Affine::scale_non_uniform(0.999_75, 1.000_5);
        let q = rectangular_quad(
            Rect::new(0., 0., 800., 600.),
            transform,
            Rect::new(0., 0., 1000., 800.),
            8,
        )
        .unwrap();

        assert_eq!(q.rect, [12.5, 7.25, 799.8, 600.3]);
        assert_eq!(q.radii, [0.; 4]);
    }

    #[test]
    fn external_rect_rejects_rotation_flip_and_nonfinite_values() {
        let rect = Rect::new(0., 0., 10., 10.);
        let clip = Rect::new(0., 0., 100., 100.);
        assert!(rectangular_quad(rect, Affine::rotate(0.1), clip, 0).is_err());
        assert!(rectangular_quad(rect, Affine::scale_non_uniform(-1., 1.), clip, 0).is_err());
        assert!(
            rectangular_quad(rect, Affine::new([1., 0., 0., 1., f64::NAN, 0.]), clip, 0).is_err()
        );
    }

    #[test]
    fn physical_box_edges_snap_without_changing_the_opposite_edge_independently() {
        let mut q = Quad::new([0.625, 1.25, 22.5, 22.5], [0.; 4]);
        snap_quad_rect(&mut q);
        assert_eq!(q.rect, [1., 1., 22., 23.]);
    }

    #[test]
    fn analytical_chrome_snaps_each_edge_at_fractional_dpi() {
        let rect = Rect::new(0.25, 0.4, 18.25, 10.4);
        let clip = Rect::new(0., 0., 100., 100.);
        let mut at_125 = quad(rect, [5.; 4], Affine::scale(1.25), clip, 0).unwrap();
        snap_quad_rect(&mut at_125);
        assert_eq!(at_125.rect, [0., 1., 23., 12.]);

        let mut at_150 = quad(rect, [5.; 4], Affine::scale(1.5), clip, 0).unwrap();
        snap_quad_rect(&mut at_150);
        assert_eq!(at_150.rect, [0., 1., 27., 15.]);
    }

    #[test]
    fn shadow_snaps_the_cast_before_adding_its_blur_margin() {
        let q = shadow_quad(
            Rect::new(0.25, 0.25, 16.25, 16.25),
            8.,
            1.5,
            Affine::scale(1.25),
            Rect::new(-100., -100., 100., 100.),
            0,
            true,
        )
        .unwrap();
        assert_eq!(q.shadow_sigma, 1.875);
        assert_eq!(q.rect, [-7.5, -7.5, 35., 35.]);
    }

    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn retained_backdrop_plan_skips_unchanged_frames() {
        use plico_renderer::{ShaderEffectId, ShaderEffectSource, TextContext};
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let size = [512, 384];
        let mut scene = Scene::new();
        for i in 0..256 {
            let x = f64::from(i % 32);
            let y = f64::from(i / 32);
            scene.fill(
                peniko::Fill::NonZero,
                Affine::IDENTITY,
                peniko::Color::WHITE,
                None,
                &Rect::new(x, y, x + 1., y + 1.),
            );
        }
        let source = ShaderEffectSource::with_backdrop(
            "fn plico_effect(uv: vec2f) -> vec4f { return plico_backdrop_at(uv); }",
            true,
        )
        .unwrap();
        let mut text = TextContext::new();
        let mut paint = plico_renderer::widget::PaintContext::new(40., 40., 1., &mut text);
        paint.draw_shader_effect(ShaderEffectId::new(), source, 0., [].into());
        scene.append_scene(paint.finish(), Affine::translate((384., 280.)));
        let prepared = renderer.prepare_scene(&scene, size).unwrap();
        assert_eq!(prepared.flattened.len(), 257);
        assert!(
            renderer
                .scene_regions(&prepared, size, [1.; 4], true)
                .is_none()
        );
        assert!(
            renderer
                .scene_regions(&prepared, size, [1.; 4], true)
                .unwrap()
                .is_empty()
        );
        let frame = PreparedFrame {
            prepared,
            size,
            background: [1.; 4],
        };
        assert!(renderer.prepared_frame_unchanged(&frame, true));
        assert!(renderer.skip_unchanged_prepared_frame(&frame, true));
        assert!(renderer.plan_prepared_frame(frame, true).unchanged());
        assert_eq!(renderer.scene_damage_coverage(size), 0.);
    }

    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn static_root_quads_share_storage_across_changed_frames() {
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let mut base = Scene::new();
        for index in 0..80 {
            let x = f64::from(index);
            base.fill(
                peniko::Fill::NonZero,
                Affine::IDENTITY,
                peniko::Color::WHITE,
                None,
                &Rect::new(x, 0., x + 1., 1.),
            );
        }
        let frame = |offset| {
            let mut scene = base.clone();
            scene.fill(
                peniko::Fill::NonZero,
                Affine::translate((offset, 0.)),
                peniko::Color::BLACK,
                None,
                &Rect::new(8., 8., 16., 16.),
            );
            scene
        };
        let first = renderer.prepare_scene(&frame(0.), [96, 32]).unwrap();
        let next = renderer.prepare_scene(&frame(4.), [96, 32]).unwrap();
        let (old_storage, _) = first.payloads.quads.leading.as_ref().unwrap();
        let (new_storage, retained) = next.payloads.quads.leading.as_ref().unwrap();
        assert_eq!(*retained, 80);
        assert!(std::rc::Rc::ptr_eq(old_storage, new_storage));
        assert_ne!(first.payloads.quads[80].rect, next.payloads.quads[80].rect);
    }

    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn retained_fill_runs_preserve_order_masks_and_moving_damage() {
        let size = [96, 64];
        let bg = [0., 0., 0., 1.];
        let tile_run = |left: f64, color, clipped| {
            let mut run = Scene::new();
            if clipped {
                run.push_clip_layer(
                    Affine::IDENTITY,
                    &Rect::new(left + 0.25, 5.5, left + 48.75, 47.5).to_rounded_rect(7.),
                );
            }
            for index in 0..320 {
                let x = left + f64::from(index % 20) * 2.4;
                let y = f64::from(index / 20) * 6.;
                run.fill(
                    peniko::Fill::NonZero,
                    Affine::IDENTITY,
                    color,
                    None,
                    &Rect::new(x, y, x + 3., y + 7.),
                );
            }
            if clipped {
                run.pop_layer();
            }
            run
        };
        for (clipped, with_prefix) in [(false, false), (true, false), (true, true)] {
            let mut renderer = pollster::block_on(Renderer::new()).unwrap();
            let mut reference = pollster::block_on(Renderer::new()).unwrap();
            let back = tile_run(1., peniko::Color::from_rgba8(79, 118, 92, 150), clipped);
            let front = tile_run(41., peniko::Color::from_rgba8(96, 107, 153, 146), clipped);
            let frame = |x| {
                let mut scene = Scene::new();
                if with_prefix {
                    for i in 0..80 {
                        let x = f64::from(i);
                        scene.fill(
                            peniko::Fill::NonZero,
                            Affine::IDENTITY,
                            peniko::Color::from_rgba8(35, 68, 91, 180),
                            None,
                            &Rect::new(x, 14., x + 1., 24.),
                        );
                    }
                }
                scene.append_cached_scene(back.clone(), Affine::IDENTITY);
                scene.fill(
                    peniko::Fill::NonZero,
                    Affine::translate((x, 0.)),
                    peniko::Color::from_rgba8(214, 68, 51, 190),
                    None,
                    &Rect::new(0., 8., 14., 25.),
                );
                scene.append_cached_scene(front.clone(), Affine::IDENTITY);
                scene
            };
            let cold = renderer.prepare_scene(&frame(6.), size).unwrap();
            assert_eq!(cold.replay_runs.len(), if clipped { 2 } else { 0 });
            let first = renderer.prepare_scene(&frame(33.), size).unwrap();
            let next = renderer.prepare_scene(&frame(76.), size).unwrap();
            assert_eq!(first.replay_runs.len(), 2);
            assert_eq!(next.replay_runs.len(), 2);
            assert_eq!(
                next.payloads.quads.leading_len(),
                if with_prefix { 80 } else { 0 }
            );
            for (previous, current) in first.replay_runs.iter().zip(&next.replay_runs) {
                assert!(std::rc::Rc::ptr_eq(&previous.scene, &current.scene));
            }
            let second_run = next.replay_runs[1].start;
            let expected = next.draw_at(second_run);
            let mut stream = next.draw_iter();
            let first_after_skip = stream.nth(second_run).unwrap();
            let same_draw = |actual| match (expected, actual) {
                (Draw::Quad(a), Draw::Quad(b)) => std::ptr::eq(a, b),
                (Draw::SetCoverage(a), Draw::SetCoverage(b)) => std::ptr::eq(a, b),
                _ => false,
            };
            assert!(same_draw(first_after_skip));
            assert!(same_draw(next.draw_iter().clone().nth(second_run).unwrap()));
            assert_eq!(stream.len(), next.draw_count() - second_run - 1);
            let regions = [[8, 10, 10, 15], [45, 26, 9, 17]];
            let scan: Vec<_> = next
                .draw_iter()
                .filter(|draw| crate::renderer::draw_intersects(draw, &regions))
                .collect();
            for _ in 0..3 {
                let mut indexed = Vec::new();
                DrawSource::Prepared(&next).select_damage(&regions, &mut indexed);
                assert_eq!(indexed.len(), scan.len());
                assert!(indexed.into_iter().zip(&scan).all(|(actual, expected)| {
                    match (actual, *expected) {
                        (Draw::Quad(a), Draw::Quad(b)) => std::ptr::eq(a, b),
                        (Draw::SetCoverage(a), Draw::SetCoverage(b)) => std::ptr::eq(a, b),
                        (Draw::ResetMask, Draw::ResetMask) => true,
                        _ => false,
                    }
                }));
            }
            if clipped {
                assert!(
                    next.replay_runs
                        .iter()
                        .all(|run| run.scene.damage_blocks.get().is_some())
                );
            }
            for x in [6., 33., 76.] {
                let scene = frame(x);
                let actual = renderer.render_scene(&scene, size, bg, true).unwrap();
                let expected = reference
                    .render_scene(&scene.flattened(), size, bg, false)
                    .unwrap();
                assert_eq!(actual, expected);
            }
        }
    }
}

#[cfg(test)]
#[path = "scroll_damage_tests.rs"]
pub(crate) mod scroll_damage_tests;
