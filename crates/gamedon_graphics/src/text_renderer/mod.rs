//! The text rendering system.

use wgpu::util::DeviceExt as _;
use zerocopy::IntoBytes as _;

use crate::{texture::TextureHandle, vertex::Vertex};
use std::{collections::HashMap, sync::Arc};

/// The size of the font atlas in pixels.
// TODO: Replace this with a more sophisticated algorithm to determine suitable atlas sizes,
// or use font atlas pages.
const ATLAS_SIZE: u32 = 256;
const ATLAS_SIZE_F32: f32 = 256.0;

const BOLD_PIXELS: &[u8] = include_bytes!("../fonts/boldpixels.ttf");
const BOLD_PIXELS_ATTRS: cosmic_text::Attrs<'static> = cosmic_text::Attrs::new()
    .family(cosmic_text::Family::Name("BoldPixels"))
    .weight(cosmic_text::Weight::BOLD);

#[derive(Default)]
struct AtlasPacker {
    next_x: u32,
    next_y: u32,
    row_height: u32,
}

impl AtlasPacker {
    fn allocate(&mut self, width: u32, height: u32) -> Option<(u32, u32)> {
        if width > ATLAS_SIZE || height > ATLAS_SIZE {
            return None;
        }

        // Try the next row if the glyph won't fit on this one.
        let (x, y) = if self.next_x + width > ATLAS_SIZE {
            (0, self.next_y + self.row_height + 1)
        } else {
            (self.next_x, self.next_y)
        };

        if y + height > ATLAS_SIZE {
            return None;
        }

        if y != self.next_y {
            self.row_height = 0;
        }
        self.next_x = x + width + 1;
        self.next_y = y;
        self.row_height = self.row_height.max(height);

        Some((x, y))
    }
}

/// A glyph in the font atlas.
#[derive(Clone, Copy)]
struct AtlasGlyph {
    /// The glyph's x coordinate (top left).
    x: u32,
    /// The glyph's y coordinate (top left).
    y: u32,
    /// The glyph's width.
    width: u32,
    /// The glyph's height.
    height: u32,
    /// The horizontal offset with respect to the glyph's origin.
    left: i32,
    /// The vertical offset with respect to the glyph's origin.
    top: i32,
}

pub(crate) struct TextRenderer {
    atlas: TextureHandle,
    pub(crate) bind_group: wgpu::BindGroup,
    glyph_cache: HashMap<cosmic_text::CacheKey, AtlasGlyph>,
    font_system: cosmic_text::FontSystem,
    swash_cache: cosmic_text::SwashCache,
    text_buffer: cosmic_text::Buffer,
    vertex_buffer: Option<wgpu::Buffer>,
    vertex_count: u32,
    pipeline: wgpu::RenderPipeline,
    packer: AtlasPacker,
}

impl TextRenderer {
    pub(crate) fn new(
        device: &wgpu::Device,
        texture_bind_group_layout: &wgpu::BindGroupLayout,
        shader: &wgpu::ShaderModule,
        render_pipeline_layout: &wgpu::PipelineLayout,
        config: &wgpu::SurfaceConfiguration,
    ) -> Self {
        let font_source = Arc::new(BOLD_PIXELS);
        let mut font_system =
            cosmic_text::FontSystem::new_with_fonts([cosmic_text::fontdb::Source::Binary(
                font_source,
            )]);
        let swash_cache = cosmic_text::SwashCache::new();

        let atlas = TextureHandle::new_empty(
            device,
            ATLAS_SIZE,
            ATLAS_SIZE,
            wgpu::TextureFormat::R8Unorm,
            Some("gamedon_font_atlas"),
        );
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            layout: texture_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&atlas.view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&atlas.sampler),
                },
            ],
            label: Some("gamedon_atlas_bind_group"),
        });
        let glyph_cache = HashMap::new();

        let metrics = cosmic_text::Metrics::new(24.0, 20.0);
        let text_buffer = cosmic_text::Buffer::new(&mut font_system, metrics);

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("gamedon_text_pipeline"),
            layout: Some(render_pipeline_layout),
            vertex: wgpu::VertexState {
                module: shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[Some(Vertex::desc())],
            },
            fragment: Some(wgpu::FragmentState {
                module: shader,
                entry_point: Some("fs_text"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: config.format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::all(),
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: Some(wgpu::Face::Back),
                unclipped_depth: false,
                polygon_mode: wgpu::PolygonMode::Fill,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState {
                count: 1,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            cache: None,
            multiview_mask: None,
        });

        let packer = AtlasPacker {
            next_x: 0,
            next_y: 0,
            row_height: 20,
        };

        Self {
            atlas,
            bind_group,
            glyph_cache,
            font_system,
            swash_cache,
            text_buffer,
            vertex_buffer: None,
            vertex_count: 0,
            pipeline,
            packer,
        }
    }
}

