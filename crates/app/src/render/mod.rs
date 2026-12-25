use bytemuck::{Pod, Zeroable};
use eframe::egui;
use eframe::egui_wgpu;
use eframe::wgpu;
use eframe::wgpu::util::DeviceExt;
use livability_engine::buildings::BuildingLayer;
use livability_engine::camera::MapCamera;
use livability_engine::geo::{BoundingBox, MELBOURNE_CENTER, TileCoord, WorldPoint, lat_lon_to_world};
use livability_engine::overlays::{ColorPalette, ResolvedScale};
use livability_engine::scoring::CellScoreVisual;
use livability_engine::suburbs::SuburbLayer;
use livability_engine::tiles::{BasemapStyle, DecodedTile, MapTheme, TileSource};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Marks suburb vertices, so that the shader can tell them from buildings.
const SUBURB_BIT: u32 = 1 << 31;

const MAX_CACHED_GPU_TILES: usize = 512;

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct TileUniforms {
    rect_ndc: [f32; 4],
    params: [f32; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct OverlayUniforms {
    cam_rel_origin: [f32; 2],
    world_to_ndc_scale: [f32; 2],
    params: [f32; 4],
    mode_params: [f32; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct PolyVertex {
    rel_world_pos: [f32; 2],
    elem_idx: u32,
    _pad: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileCacheKey {
    pub coord: TileCoord,
    pub theme: MapTheme,
    pub style: BasemapStyle,
}

struct CachedGpuTile {
    bind_group: wgpu::BindGroup,
    last_used_frame: u64,
}

struct TileDrawCmd {
    key: TileCacheKey,
    _uniform_buffer: wgpu::Buffer,
    uniform_bind_group: wgpu::BindGroup,
}

struct GpuPolyLayer {
    vertex_buffer: wgpu::Buffer,
    vertex_count: u32,
    /// Parts of the buffer that can be skipped when off screen; empty = always draw everything.
    chunks: Vec<(BoundingBox, Range<u32>)>,
    /// Suburbs with no buildings of their own, which are filled whole at building scale too.
    without_buildings: Range<u32>,
    score_buffer: wgpu::Buffer,
    score_capacity: usize,
}

/// How long to show a stand-in tile before trying the real one again.
const PROVISIONAL_RETRY: Duration = Duration::from_secs(15);
const OFFLINE_RETRY: Duration = Duration::from_secs(86_400);

#[derive(Default)]
struct LoaderQueue {
    /// Tiles the current frame still needs, least important first (workers pop from the end).
    wanted: Vec<TileCacheKey>,
    in_flight: HashSet<TileCacheKey>,
}

/// Background tile loader. The UI thread replaces the wanted list every frame, so tiles for zoom
/// levels or styles the user has already left are dropped instead of queueing up.
pub struct AsyncTileLoader {
    shared: Arc<(Mutex<LoaderQueue>, Condvar)>,
    resp_rx: Receiver<(TileCacheKey, Option<DecodedTile>)>,
    /// Tiles that came back missing or provisional, and when to ask again.
    retry_at: HashMap<TileCacheKey, Instant>,
    source: Arc<dyn TileSource>,
    offline: Arc<AtomicBool>,
    ctx: egui::Context,
}

impl AsyncTileLoader {
    pub fn spawn(source: Arc<dyn TileSource>, offline: Arc<AtomicBool>, ctx: egui::Context) -> Self {
        let shared = Arc::new((Mutex::new(LoaderQueue::default()), Condvar::new()));
        let (resp_tx, resp_rx) = mpsc::channel();

        for worker_idx in 0..3 {
            let source = Arc::clone(&source);
            let shared = Arc::clone(&shared);
            let tx = resp_tx.clone();
            let ctx = ctx.clone();
            std::thread::Builder::new()
                .name(format!("tile-loader-{worker_idx}"))
                .spawn(move || {
                    loop {
                        let key = {
                            let (queue, ready) = &*shared;
                            let Ok(mut q) = queue.lock() else { return };
                            loop {
                                if let Some(k) = q.wanted.pop() {
                                    q.in_flight.insert(k);
                                    break k;
                                }
                                q = match ready.wait(q) {
                                    Ok(guard) => guard,
                                    Err(_) => return,
                                };
                            }
                        };
                        let tile = source.load_tile(key.coord, key.theme, key.style);
                        if tx.send((key, tile)).is_err() {
                            return;
                        }
                        // egui only repaints on input, so wake it or the tile would sit unseen.
                        ctx.request_repaint();
                    }
                })
                .expect("failed to spawn tile-loader thread");
        }

        Self {
            shared,
            resp_rx,
            retry_at: HashMap::new(),
            source,
            offline,
            ctx,
        }
    }

    pub fn source_name(&self) -> &str {
        self.source.name()
    }

    /// Replace the work queue with this frame's visible tiles (most important first), skipping
    /// anything in `have` that is already the real tile.
    pub fn set_wanted(&mut self, visible: &[TileCacheKey], have: &HashSet<TileCacheKey>) {
        let now = Instant::now();
        let (queue, ready) = &*self.shared;
        let Ok(mut q) = queue.lock() else { return };
        q.wanted.clear();
        for key in visible.iter().rev() {
            let due = match self.retry_at.get(key) {
                Some(at) => now >= *at,
                None => !have.contains(key),
            };
            if due && !q.in_flight.contains(key) && !q.wanted.contains(key) {
                q.wanted.push(*key);
            }
        }
        if !q.wanted.is_empty() {
            ready.notify_all();
        }
    }

    /// Forget retry timers (e.g. after going back online) so every visible tile is reconsidered.
    pub fn reset(&mut self) {
        self.retry_at.clear();
    }

    pub fn drain_ready(&mut self) -> Vec<(TileCacheKey, DecodedTile)> {
        let mut out = Vec::new();
        while let Ok((key, tile)) = self.resp_rx.try_recv() {
            if let Ok(mut q) = self.shared.0.lock() {
                q.in_flight.remove(&key);
            }
            if tile.as_ref().is_none_or(|t| t.provisional) {
                // Nothing can improve while offline; `reset` clears these when going back online.
                if self.offline.load(Ordering::Relaxed) {
                    self.retry_at.insert(key, Instant::now() + OFFLINE_RETRY);
                } else {
                    self.retry_at.insert(key, Instant::now() + PROVISIONAL_RETRY);
                    self.ctx.request_repaint_after(PROVISIONAL_RETRY);
                }
            } else {
                self.retry_at.remove(&key);
            }
            if let Some(tile) = tile {
                out.push((key, tile));
            }
        }
        out
    }
}

/// Per-viewport draw state so Dual-Scale Split View (Pane 0 = Metro Suburbs, Pane 1 = Buildings)
/// can draw two independent cameras and overlay scales in the same frame!
struct ViewportDrawState {
    tile_draws: Vec<TileDrawCmd>,
    poly_uniform_buffer: wgpu::Buffer,
    suburb_bg: wgpu::BindGroup,
    building_bg: wgpu::BindGroup,
}

/// Persistent GPU resources stored inside `egui_wgpu::CallbackResources`.
pub struct MapGpuResources {
    region_origin: WorldPoint,
    tile_tex_format: wgpu::TextureFormat,
    tile_pipeline: wgpu::RenderPipeline,
    tile_uniform_bgl: wgpu::BindGroupLayout,
    tile_tex_bgl: wgpu::BindGroupLayout,
    tile_sampler: wgpu::Sampler,
    tile_cache: HashMap<TileCacheKey, CachedGpuTile>,
    frame_counter: u64,
    tile_cache_epoch: u64,
    poly_pipeline: wgpu::RenderPipeline,
    poly_bgl: wgpu::BindGroupLayout,
    suburb_layer: GpuPolyLayer,
    building_layer: GpuPolyLayer,
    viewports: HashMap<u8, ViewportDrawState>,
    uploaded_score_revision: u64,
    uploaded_geom_revision: u64,
}

impl MapGpuResources {
    pub fn new(
        device: &wgpu::Device,
        target_format: wgpu::TextureFormat,
        suburbs: &SuburbLayer,
        suburb_scores: &[CellScoreVisual],
        buildings: &BuildingLayer,
        building_scores: &[CellScoreVisual],
    ) -> Self {
        let region_origin = lat_lon_to_world(MELBOURNE_CENTER);

        // --- 1. Basemap Tile Pipeline ---
        let tile_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("tile_shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("tile.wgsl").into()),
        });

        let tile_uniform_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("tile_uniform_bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });

        let tile_tex_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("tile_tex_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        multisampled: false,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let tile_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("tile_pipeline_layout"),
            bind_group_layouts: &[&tile_uniform_bgl, &tile_tex_bgl],
            push_constant_ranges: &[],
        });

        let tile_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("tile_pipeline"),
            layout: Some(&tile_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &tile_shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &tile_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let tile_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("tile_sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        // --- 2. Real-Geography Polygon Overlay Pipeline (Suburbs & Individual Buildings) ---
        let poly_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("poly_overlay_shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("poly_overlay.wgsl").into()),
        });

        let poly_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("poly_bgl"),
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
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let poly_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("poly_pipeline_layout"),
            bind_group_layouts: &[&poly_bgl],
            push_constant_ranges: &[],
        });

        let poly_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("poly_pipeline"),
            layout: Some(&poly_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &poly_shader,
                entry_point: Some("vs_main"),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<PolyVertex>() as wgpu::BufferAddress,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &[
                        wgpu::VertexAttribute {
                            offset: 0,
                            shader_location: 0,
                            format: wgpu::VertexFormat::Float32x2,
                        },
                        wgpu::VertexAttribute {
                            offset: 8,
                            shader_location: 1,
                            format: wgpu::VertexFormat::Uint32,
                        },
                    ],
                }],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &poly_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let (suburb_verts, without_buildings) = build_suburb_vertices(suburbs, buildings, region_origin);
        let (building_verts, building_chunks) = build_building_vertices(buildings, region_origin);

        let mut suburb_layer = create_poly_layer(device, "suburbs", &suburb_verts, Vec::new(), suburb_scores);
        suburb_layer.without_buildings = without_buildings;
        let building_layer = create_poly_layer(device, "buildings", &building_verts, building_chunks, building_scores);

        let tile_tex_format = if target_format.is_srgb() {
            wgpu::TextureFormat::Rgba8UnormSrgb
        } else {
            wgpu::TextureFormat::Rgba8Unorm
        };

        Self {
            region_origin,
            tile_tex_format,
            tile_pipeline,
            tile_uniform_bgl,
            tile_tex_bgl,
            tile_sampler,
            tile_cache: HashMap::new(),
            frame_counter: 0,
            tile_cache_epoch: 0,
            poly_pipeline,
            poly_bgl,
            suburb_layer,
            building_layer,
            viewports: HashMap::new(),
            uploaded_score_revision: 1,
            uploaded_geom_revision: 1,
        }
    }

    /// Tiles held for `epoch`; empty if a newer epoch is about to clear the cache.
    pub fn cached_tile_keys(&self, epoch: u64) -> HashSet<TileCacheKey> {
        if self.tile_cache_epoch != epoch {
            return HashSet::new();
        }
        self.tile_cache.keys().copied().collect()
    }

    fn ensure_viewport(&mut self, device: &wgpu::Device, viewport_id: u8) -> &mut ViewportDrawState {
        self.viewports.entry(viewport_id).or_insert_with(|| {
            let poly_uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("poly_u"),
                contents: bytemuck::bytes_of(&OverlayUniforms {
                    cam_rel_origin: [0.0; 2],
                    world_to_ndc_scale: [1.0; 2],
                    params: [0.62, 0.70, 0.0, -1.0],
                    mode_params: [0.0; 4],
                }),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });
            let suburb_bg = make_poly_bg(device, &self.poly_bgl, &poly_uniform_buffer, &self.suburb_layer.score_buffer);
            let building_bg = make_poly_bg(device, &self.poly_bgl, &poly_uniform_buffer, &self.building_layer.score_buffer);
            ViewportDrawState {
                tile_draws: Vec::new(),
                poly_uniform_buffer,
                suburb_bg,
                building_bg,
            }
        })
    }

    fn rebuild_viewport_bind_groups(&mut self, device: &wgpu::Device) {
        for vp in self.viewports.values_mut() {
            vp.suburb_bg = make_poly_bg(device, &self.poly_bgl, &vp.poly_uniform_buffer, &self.suburb_layer.score_buffer);
            vp.building_bg = make_poly_bg(device, &self.poly_bgl, &vp.poly_uniform_buffer, &self.building_layer.score_buffer);
        }
    }

    fn upload_tile(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        key: TileCacheKey,
        tile: &DecodedTile,
    ) {
        let size = wgpu::Extent3d {
            width: tile.width,
            height: tile.height,
            depth_or_array_layers: 1,
        };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("map_tile_tex"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.tile_tex_format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });

        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &tile.rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4 * tile.width),
                rows_per_image: Some(tile.height),
            },
            size,
        );

        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("tile_tex_bg"),
            layout: &self.tile_tex_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.tile_sampler),
                },
            ],
        });

        self.tile_cache.insert(
            key,
            CachedGpuTile {
                bind_group,
                last_used_frame: self.frame_counter,
            },
        );

        while self.tile_cache.len() > MAX_CACHED_GPU_TILES {
            if let Some(oldest_key) = self
                .tile_cache
                .iter()
                .min_by_key(|(_, v)| v.last_used_frame)
                .map(|(k, _)| *k)
            {
                self.tile_cache.remove(&oldest_key);
            } else {
                break;
            }
        }
    }
}

