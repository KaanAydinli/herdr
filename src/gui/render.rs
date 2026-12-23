//! GPU drawing of the cell grid: one background texture, instanced glyph
//! quads from a glyph atlas, decorations, the cursor and the image preview.

use std::collections::HashMap;
use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use wgpu::util::DeviceExt as _;
use winit::window::Window;

use crate::protocol::{CellData, CursorState};

use super::boxdraw;
use super::font::{CellMetrics, Fonts, Raster, Style};
use super::host::Screen;
use super::theme::{Rgb, Theme};

const ATLAS_SIZE: u32 = 2048;

const BOLD: u16 = 1;
const DIM: u16 = 1 << 1;
const ITALIC: u16 = 1 << 2;
const UNDERLINED: u16 = 1 << 3;
const REVERSED: u16 = 1 << 6;
const HIDDEN: u16 = 1 << 7;
const CROSSED_OUT: u16 = 1 << 8;

const KIND_MASK: u32 = 0;
const KIND_COLOR: u32 = 1;
const KIND_RECT: u32 = 2;
const KIND_IMAGE: u32 = 3;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Globals {
    screen: [f32; 2],
    cell: [f32; 2],
    grid: [f32; 2],
    origin: [f32; 2],
    default_bg: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug)]
struct Quad {
    pos: [f32; 2],
    size: [f32; 2],
    uv: [f32; 4],
    color: [f32; 4],
    kind: u32,
}

#[derive(Clone, Copy)]
struct AtlasEntry {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    left: i32,
    top: i32,
    color: bool,
}

struct Packer {
    x: u32,
    y: u32,
    row_height: u32,
}

impl Packer {
    fn new() -> Self {
        // Pixel (0, 0) stays white for solid rectangles.
        Self {
            x: 2,
            y: 0,
            row_height: 2,
        }
    }

    fn place(&mut self, width: u32, height: u32) -> Option<(u32, u32)> {
        if width + 1 > ATLAS_SIZE || height + 1 > ATLAS_SIZE {
            return None;
        }
        if self.x + width + 1 > ATLAS_SIZE {
            self.x = 0;
            self.y += self.row_height;
            self.row_height = 0;
        }
        if self.y + height + 1 > ATLAS_SIZE {
            return None;
        }
        let spot = (self.x, self.y);
        self.x += width + 1;
        self.row_height = self.row_height.max(height + 1);
        Some(spot)
    }
}

struct ImageTexture {
    /// Keeps the source alive so its address cannot be reused as a key.
    _source: Arc<image::RgbaImage>,
    bind: wgpu::BindGroup,
    last_used: u64,
}