impl TextRenderer {
    /// Prepare the label's glyphs and geometry for the next render pass.
    ///
    /// cosmic-text lays out the string. Swash supplies a coverage bitmap when a
    /// glyph is missing from the atlas. Each visible glyph becomes two triangles
    /// that tell the GPU where to draw it and which part of the atlas to sample.
    pub(crate) fn update_text(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        text: &str,
        x: f32,
        y: f32,
        config: &wgpu::SurfaceConfiguration,
    ) {
        // Clear the draw count first so an empty update cannot draw stale vertices.
        self.vertex_count = 0;
        if config.width == 0 || config.height == 0 {
            return;
        }

        let width = pixel_size(config.width);
        let height = pixel_size(config.height);
        // Window pixels start at the top left and increase downward.
        // In clip space, the top-left corner is (-1, 1).
        let to_clip = |x, y| [2.0 * x / width - 1.0, 1.0 - 2.0 * y / height, 0.0];

        // Shape the string into positioned glyphs using the selected font and
        // metrics. Each layout run supplies the glyphs and baseline for a line.
        self.text_buffer.set_text(
            text,
            &BOLD_PIXELS_ATTRS,
            cosmic_text::Shaping::Advanced,
            Some(cosmic_text::Align::Left),
        );
        self.text_buffer
            .shape_until_scroll(&mut self.font_system, false);

        let mut vertices = Vec::new();
        for run in self.text_buffer.layout_runs() {
            for glyph in run.glyphs {
                let physical = glyph.physical((x, y + run.line_y), 1.0);

                // A hit reuses a bitmap already on the GPU. On a miss, ask Swash
                // for the bitmap and reserve room for it in the atlas.
                let entry = if let Some(&entry) = self.glyph_cache.get(&physical.cache_key) {
                    entry
                } else {
                    let Some(image) = self
                        .swash_cache
                        .get_image(&mut self.font_system, physical.cache_key)
                        .as_ref()
                    // Images may not be returned if:
                    // 1. It is blank like a space (likely).
                    // 2. The cache key references an unknown font (unlikely).
                    else {
                        continue;
                    };

                    let placement = image.placement;
                    // Image is not a simple mask and requires an RGB atlas which is not currently supported.
                    if image.content != cosmic_text::SwashContent::Mask {
                        tracing::debug!("Encountered glyph that needs an RGB atlas.");
                        continue;
                    }

                    // Character is blank in some dimension.
                    if placement.width == 0 || placement.height == 0 {
                        continue;
                    }

                    let Some((x, y)) = self.packer.allocate(placement.width, placement.height)
                    else {
                        tracing::warn!("Font atlas is full!");
                        continue;
                    };

                    // Copy the tightly packed mask into its rectangle in the atlas.
                    queue.write_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture: &self.atlas.handle,
                            mip_level: 0,
                            origin: wgpu::Origin3d { x, y, z: 0 },
                            aspect: wgpu::TextureAspect::All,
                        },
                        &image.data,
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(placement.width),
                            rows_per_image: Some(placement.height),
                        },
                        wgpu::Extent3d {
                            width: placement.width,
                            height: placement.height,
                            depth_or_array_layers: 1,
                        },
                    );

                    let entry = AtlasGlyph {
                        x,
                        y,
                        width: placement.width,
                        height: placement.height,
                        left: placement.left,
                        top: placement.top,
                    };
                    self.glyph_cache.insert(physical.cache_key, entry);
                    entry
                };

                // Find the bitmap's rectangle on screen, including the 8 px
                // overlay inset. Swash measures `top` upward from the glyph
                // origin, so subtract it for downward-increasing screen Y.
                let left = pixel_position(physical.x + entry.left);
                let top = pixel_position(physical.y - entry.top);
                let right = left + pixel_size(entry.width);
                let bottom = top + pixel_size(entry.height);

                // Convert the atlas rectangle from texels to normalized UVs.
                // The UVs tell the shader where to sample the coverage mask.
                let u0 = pixel_size(entry.x) / ATLAS_SIZE_F32;
                let v0 = pixel_size(entry.y) / ATLAS_SIZE_F32;
                let u1 = pixel_size(entry.x + entry.width) / ATLAS_SIZE_F32;
                let v1 = pixel_size(entry.y + entry.height) / ATLAS_SIZE_F32;