fn make_poly_bg(
    device: &wgpu::Device,
    bgl: &wgpu::BindGroupLayout,
    uniform_buffer: &wgpu::Buffer,
    score_buffer: &wgpu::Buffer,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("poly_bg"),
        layout: bgl,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: score_buffer.as_entire_binding(),
            },
        ],
    })
}

/// Suburb triangles, those of suburbs without buildings last, and the range of the latter.
fn build_suburb_vertices(
    suburbs: &SuburbLayer,
    buildings: &BuildingLayer,
    origin: WorldPoint,
) -> (Vec<PolyVertex>, Range<u32>) {
    let mut vertices = Vec::with_capacity(suburbs.len() * 48);
    let covered = |i: usize| buildings.suburb_has_buildings.get(i).copied().unwrap_or(false);
    let (first, last): (Vec<_>, Vec<_>) = suburbs.suburbs.iter().enumerate().partition(|(i, _)| covered(*i));
    let split = first.iter().map(|(_, s)| s.tri_indices.len() as u32).sum();
    for (idx, s) in first.into_iter().chain(last) {
        for &vi in &s.tri_indices {
            if let Some(&wp) = s.world_polygon.get(vi) {
                vertices.push(PolyVertex {
                    rel_world_pos: [(wp[0] - origin.x) as f32, (wp[1] - origin.y) as f32],
                    elem_idx: idx as u32 | SUBURB_BIT,
                    _pad: 0,
                });
            }
        }
    }
    let end = vertices.len() as u32;
    (vertices, split..end)
}