/// Mip levels for GPU downscaling, each a box-filtered half of the previous.
fn mip_chain(image: &image::RgbaImage) -> Vec<image::RgbaImage> {
    let mut levels = Vec::new();
    let (mut width, mut height) = image.dimensions();
    let mut current = image.clone();
    while width > 1 || height > 1 {
        width = (width / 2).max(1);
        height = (height / 2).max(1);
        current = image::imageops::resize(
            &current,
            width,
            height,
            image::imageops::FilterType::Triangle,
        );
        levels.push(current.clone());
    }
    levels
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum GlyphKey {
    Char(char, u8),
    /// Geometry glyphs are drawn for the exact pixel span of their cells.
    Box(char, u16, u16),
    Text(String, u8),
}

struct Glyphs {
    fonts: Fonts,
    cache: HashMap<GlyphKey, Option<AtlasEntry>>,
    packer: Packer,
    uploads: Vec<(u32, u32, u32, u32, Vec<u8>)>,
    /// The atlas filled up: everything must be rebuilt on a fresh atlas.
    overflowed: bool,
}

impl Glyphs {
    /// `span` is the cells' exact pixel size, used by geometry glyphs.
    fn entry(
        &mut self,
        text: &str,
        style: Style,
        cells: u32,
        span: (u32, u32),
    ) -> Option<AtlasEntry> {
        let tag = (style as u8) | ((cells.min(2) as u8) << 2);
        let mut chars = text.chars();
        let first = chars.next()?;
        let single = chars.next().is_none();
        if single && boxdraw::is_procedural(first) {
            let key = GlyphKey::Box(first, span.0 as u16, span.1 as u16);
            if let Some(entry) = self.cache.get(&key) {
                return *entry;
            }
            let mut metrics = self.fonts.metrics;
            if !matches!(first, boxdraw::ICON_COMPUTER | boxdraw::ICON_CLOUD) {
                metrics.width = (span.0 / cells.max(1)).max(1);
            }
            metrics.height = span.1.max(1);
            let raster = boxdraw::rasterize(first, &metrics, cells);
            let entry = raster.and_then(|raster| self.place(raster));
            self.cache.insert(key, entry);
            return entry;
        }
        let key = if single {
            GlyphKey::Char(first, tag)
        } else {
            GlyphKey::Text(text.to_owned(), tag)
        };
        if let Some(entry) = self.cache.get(&key) {
            return *entry;
        }
        let raster = self.fonts.rasterize(text, style, cells);
        let entry = raster.and_then(|raster| self.place(raster));
        self.cache.insert(key, entry);
        entry
    }

    fn place(&mut self, raster: Raster) -> Option<AtlasEntry> {
        if raster.width == 0 || raster.height == 0 {
            return None;
        }
        let Some((x, y)) = self.packer.place(raster.width, raster.height) else {
            self.overflowed = true;
            return None;
        };
        self.uploads
            .push((x, y, raster.width, raster.height, raster.rgba));
        Some(AtlasEntry {
            x,
            y,
            width: raster.width,
            height: raster.height,
            left: raster.left,
            top: raster.top,
            color: raster.color,
        })
    }

    fn reset(&mut self) {
        self.cache.clear();
        self.packer = Packer::new();
        self.uploads.clear();
        self.overflowed = false;
    }

    /// A curly underline for one cell, as a coverage mask.
    fn curl(&mut self) -> Option<AtlasEntry> {
        let key = GlyphKey::Text("\u{0}curl".into(), 0);
        if let Some(entry) = self.cache.get(&key) {
            return *entry;
        }
        let metrics = self.fonts.metrics;
        let width = metrics.width;
        let amplitude = (metrics.stroke as f32 * 1.5).max(1.5);
        let height = (amplitude * 2.0 + metrics.stroke as f32 + 2.0).ceil() as u32;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let phase = (x as f32 + 0.5) / width as f32 * std::f32::consts::TAU;
                let centre = height as f32 / 2.0 - amplitude * phase.sin();
                let distance = ((y as f32 + 0.5) - centre).abs();
                let coverage = (metrics.stroke as f32 / 2.0 + 0.5 - distance).clamp(0.0, 1.0);
                rgba.extend_from_slice(&[255, 255, 255, (coverage * 255.0) as u8]);
            }
        }
        let entry = self.place(Raster {
            left: 0,
            top: metrics.underline_offset as i32 - height as i32 / 2,
            width,
            height,
            rgba,
            color: false,
        });
        self.cache.insert(key, entry);
        entry
    }
}

fn to_f32(rgb: Rgb, alpha: f32) -> [f32; 4] {
    [
        f32::from(rgb[0]) / 255.0,
        f32::from(rgb[1]) / 255.0,
        f32::from(rgb[2]) / 255.0,
        alpha,
    ]
}

fn resolve(value: u32, default: Rgb, theme: &Theme, bright: bool) -> Rgb {
    let index = |i: u8| {
        if bright && i < 8 {
            theme.indexed(i + 8)
        } else {
            theme.indexed(i)
        }
    };
    match value >> 24 {
        0 => match value & 0xFF {
            0 => default,
            named @ 1..=16 => index(named as u8 - 1),
            _ => default,
        },
        1 => index((value & 0xFF) as u8),
        2 => [(value >> 16) as u8, (value >> 8) as u8, value as u8],
        _ => default,
    }
}

struct CellColors {
    fg: Rgb,
    bg: Rgb,
}

fn cell_colors(cell: &CellData, theme: &Theme) -> CellColors {
    let bold = cell.modifier & BOLD != 0;
    let mut fg = resolve(
        cell.fg,
        theme.foreground,
        theme,
        bold && theme.bold_is_bright,
    );
    let mut bg = resolve(cell.bg, theme.background, theme, false);
    if cell.modifier & REVERSED != 0 {
        std::mem::swap(&mut fg, &mut bg);
    }
    // VTE dims palette and default colors to two thirds, but leaves direct
    // 24-bit colors as they are (measured on VTE 0.84).
    let direct_fg = if cell.modifier & REVERSED != 0 {
        cell.bg >> 24 == 2
    } else {
        cell.fg >> 24 == 2
    };
    if cell.modifier & DIM != 0 && !direct_fg {
        fg = fg.map(|c| ((u16::from(c) * 2) / 3) as u8);
    }
    if cell.modifier & HIDDEN != 0 {
        fg = bg;
    }
    CellColors { fg, bg }
}