                let top_left = Vertex::new(to_clip(left, top), [u0, v0]);
                let bottom_left = Vertex::new(to_clip(left, bottom), [u0, v1]);
                let bottom_right = Vertex::new(to_clip(right, bottom), [u1, v1]);
                let top_right = Vertex::new(to_clip(right, top), [u1, v0]);
                // Emit two triangles so the whole batch can be drawn in one call.
                vertices.extend_from_slice(&[
                    top_left,
                    bottom_left,
                    bottom_right,
                    top_left,
                    bottom_right,
                    top_right,
                ]);
            }
        }

        if vertices.is_empty() {
            return;
        }

        // Upload the entire batch at once. The GPU buffer can be reused as long
        // as it has enough capacity. The draw count covers this batch's vertices.
        let bytes = vertices.as_slice().as_bytes();
        if let Some(buffer) = &self.vertex_buffer
            && buffer.size() >= bytes.len() as u64
        {
            queue.write_buffer(buffer, 0, bytes);
        } else {
            self.vertex_buffer = Some(device.create_buffer_init(
                &wgpu::util::BufferInitDescriptor {
                    label: Some("gamedon_text_vertex_buffer"),
                    contents: bytes,
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                },
            ));
        }
        self.vertex_count = u32::try_from(vertices.len()).expect("text vertex count exceeds u32");
    }

    pub(crate) fn render(&self, render_pass: &mut wgpu::RenderPass) {
        if let Some(buffer) = &self.vertex_buffer
            && self.vertex_count > 0
        {
            render_pass.set_pipeline(&self.pipeline);
            render_pass.set_bind_group(0, &self.bind_group, &[]);
            render_pass.set_vertex_buffer(0, buffer.slice(..));
            render_pass.draw(0..self.vertex_count, 0..1);
        }
    }

    pub(crate) fn debug_info(&mut self) {
        let mut sorted_keys: Vec<_> = self
            .glyph_cache
            .keys()
            .filter_map(|elem| glyph_to_char(&mut self.font_system, elem))
            .collect();
        sorted_keys.sort_unstable();

        tracing::debug!("Font Atlas");
        for (chunk, key) in sorted_keys.chunks(8).enumerate() {
            tracing::debug!("Chunk {chunk} = {key:?}");
        }
    }
}

fn glyph_to_char(
    font_system: &mut cosmic_text::FontSystem,
    key: &cosmic_text::CacheKey,
) -> Option<char> {
    let font = font_system.get_font(key.font_id, key.font_weight)?;
    let charmap = font.as_swash().charmap();

    let mut result = None;

    charmap.enumerate(|codepoint, glyph_id| {
        if glyph_id == key.glyph_id && result.is_none() {
            result = char::from_u32(codepoint);
        }
    });

    result
}

fn pixel_size(value: u32) -> f32 {
    f32::from(u16::try_from(value).expect("pixel size exceeds u16::MAX"))
}

fn pixel_position(value: i32) -> f32 {
    let magnitude = pixel_size(value.unsigned_abs());
    if value < 0 { -magnitude } else { magnitude }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_time_text_uses_bundled_boldpixels() {
        let mut font_system =
            cosmic_text::FontSystem::new_with_fonts([cosmic_text::fontdb::Source::Binary(
                Arc::new(BOLD_PIXELS),
            )]);
        let mut buffer =
            cosmic_text::Buffer::new(&mut font_system, cosmic_text::Metrics::new(24.0, 20.0));
        buffer.set_text(
            "Frame time: 16.667ms",
            &BOLD_PIXELS_ATTRS,
            cosmic_text::Shaping::Advanced,
            Some(cosmic_text::Align::Left),
        );
        buffer.shape_until_scroll(&mut font_system, false);

        let glyphs: Vec<_> = buffer.layout_runs().flat_map(|run| run.glyphs).collect();
        assert!(!glyphs.is_empty());
        let first_glyph = glyphs[0];
        let left = first_glyph.physical((0.25, 0.0), 1.0);
        let right = first_glyph.physical((0.75, 0.0), 1.0);
        assert_ne!(left.cache_key, right.cache_key);
        assert_eq!(left.cache_key, right.cache_key);
        assert_eq!(right.x, left.x + 1);

        for glyph in glyphs {
            let face = font_system.db().face(glyph.font_id).unwrap();
            assert!(
                matches!(
                    &face.source,
                    cosmic_text::fontdb::Source::Binary(data) if data.as_ref().as_ref() == BOLD_PIXELS
                ),
                "unexpected font: {:?}",
                face.families
            );
        }
    }
}