/// Triangles grouped by grid cell, with the vertex range of each, so off-screen cells are skipped.
fn build_building_vertices(
    buildings: &BuildingLayer,
    origin: WorldPoint,
) -> (Vec<PolyVertex>, Vec<(BoundingBox, Range<u32>)>) {
    let mut vertices = Vec::with_capacity(buildings.len() * 20);
    let mut chunks = Vec::with_capacity(buildings.cells.len());
    for cell in &buildings.cells {
        let start = vertices.len() as u32;
        for &idx in &cell.members {
            let b = &buildings.buildings[idx as usize];
            for &vi in &b.tri_indices {
                if let Some(&ll) = b.polygon.get(usize::from(vi)) {
                    let wp = lat_lon_to_world(ll);
                    vertices.push(PolyVertex {
                        rel_world_pos: [(wp.x - origin.x) as f32, (wp.y - origin.y) as f32],
                        elem_idx: idx,
                        _pad: 0,
                    });
                }
            }
        }
        chunks.push((cell.bbox, start..vertices.len() as u32));
    }
    (vertices, chunks)
}

fn create_poly_layer(
    device: &wgpu::Device,
    label: &str,
    vertices: &[PolyVertex],
    chunks: Vec<(BoundingBox, Range<u32>)>,
    scores: &[CellScoreVisual],
) -> GpuPolyLayer {
    let dummy_v = [PolyVertex {
        rel_world_pos: [0.0, 0.0],
        elem_idx: 0,
        _pad: 0,
    }];
    let dummy_s = [CellScoreVisual {
        score: 0.5,
        failed_mask: 0,
    }];
    let v_slice = if vertices.is_empty() { &dummy_v[..] } else { vertices };
    let s_slice = if scores.is_empty() { &dummy_s[..] } else { scores };

    let vertex_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some(&format!("{label}_vb")),
        contents: bytemuck::cast_slice(v_slice),
        usage: wgpu::BufferUsages::VERTEX,
    });
    let score_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some(&format!("{label}_scores")),
        contents: bytemuck::cast_slice(s_slice),
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
    });
    GpuPolyLayer {
        vertex_buffer,
        vertex_count: vertices.len() as u32,
        chunks,
        without_buildings: 0..0,
        score_buffer,
        score_capacity: s_slice.len(),
    }
}