fn cell_style(cell: &CellData) -> Style {
    Style::new(cell.modifier & BOLD != 0, cell.modifier & ITALIC != 0)
}

pub(crate) struct EguiPaint<'a> {
    pub(crate) textures_delta: &'a egui::TexturesDelta,
    pub(crate) primitives: &'a [egui::ClippedPrimitive],
    pub(crate) screen_descriptor: egui_wgpu::ScreenDescriptor,
    /// Optional physical-pixel scissor rect `[x, y, w, h]` for Herdr shell overlays
    /// (context menus, modals) drawn on top of the native Code View.
    pub(crate) overlay_scissor: Option<[u32; 4]>,
}

pub(crate) struct Renderer {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    background_pipeline: wgpu::RenderPipeline,
    quad_pipeline: wgpu::RenderPipeline,
    globals: wgpu::Buffer,
    background_layout: wgpu::BindGroupLayout,
    background_texture: wgpu::Texture,
    background_bind: wgpu::BindGroup,
    background_size: (u32, u32),
    background_pixels: Vec<u8>,
    image_layout: wgpu::BindGroupLayout,
    nearest: wgpu::Sampler,
    atlas: wgpu::Texture,
    atlas_bind: wgpu::BindGroup,
    glyphs: Glyphs,
    quads: Vec<Quad>,
    quad_buffer: wgpu::Buffer,
    quad_capacity: usize,
    quad_count: u32,
    cursor_buffer: wgpu::Buffer,
    cursor_count: u32,
    /// Uploaded image sources, keyed by the client's decoded `Arc`.
    images: HashMap<usize, ImageTexture>,
    /// One draw per preview layer: texture key and quad.
    preview: Vec<(usize, wgpu::Buffer)>,
    image_pipeline: wgpu::RenderPipeline,
    mip_sampler: wgpu::Sampler,
    egui_renderer: egui_wgpu::Renderer,
    built_generation: u64,
    built_preview: u64,
    grid: (u16, u16),
    pub(crate) theme: Theme,
}

fn quad_layout() -> wgpu::VertexBufferLayout<'static> {
    const ATTRIBUTES: [wgpu::VertexAttribute; 5] = wgpu::vertex_attr_array![
        0 => Float32x2,
        1 => Float32x2,
        2 => Float32x4,
        3 => Float32x4,
        4 => Uint32,
    ];
    wgpu::VertexBufferLayout {
        array_stride: std::mem::size_of::<Quad>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &ATTRIBUTES,
    }
}

impl Renderer {
    pub(crate) fn new(window: Arc<Window>, fonts: Fonts, theme: Theme) -> Result<Self, String> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN | wgpu::Backends::GL,
            ..Default::default()
        });
        let surface = instance
            .create_surface(window.clone())
            .map_err(|error| format!("surface: {error}"))?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .map_err(|error| format!("adapter: {error}"))?;
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("herdrapp"),
            required_features: wgpu::Features::empty(),
            required_limits:
                wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits()),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            trace: wgpu::Trace::Off,
        }))
        .map_err(|error| format!("device: {error}"))?;
        let capabilities = surface.get_capabilities(&adapter);
        // Blend in sRGB byte space, as cairo does for VTE.
        let format = capabilities
            .formats
            .iter()
            .copied()
            .find(|format| !format.is_srgb())
            .unwrap_or(capabilities.formats[0]);
        let size = window.inner_size();
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 1,
            alpha_mode: wgpu::CompositeAlphaMode::Opaque,
            view_formats: Vec::new(),
        };
        surface.configure(&device, &config);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("cell"),
            source: wgpu::ShaderSource::Wgsl(include_str!("cell.wgsl").into()),
        });
        let globals = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("globals"),
            size: std::mem::size_of::<Globals>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let background_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("background"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let image_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("image"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent::OVER,
        };
        let background_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("background"),
                bind_group_layouts: &[&background_layout],
                push_constant_ranges: &[],
            });
        let background_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("background"),
            layout: Some(&background_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_background"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_background"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });
        let quad_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("quads"),
            bind_group_layouts: &[&background_layout, &image_layout],
            push_constant_ranges: &[],
        });
        let quad_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("quads"),
            layout: Some(&quad_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_quad"),
                compilation_options: Default::default(),
                buffers: &[quad_layout()],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_quad"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(blend),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });
        let image_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("images"),
            layout: Some(&quad_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_quad"),
                compilation_options: Default::default(),
                buffers: &[quad_layout()],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_image"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(blend),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });
        // Trilinear + anisotropic: clean downscaling of pages and photos.
        let mip_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("mipmapped"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Linear,
            anisotropy_clamp: 16,
            ..Default::default()
        });
        let nearest = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nearest"),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        let linear = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("linear"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let atlas = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("atlas"),
            size: wgpu::Extent3d {
                width: ATLAS_SIZE,
                height: ATLAS_SIZE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let atlas_bind = Self::image_bind(&device, &image_layout, &atlas, &nearest, &linear);
        let (background_texture, background_bind) =
            Self::background(&device, &background_layout, &globals, 1, 1);
        let quad_capacity = 4096;
        let quad_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("quads"),
            size: (quad_capacity * std::mem::size_of::<Quad>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let cursor_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("cursor"),
            size: (4 * std::mem::size_of::<Quad>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let egui_renderer = egui_wgpu::Renderer::new(&device, format, None, 1, false);
        let renderer = Self {
            window,
            surface,
            device,
            queue,
            config,
            background_pipeline,
            quad_pipeline,
            globals,
            background_layout,
            background_texture,
            background_bind,
            background_size: (1, 1),
            background_pixels: Vec::new(),
            image_layout,
            nearest,
            atlas,
            atlas_bind,
            glyphs: Glyphs {
                fonts,
                cache: HashMap::new(),
                packer: Packer::new(),
                uploads: Vec::new(),
                overflowed: false,
            },
            quads: Vec::new(),
            quad_buffer,
            quad_capacity,
            quad_count: 0,
            cursor_buffer,
            cursor_count: 0,
            images: HashMap::new(),
            preview: Vec::new(),
            image_pipeline,
            mip_sampler,
            egui_renderer,
            built_generation: 0,
            built_preview: 0,
            grid: (0, 0),
            theme,
        };
        renderer.write_white_texel();
        Ok(renderer)
    }

    fn write_white_texel(&self) {
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.atlas,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &[255u8; 16],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(8),
                rows_per_image: Some(2),
            },
            wgpu::Extent3d {
                width: 2,
                height: 2,
                depth_or_array_layers: 1,
            },
        );
    }

    fn image_bind(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        texture: &wgpu::Texture,
        nearest: &wgpu::Sampler,
        linear: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("image"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(nearest),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(linear),
                },
            ],
        })
    }

    fn background(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        globals: &wgpu::Buffer,
        width: u32,
        height: u32,
    ) -> (wgpu::Texture, wgpu::BindGroup) {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("backgrounds"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("background"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: globals.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
            ],
        });
        (texture, bind)
    }

    pub(crate) fn metrics(&self) -> CellMetrics {
        self.glyphs.fonts.metrics
    }

    /// Swaps in fonts for a new size; everything is rasterized again.
    pub(crate) fn set_fonts(&mut self, fonts: Fonts) {
        self.glyphs.fonts = fonts;
        self.glyphs.reset();
        self.write_white_texel();
        self.built_generation = 0;
        self.built_preview = 0;
    }

    pub(crate) fn resize(&mut self, width: u32, height: u32) {
        self.config.width = width.max(1);
        self.config.height = height.max(1);
        self.surface.configure(&self.device, &self.config);
        self.built_generation = 0;
    }

    pub(crate) fn surface_size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    fn rebuild(&mut self, screen: &Screen) {
        let metrics = self.glyphs.fonts.metrics;
        let (cols, rows) = (screen.width, screen.height);
        let size = (u32::from(cols).max(1), u32::from(rows).max(1));
        if size != self.background_size {
            let (texture, bind) = Self::background(
                &self.device,
                &self.background_layout,
                &self.globals,
                size.0,
                size.1,
            );
            self.background_texture = texture;
            self.background_bind = bind;
            self.background_size = size;
        }
        self.grid = (cols, rows);
        let theme = &self.theme;
        self.background_pixels.clear();
        self.background_pixels
            .resize((size.0 * size.1 * 4) as usize, 255);
        self.quads.clear();
        let width = usize::from(cols);
        let cells = &screen.cells;
        let mut decorations = Vec::new();
        for (index, cell) in cells.iter().enumerate().take(width * usize::from(rows)) {
            let (col, row) = (index % width, index / width);
            let colors = cell_colors(cell, theme);
            let pixel = index * 4;
            self.background_pixels[pixel..pixel + 3].copy_from_slice(&colors.bg);
            if cell.skip {
                continue;
            }
            let x = metrics.x(col);
            let y = metrics.y(row);
            let wide = cells.get(index + 1).is_some_and(|next| next.skip) && col + 1 < width;
            let span = if wide { 2 } else { 1 };
            let span_px = (
                (metrics.x(col + span) - x) as u32,
                (metrics.y(row + 1) - y) as u32,
            );
            let symbol = cell.symbol.as_str();
            if !symbol.is_empty() && symbol != " " && cell.modifier & HIDDEN == 0 {
                if let Some(entry) =
                    self.glyphs
                        .entry(symbol, cell_style(cell), span as u32, span_px)
                {
                    self.quads.push(Quad {
                        pos: [x + entry.left as f32, y + entry.top as f32],
                        size: [entry.width as f32, entry.height as f32],
                        uv: [
                            entry.x as f32,
                            entry.y as f32,
                            entry.width as f32,
                            entry.height as f32,
                        ],
                        color: to_f32(colors.fg, 1.0),
                        kind: if entry.color { KIND_COLOR } else { KIND_MASK },
                    });
                }
            }
            if cell.modifier & (UNDERLINED | CROSSED_OUT) != 0 {
                decorations.push((x, y, span, span_px.0 as f32, cell.modifier, colors.fg));
            }
        }
        let stroke = metrics.stroke as f32;
        for (x, y, span, width, modifier, fg) in decorations {
            let color = to_f32(fg, 1.0);
            if modifier & UNDERLINED != 0 {
                let base = y + metrics.underline_offset as f32;
                match (modifier >> 12) & 0xF {
                    2 => {
                        self.rect(x, base - stroke, width, stroke, color);
                        self.rect(x, base + stroke, width, stroke, color);
                    }
                    3 => {
                        if let Some(entry) = self.glyphs.curl() {
                            for i in 0..span {
                                self.quads.push(Quad {
                                    pos: [x + metrics.pitch_x * i as f32, y + entry.top as f32],
                                    size: [entry.width as f32, entry.height as f32],
                                    uv: [
                                        entry.x as f32,
                                        entry.y as f32,
                                        entry.width as f32,
                                        entry.height as f32,
                                    ],
                                    color,
                                    kind: KIND_MASK,
                                });
                            }
                        }
                    }
                    4 | 5 => {
                        let dash = if (modifier >> 12) & 0xF == 4 {
                            stroke
                        } else {
                            stroke * 3.0
                        };
                        let mut offset = 0.0;
                        while offset < width {
                            self.rect(x + offset, base, dash.min(width - offset), stroke, color);
                            offset += dash * 2.0;
                        }
                    }
                    _ => self.rect(x, base, width, stroke, color),
                }
            }
            if modifier & CROSSED_OUT != 0 {
                let middle = y + (metrics.ascent as f32 * 0.66).round();
                self.rect(x, middle, width, stroke, color);
            }
        }
    }

    fn rect(&mut self, x: f32, y: f32, width: f32, height: f32, color: [f32; 4]) {
        self.quads.push(Quad {
            pos: [x, y],
            size: [width, height],
            uv: [0.5, 0.5, 0.0, 0.0],
            color,
            kind: KIND_RECT,
        });
    }

    fn cursor_quads(&mut self, screen: &Screen, cursor: &CursorState, focused: bool) -> Vec<Quad> {
        let metrics = self.glyphs.fonts.metrics;
        if !cursor.visible || cursor.x >= screen.width || cursor.y >= screen.height {
            return Vec::new();
        }
        let index = usize::from(cursor.y) * usize::from(screen.width) + usize::from(cursor.x);
        let Some(cell) = screen.cells.get(index) else {
            return Vec::new();
        };
        let colors = cell_colors(cell, &self.theme);
        let color = to_f32(self.theme.cursor, 1.0);
        let x = metrics.x(usize::from(cursor.x));
        let y = metrics.y(usize::from(cursor.y));
        let cw = metrics.x(usize::from(cursor.x) + 1) - x;
        let ch = metrics.y(usize::from(cursor.y) + 1) - y;
        let thin = (metrics.pitch_y * 0.04 * 1.5).round().max(2.0);
        let mut quads = Vec::new();
        let rect = |x: f32, y: f32, w: f32, h: f32| Quad {
            pos: [x, y],
            size: [w, h],
            uv: [0.5, 0.5, 0.0, 0.0],
            color,
            kind: KIND_RECT,
        };
        match cursor.shape {
            // VTE's configured shape in the Victus window is the I-beam.
            0 | 5 | 6 => quads.push(rect(x, y, thin, ch)),
            3 | 4 => quads.push(rect(x, y + ch - thin, cw, thin)),
            _ if !focused => {
                quads.push(rect(x, y, cw, 1.0));
                quads.push(rect(x, y + ch - 1.0, cw, 1.0));
                quads.push(rect(x, y, 1.0, ch));
                quads.push(rect(x + cw - 1.0, y, 1.0, ch));
            }
            _ => {
                quads.push(rect(x, y, cw, ch));
                let symbol = cell.symbol.as_str();
                if !symbol.is_empty() && symbol != " " {
                    if let Some(entry) =
                        self.glyphs
                            .entry(symbol, cell_style(cell), 1, (cw as u32, ch as u32))
                    {
                        quads.push(Quad {
                            pos: [x + entry.left as f32, y + entry.top as f32],
                            size: [entry.width as f32, entry.height as f32],
                            uv: [
                                entry.x as f32,
                                entry.y as f32,
                                entry.width as f32,
                                entry.height as f32,
                            ],
                            color: to_f32(colors.bg, 1.0),
                            kind: if entry.color { KIND_COLOR } else { KIND_MASK },
                        });
                    }
                }
            }
        }
        quads
    }

    fn upload_glyphs(&mut self) {
        for (x, y, width, height, rgba) in self.glyphs.uploads.drain(..) {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.atlas,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x, y, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                &rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width * 4),
                    rows_per_image: Some(height),
                },
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
        }
    }

    fn upload_image(&mut self, source: &Arc<image::RgbaImage>) -> wgpu::BindGroup {
        let (width, height) = source.dimensions();
        let levels = mip_chain(source);
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("image"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: levels.len() as u32 + 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        for (level, pixels) in std::iter::once(source.as_ref())
            .chain(levels.iter())
            .enumerate()
        {
            let (w, h) = pixels.dimensions();
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: level as u32,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                pixels.as_raw(),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(w * 4),
                    rows_per_image: Some(h),
                },
                wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
            );
        }
        Self::image_bind(
            &self.device,
            &self.image_layout,
            &texture,
            &self.nearest,
            &self.mip_sampler,
        )
    }

    fn update_preview(&mut self, screen: &Screen) {
        self.built_preview = screen.preview_generation;
        self.preview.clear();
        let generation = screen.preview_generation;
        let Some(preview) = screen.preview.as_ref() else {
            self.images.clear();
            return;
        };
        let metrics = self.glyphs.fonts.metrics;
        // Client cell pixels → window pixels (the window's pitch can be fractional).
        let sx = metrics.pitch_x / preview.cell.0.max(1) as f32;
        let sy = metrics.pitch_y / preview.cell.1.max(1) as f32;
        for layer in &preview.layers {
            let [_, _, src_w, src_h] = layer.source;
            let [dx, dy, dw, dh] = layer.dest;
            if src_w == 0 || src_h == 0 || dw == 0 || dh == 0 {
                continue;
            }
            let key = Arc::as_ptr(&layer.image) as usize;
            if !self.images.contains_key(&key) {
                let bind = self.upload_image(&layer.image);
                self.images.insert(
                    key,
                    ImageTexture {
                        _source: layer.image.clone(),
                        bind,
                        last_used: generation,
                    },
                );
            }
            if let Some(texture) = self.images.get_mut(&key) {
                texture.last_used = generation;
            }
            let (mut x, mut y) = (dx as f32 * sx, dy as f32 * sy);
            let (mut w, mut h) = (dw as f32 * sx, dh as f32 * sy);
            // Cell rounding can stretch an image slightly; keep its aspect
            // ratio and centre it instead. Larger mismatches are deliberate.
            let source_aspect = src_w as f32 / src_h as f32;
            let dest_aspect = w / h;
            let mismatch = (source_aspect / dest_aspect - 1.0).abs();
            if mismatch > 0.0005 && mismatch < 0.1 {
                if source_aspect > dest_aspect {
                    let fitted = w / source_aspect;
                    y += (h - fitted) / 2.0;
                    h = fitted;
                } else {
                    let fitted = h * source_aspect;
                    x += (w - fitted) / 2.0;
                    w = fitted;
                }
            }
            let quad = Quad {
                pos: [x.round(), y.round()],
                size: [w.round().max(1.0), h.round().max(1.0)],
                uv: [
                    layer.source[0] as f32,
                    layer.source[1] as f32,
                    src_w as f32,
                    src_h as f32,
                ],
                color: [1.0; 4],
                kind: KIND_IMAGE,
            };
            let buffer = self
                .device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("image quad"),
                    contents: bytemuck::bytes_of(&quad),
                    usage: wgpu::BufferUsages::VERTEX,
                });
            self.preview.push((key, buffer));
        }
        // Keep recently shown pages for instant paging back; drop the rest.
        if self.images.len() > 8 {
            let mut ages: Vec<(u64, usize)> = self
                .images
                .iter()
                .map(|(key, texture)| (texture.last_used, *key))
                .collect();
            ages.sort_unstable();
            for (_, key) in ages.into_iter().take(self.images.len() - 8) {
                self.images.remove(&key);
            }
        }
    }

    /// Takes what the frame needs from the screen. Call with the screen locked;
    /// [`Self::render`] then runs without holding it.
    pub(crate) fn prepare(&mut self, screen: &Screen, cursor_on: bool, focused: bool) {
        if self.built_generation != screen.generation {
            self.rebuild(screen);
            if self.glyphs.overflowed {
                self.glyphs.reset();
                self.write_white_texel();
                self.rebuild(screen);
            }
            self.upload_glyphs();
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.background_texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &self.background_pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.background_size.0 * 4),
                    rows_per_image: Some(self.background_size.1),
                },
                wgpu::Extent3d {
                    width: self.background_size.0,
                    height: self.background_size.1,
                    depth_or_array_layers: 1,
                },
            );
            if self.quads.len() > self.quad_capacity {
                self.quad_capacity = self.quads.len().next_power_of_two();
                self.quad_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("quads"),
                    size: (self.quad_capacity * std::mem::size_of::<Quad>()) as u64,
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
            }
            if !self.quads.is_empty() {
                self.queue
                    .write_buffer(&self.quad_buffer, 0, bytemuck::cast_slice(&self.quads));
            }
            self.quad_count = self.quads.len() as u32;
            self.built_generation = screen.generation;
        }
        if self.built_preview != screen.preview_generation {
            self.update_preview(screen);
        }
        let cursor = match (&screen.cursor, cursor_on) {
            (Some(cursor), true) => self.cursor_quads(screen, cursor, focused),
            _ => Vec::new(),
        };
        if !cursor.is_empty() {
            self.upload_glyphs();
            self.queue
                .write_buffer(&self.cursor_buffer, 0, bytemuck::cast_slice(&cursor));
        }
        self.cursor_count = cursor.len() as u32;
    }

    /// Draws and presents the prepared frame. Returns its pixels when `capture` is set.
    pub(crate) fn render(
        &mut self,
        capture: bool,
        egui_paint: Option<EguiPaint<'_>>,
    ) -> Option<image::RgbaImage> {
        let metrics = self.glyphs.fonts.metrics;
        let globals = Globals {
            screen: [self.config.width as f32, self.config.height as f32],
            cell: [metrics.pitch_x, metrics.pitch_y],
            grid: [f32::from(self.grid.0), f32::from(self.grid.1)],
            origin: [0.0, 0.0],
            default_bg: to_f32(self.theme.background, 1.0),
        };
        self.queue
            .write_buffer(&self.globals, 0, bytemuck::bytes_of(&globals));

        let frame = match self.surface.get_current_texture() {
            Ok(frame) => frame,
            Err(wgpu::SurfaceError::Outdated | wgpu::SurfaceError::Lost) => {
                self.surface.configure(&self.device, &self.config);
                self.surface.get_current_texture().ok()?
            }
            Err(error) => {
                tracing::warn!(%error, "no surface texture");
                return None;
            }
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let capture_texture = capture.then(|| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("capture"),
                size: wgpu::Extent3d {
                    width: self.config.width,
                    height: self.config.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.config.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            })
        });
        let capture_view = capture_texture
            .as_ref()
            .map(|texture| texture.create_view(&wgpu::TextureViewDescriptor::default()));
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame"),
            });
        let egui_commands = if let Some(ep) = &egui_paint {
            for (id, delta) in &ep.textures_delta.set {
                self.egui_renderer
                    .update_texture(&self.device, &self.queue, *id, delta);
            }
            self.egui_renderer.update_buffers(
                &self.device,
                &self.queue,
                &mut encoder,
                ep.primitives,
                &ep.screen_descriptor,
            )
        } else {
            Vec::new()
        };
        for target in std::iter::once(&view).chain(capture_view.as_ref()) {
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("cells"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: target,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                });
                pass.set_pipeline(&self.background_pipeline);
                pass.set_bind_group(0, &self.background_bind, &[]);
                pass.draw(0..3, 0..1);
                pass.set_pipeline(&self.quad_pipeline);
                pass.set_bind_group(0, &self.background_bind, &[]);
                pass.set_bind_group(1, &self.atlas_bind, &[]);
                if self.quad_count > 0 {
                    pass.set_vertex_buffer(0, self.quad_buffer.slice(..));
                    pass.draw(0..6, 0..self.quad_count);
                }
                if self.cursor_count > 0 && egui_paint.is_none() {
                    pass.set_vertex_buffer(0, self.cursor_buffer.slice(..));
                    pass.draw(0..6, 0..self.cursor_count);
                }
                if !self.preview.is_empty() && egui_paint.is_none() {
                    pass.set_pipeline(&self.image_pipeline);
                    for (key, buffer) in &self.preview {
                        if let Some(texture) = self.images.get(key) {
                            pass.set_bind_group(1, &texture.bind, &[]);
                            pass.set_vertex_buffer(0, buffer.slice(..));
                            pass.draw(0..6, 0..1);
                        }
                    }
                }
                if let Some(ep) = &egui_paint {
                    let mut egui_pass = pass.forget_lifetime();
                    self.egui_renderer
                        .render(&mut egui_pass, ep.primitives, &ep.screen_descriptor);
                }
            }
            if let Some([sx, sy, sw, sh]) = egui_paint.as_ref().and_then(|ep| ep.overlay_scissor) {
                if sw > 0 && sh > 0 {
                    let mut overlay_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("herdr-overlay-top"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: target,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Load,
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                    });
                    overlay_pass.set_scissor_rect(sx, sy, sw, sh);
                    overlay_pass.set_pipeline(&self.background_pipeline);
                    overlay_pass.set_bind_group(0, &self.background_bind, &[]);
                    overlay_pass.draw(0..3, 0..1);
                    overlay_pass.set_pipeline(&self.quad_pipeline);
                    overlay_pass.set_bind_group(0, &self.background_bind, &[]);
                    overlay_pass.set_bind_group(1, &self.atlas_bind, &[]);
                    if self.quad_count > 0 {
                        overlay_pass.set_vertex_buffer(0, self.quad_buffer.slice(..));
                        overlay_pass.draw(0..6, 0..self.quad_count);
                    }
                }
            }
        }
        let readback = capture_texture.map(|texture| {
            let bytes_per_row = (self.config.width * 4).div_ceil(256) * 256;
            let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("readback"),
                size: u64::from(bytes_per_row * self.config.height),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(bytes_per_row),
                        rows_per_image: Some(self.config.height),
                    },
                },
                wgpu::Extent3d {
                    width: self.config.width,
                    height: self.config.height,
                    depth_or_array_layers: 1,
                },
            );
            (buffer, bytes_per_row)
        });
        let mut submits = egui_commands;
        submits.push(encoder.finish());
        self.queue.submit(submits);
        if let Some(ep) = &egui_paint {
            for id in &ep.textures_delta.free {
                self.egui_renderer.free_texture(id);
            }
        }
        self.window.pre_present_notify();
        frame.present();
        readback.and_then(|(buffer, bytes_per_row)| self.read_back(buffer, bytes_per_row))
    }

    fn read_back(&self, buffer: wgpu::Buffer, bytes_per_row: u32) -> Option<image::RgbaImage> {
        let slice = buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        let _ = self.device.poll(wgpu::PollType::Wait);
        rx.recv().ok()?.ok()?;
        let data = slice.get_mapped_range();
        let (width, height) = (self.config.width, self.config.height);
        let bgra = matches!(
            self.config.format,
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
        );
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for row in 0..height {
            let start = (row * bytes_per_row) as usize;
            for px in data[start..start + (width * 4) as usize].chunks_exact(4) {
                if bgra {
                    pixels.extend_from_slice(&[px[2], px[1], px[0], 255]);
                } else {
                    pixels.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
            }
        }
        drop(data);
        buffer.unmap();
        image::RgbaImage::from_raw(width, height, pixels)
    }
}