/// Per-frame paint callback passed to `egui::Painter::add(egui_wgpu::Callback::new_paint_callback(...))`.
pub struct MapPaintCallback {
    pub viewport_id: u8,
    pub camera: MapCamera,
    pub viewport_size: [f32; 2],
    pub theme: MapTheme,
    pub style: BasemapStyle,
    pub visible_tiles: Vec<TileCoord>,
    pub ready_tiles: Vec<(TileCacheKey, DecodedTile)>,
    pub tile_cache_epoch: u64,
    pub suburbs: Option<Arc<SuburbLayer>>,
    pub buildings: Option<Arc<BuildingLayer>>,
    pub geom_revision: u64,
    pub suburb_scores: Arc<Vec<CellScoreVisual>>,
    pub building_scores: Arc<Vec<CellScoreVisual>>,
    pub score_revision: u64,
    pub active_scale: ResolvedScale,
    pub overlay_opacity: f32,
    pub pass_bar_norm: f32,
    pub palette: ColorPalette,
    pub freshness_overlay: bool,
    pub worst_severity_norm: f32,
    pub diff_mode: bool,
    pub selected_elem_idx: Option<usize>,
}

impl egui_wgpu::CallbackTrait for MapPaintCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen_descriptor: &egui_wgpu::ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        callback_resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(res) = callback_resources.get_mut::<MapGpuResources>() else {
            return Vec::new();
        };

        res.frame_counter += 1;

        if res.tile_cache_epoch != self.tile_cache_epoch {
            res.tile_cache.clear();
            res.tile_cache_epoch = self.tile_cache_epoch;
        }

        for (key, tile) in &self.ready_tiles {
            res.upload_tile(device, queue, *key, tile);
        }

        // Rebuild geometry buffers if buildings/suburbs were reloaded after sync.
        if res.uploaded_geom_revision != self.geom_revision
            && let (Some(subs), Some(blds)) = (&self.suburbs, &self.buildings)
        {
            let (sv, without_buildings) = build_suburb_vertices(subs, blds, res.region_origin);
            let (bv, chunks) = build_building_vertices(blds, res.region_origin);
            res.suburb_layer = create_poly_layer(device, "suburbs", &sv, Vec::new(), &self.suburb_scores);
            res.suburb_layer.without_buildings = without_buildings;
            res.building_layer = create_poly_layer(device, "buildings", &bv, chunks, &self.building_scores);
            res.rebuild_viewport_bind_groups(device);
            res.uploaded_geom_revision = self.geom_revision;
            res.uploaded_score_revision = self.score_revision;
        }

        // Upload updated score buffers when weights/anchors/polygons change.
        if res.uploaded_score_revision != self.score_revision {
            if self.suburb_scores.len() <= res.suburb_layer.score_capacity
                && !self.suburb_scores.is_empty()
            {
                queue.write_buffer(
                    &res.suburb_layer.score_buffer,
                    0,
                    bytemuck::cast_slice(&self.suburb_scores),
                );
            }
            if self.building_scores.len() <= res.building_layer.score_capacity
                && !self.building_scores.is_empty()
            {
                queue.write_buffer(
                    &res.building_layer.score_buffer,
                    0,
                    bytemuck::cast_slice(&self.building_scores),
                );
            }
            res.uploaded_score_revision = self.score_revision;
        }

        let vw = self.viewport_size[0].max(1.0);
        let vh = self.viewport_size[1].max(1.0);
        let region_origin = res.region_origin;
        let frame_counter = res.frame_counter;

        let mut tile_draws = Vec::with_capacity(self.visible_tiles.len());
        let mut fallback_parents_drawn: HashSet<TileCacheKey> = HashSet::new();

        // Helper closure to build a single tile draw command
        let push_tile_cmd = |res_cache: &mut HashMap<TileCacheKey, CachedGpuTile>,
                                 key: TileCacheKey,
                                 draws: &mut Vec<TileDrawCmd>| {
            if let Some(cached) = res_cache.get_mut(&key) {
                cached.last_used_frame = frame_counter;
                let (min_x, min_y, max_x, max_y) = key.coord.world_bounds();
                let tl = self
                    .camera
                    .world_to_screen(WorldPoint::new(min_x, min_y), self.viewport_size);
                let br = self
                    .camera
                    .world_to_screen(WorldPoint::new(max_x, max_y), self.viewport_size);

                let ndc_x = (tl[0] / vw) * 2.0 - 1.0;
                let ndc_y = 1.0 - (tl[1] / vh) * 2.0;
                let ndc_w = ((br[0] - tl[0]) / vw) * 2.0;
                let ndc_h = ((br[1] - tl[1]) / vh) * 2.0;

                let uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("tile_u"),
                    contents: bytemuck::bytes_of(&TileUniforms {
                        rect_ndc: [ndc_x, ndc_y, ndc_w, ndc_h],
                        params: [
                            (self.theme == MapTheme::Dark && self.style.inverts_in_dark())
                                as u8 as f32,
                            0.0,
                            0.0,
                            0.0,
                        ],
                    }),
                    usage: wgpu::BufferUsages::UNIFORM,
                });
                let uniform_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("tile_u_bg"),
                    layout: &res.tile_uniform_bgl,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: uniform_buffer.as_entire_binding(),
                    }],
                });
                draws.push(TileDrawCmd {
                    key,
                    _uniform_buffer: uniform_buffer,
                    uniform_bind_group,
                });
                true
            } else {
                false
            }
        };

        // Pass 1a: For any target tile still loading, draw its nearest cached parent tile underneath
        // so zooming & panning never flash empty gaps.
        for &coord in &self.visible_tiles {
            let target_key = TileCacheKey {
                coord,
                theme: self.theme,
                style: self.style,
            };
            if !res.tile_cache.contains_key(&target_key) {
                let mut p_coord = coord;
                let mut covered = false;
                for _ in 0..4 {
                    if p_coord.z == 0 {
                        break;
                    }
                    p_coord = TileCoord::new(p_coord.z - 1, p_coord.x / 2, p_coord.y / 2);
                    let p_key = TileCacheKey {
                        coord: p_coord,
                        theme: self.theme,
                        style: self.style,
                    };
                    if res.tile_cache.contains_key(&p_key) {
                        if fallback_parents_drawn.insert(p_key) {
                            push_tile_cmd(&mut res.tile_cache, p_key, &mut tile_draws);
                        }
                        covered = true;
                        break;
                    }
                }
                // Zooming out: no parent yet, but the finer tiles we just left cover the same area.
                if !covered {
                    for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                        let child = TileCacheKey {
                            coord: TileCoord::new(coord.z + 1, coord.x * 2 + dx, coord.y * 2 + dy),
                            ..target_key
                        };
                        push_tile_cmd(&mut res.tile_cache, child, &mut tile_draws);
                    }
                }
            }
        }

        // Pass 1b: Draw all crisp target-zoom tiles on top.
        for &coord in &self.visible_tiles {
            let key = TileCacheKey {
                coord,
                theme: self.theme,
                style: self.style,
            };
            push_tile_cmd(&mut res.tile_cache, key, &mut tile_draws);
        }

        let wp = self.camera.world_pixels() as f32;
        let eff_opacity = if self.active_scale == ResolvedScale::Building {
            (self.overlay_opacity + 0.16).min(0.90)
        } else {
            self.overlay_opacity
        };
        let overlay_uniforms = OverlayUniforms {
            cam_rel_origin: [
                (self.camera.center.x - region_origin.x) as f32,
                (self.camera.center.y - region_origin.y) as f32,
            ],
            world_to_ndc_scale: [2.0 * wp / vw, 2.0 * wp / vh],
            params: [
                eff_opacity,
                self.pass_bar_norm,
                self.palette.id_f32(),
                self.selected_elem_idx.map(|i| i as f32).unwrap_or(-1.0),
            ],
            mode_params: [
                if self.freshness_overlay { 1.0 } else { 0.0 },
                self.worst_severity_norm,
                if self.diff_mode { 1.0 } else { 0.0 },
                if self.active_scale == ResolvedScale::Building { 1.0 } else { 0.0 },
            ],
        };

        let vp = res.ensure_viewport(device, self.viewport_id);
        vp.tile_draws = tile_draws;
        queue.write_buffer(
            &vp.poly_uniform_buffer,
            0,
            bytemuck::bytes_of(&overlay_uniforms),
        );

        Vec::new()
    }

    fn paint(
        &self,
        _info: eframe::egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &egui_wgpu::CallbackResources,
    ) {
        let Some(res) = callback_resources.get::<MapGpuResources>() else {
            return;
        };
        let Some(vp) = res.viewports.get(&self.viewport_id) else {
            return;
        };

        render_pass.set_pipeline(&res.tile_pipeline);
        for cmd in &vp.tile_draws {
            if let Some(cached) = res.tile_cache.get(&cmd.key) {
                render_pass.set_bind_group(0, &cmd.uniform_bind_group, &[]);
                render_pass.set_bind_group(1, &cached.bind_group, &[]);
                render_pass.draw(0..6, 0..1);
            }
        }
    }
}

/// Draws the suburb/building fill as its own paint step so it can sit anywhere in the overlay
/// stack. Its uniforms are uploaded by the `MapPaintCallback` of the same viewport.
pub struct MapFillCallback {
    pub viewport_id: u8,
    pub visible: BoundingBox,
    pub active_scale: ResolvedScale,
}

impl egui_wgpu::CallbackTrait for MapFillCallback {
    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &egui_wgpu::CallbackResources,
    ) {
        let Some(res) = callback_resources.get::<MapGpuResources>() else {
            return;
        };
        let Some(vp) = res.viewports.get(&self.viewport_id) else {
            return;
        };
        let (layer, bg) = match self.active_scale {
            ResolvedScale::Suburb => (&res.suburb_layer, &vp.suburb_bg),
            ResolvedScale::Building => (&res.building_layer, &vp.building_bg),
        };
        if layer.vertex_count > 0 {
            render_pass.set_pipeline(&res.poly_pipeline);
            render_pass.set_bind_group(0, bg, &[]);
            render_pass.set_vertex_buffer(0, layer.vertex_buffer.slice(..));
            if layer.chunks.is_empty() {
                render_pass.draw(0..layer.vertex_count, 0..1);
            }
            for (_, range) in layer.chunks.iter().filter(|(bb, _)| bb.intersects(&self.visible)) {
                render_pass.draw(range.clone(), 0..1);
            }
        }
        let whole = &res.suburb_layer.without_buildings;
        if self.active_scale == ResolvedScale::Building && !whole.is_empty() {
            render_pass.set_pipeline(&res.poly_pipeline);
            render_pass.set_bind_group(0, &vp.suburb_bg, &[]);
            render_pass.set_vertex_buffer(0, res.suburb_layer.vertex_buffer.slice(..));
            render_pass.draw(whole.clone(), 0..1);
        }
    }
}
