//! The far-field pass: our own pipeline, drawn after Horizon's world pass.
//!
//! This is the direct successor of `VsLodRenderer` + `VsLodShader` in the Java build. Horizon
//! hands a render hook raw wgpu (`WorldDrawn`, see `docs/HORIZON_API_MAP.md`), so the port keeps
//! *its own* shader and vertex format instead of bending the game's chunk pipeline:
//!
//! * `NativeRenderer::world_drawn` runs after sky, terrain, entities, particles, weather and the
//!   world post pass, with the world's depth attached — the same slot `RenderWorldLastEvent` gave
//!   the Java build.
//! * `render_needs` asks for `world_depth` so the depth attachment exists.
//! * One vertex buffer per section, uploaded from [`crate::lod::BuiltMesh::vertices`] unchanged
//!   (40-byte stride), one draw call per section, per-section transform in a dynamic-offset
//!   uniform ring.
//!
//! Two things still need one build to confirm (they are marked `VERIFY`): whether the depth
//! view is created with `RENDER_ATTACHMENT` usage when `world_depth` is asked for, and the exact
//! atlas UV convention (this pass assumes a normalised rect plus a per-block tile, which is what
//! the mesher emits).


use super::state::HorizonState;
use horizon_client::gfx::native_render::wgpu;
use horizon_client::gfx::native_render::{
    RenderHooks, RenderNeedsEvent, WorldDrawn, WorldDrawnEvent,
};
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

/// Bytes per vertex, matching [`crate::lod::mesher::VERTEX_STRIDE`].
const STRIDE: wgpu::BufferAddress = 40;
/// Uniform slot per section (wgpu wants 256-byte alignment for dynamic offsets).
const SLOT: wgpu::BufferAddress = 256;

pub struct LodRenderer {
    state: Arc<Mutex<HorizonState>>,
    gpu: Mutex<Option<Gpu>>,
}

struct Section {
    buffer: wgpu::Buffer,
    verts: u32,
    slot: u32,
}

struct Gpu {
    pipeline: wgpu::RenderPipeline,
    frame_bind: wgpu::BindGroup,
    texture_bind: wgpu::BindGroup,
    /// `mat4` per section.
    transforms: wgpu::Buffer,
    sections: HashMap<u64, Section>,
    /// Free uniform slots, so sections coming and going do not grow the ring.
    free_slots: Vec<u32>,
    next_slot: u32,
    /// Slot capacity currently allocated.
    slots: u32,
}

impl LodRenderer {
    pub fn new(state: Arc<Mutex<HorizonState>>) -> LodRenderer {
        LodRenderer {
            state,
            gpu: Mutex::new(None),
        }
    }

    /// Registers the renderer with the game. Call once, from the generated launcher `main`,
    /// after `native_render::set_mods_built_in(true)` if the game did not already.
    pub fn install(renderer: &'static LodRenderer) -> Result<(), String> {
        horizon_client::gfx::native_render::install(Box::new([renderer as &'static dyn RenderHooks]))
            .map_err(|_| "vsbridge: a renderer was already installed".to_string())
    }

    fn draw(&self, world: &mut WorldDrawn<'_>) {
        let (meshes, ready, lod_max) = {
            let Ok(state) = self.state.lock() else {
                return;
            };
            let (meshes, ready) = state.sections();
            (meshes, ready, state.lod_max_blocks())
        };

        let mut guard = match self.gpu.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        let gpu = guard.get_or_insert_with(|| Gpu::new(world));
        gpu.sync(world, &meshes, &ready);
        if gpu.sections.is_empty() {
            return;
        }

        gpu.write_transforms(world, lod_max);

        let mut pass = world
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("vsbridge lod"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: world.color_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                // VERIFY: needs `RENDER_ATTACHMENT` on the world's depth texture, which is what
                // `RenderNeeds::world_depth` is asked for.
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: world.depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                // wgpu 30: no multiview for a plain world pass.
                multiview_mask: None,
            });

        pass.set_pipeline(&gpu.pipeline);
        pass.set_bind_group(1, &gpu.texture_bind, &[]);
        for section in gpu.sections.values() {
            if section.verts == 0 {
                continue;
            }
            let dynamic = section.slot * SLOT as u32;
            pass.set_bind_group(0, &gpu.frame_bind, &[dynamic]);
            pass.set_vertex_buffer(0, section.buffer.slice(..));
            pass.draw(0..section.verts, 0..1);
        }
    }
}

impl RenderHooks for LodRenderer {
    fn render_needs(&self, event: &mut RenderNeedsEvent<'_>) {
        // The far field depth-tests against the world; without this the depth texture is not
        // kept for us when nothing else needs it.
        event.needs.world_depth = true;
    }

    fn world_drawn(&self, event: &mut WorldDrawnEvent<'_, '_>) {
        self.draw(event.world);
    }
}

impl Gpu {
    fn new(world: &WorldDrawn<'_>) -> Gpu {
        let device = world.device;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("vsbridge lod shader"),
            source: wgpu::ShaderSource::Wgsl(super::shader::LOD_WGSL.into()),
        });

        let frame_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("vsbridge lod transforms"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(64),
                },
                count: None,
            }],
        });

        let texture_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("vsbridge lod atlas"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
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
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("vsbridge lod"),
            // wgpu 30: one `Option` per set, and immediates instead of push constants
            // (the game enables neither `IMMEDIATES` for us nor anything we need here).
            bind_group_layouts: &[Some(&frame_layout), Some(&texture_layout)],
            immediate_size: 0,
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("vsbridge lod"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: STRIDE,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &[
                        // 3f position, 4ub colour, 2f local uv, 4f atlas rect.
                        wgpu::VertexAttribute {
                            format: wgpu::VertexFormat::Float32x3,
                            offset: 0,
                            shader_location: 0,
                        },
                        wgpu::VertexAttribute {
                            format: wgpu::VertexFormat::Unorm8x4,
                            offset: 12,
                            shader_location: 1,
                        },
                        wgpu::VertexAttribute {
                            format: wgpu::VertexFormat::Float32x2,
                            offset: 16,
                            shader_location: 2,
                        },
                        wgpu::VertexAttribute {
                            format: wgpu::VertexFormat::Float32x4,
                            offset: 24,
                            shader_location: 3,
                        },
                    ],
                })],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: world.color_format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                // The mesher emits both windings for top and bottom faces, so nothing is culled.
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                // Horizon draws reversed-Z: 0 is the sky, 1 is at the camera.
                // wgpu 30 made both of these optional; a reversed-Z depth test needs both.
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });

        let slots = 256;
        let transforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("vsbridge lod transforms"),
            size: SLOT * slots as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let frame_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vsbridge lod transforms"),
            layout: &frame_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &transforms,
                    offset: 0,
                    size: wgpu::BufferSize::new(64),
                }),
            }],
        });

        // The atlas: the game's shared block atlas when it has one, else a 1x1 white texture so
        // the pass still runs (tinted geometry, no sprites).
        let (atlas_view, sampler) = match world.atlas {
            Some(atlas) => {
                let view = atlas.create_view(&wgpu::TextureViewDescriptor::default());
                let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
                    label: Some("vsbridge lod sampler"),
                    address_mode_u: wgpu::AddressMode::ClampToEdge,
                    address_mode_v: wgpu::AddressMode::ClampToEdge,
                    mag_filter: wgpu::FilterMode::Nearest,
                    min_filter: wgpu::FilterMode::Nearest,
                    mipmap_filter: wgpu::MipmapFilterMode::Nearest,
                    ..Default::default()
                });
                (view, sampler)
            }
            None => {
                let tex = device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("vsbridge lod placeholder"),
                    size: wgpu::Extent3d {
                        width: 1,
                        height: 1,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8UnormSrgb,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                });
                let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
                let sampler = device.create_sampler(&wgpu::SamplerDescriptor::default());
                (view, sampler)
            }
        };

        let texture_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vsbridge lod atlas"),
            layout: &texture_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&atlas_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });

        Gpu {
            pipeline,
            frame_bind,
            texture_bind,
            transforms,
            sections: HashMap::new(),
            free_slots: Vec::new(),
            next_slot: 0,
            slots,
        }
    }

    /// Creates and drops vertex buffers to match what the mesher produced.
    fn sync(
        &mut self,
        world: &WorldDrawn<'_>,
        meshes: &Arc<Mutex<HashMap<u64, crate::lod::BuiltMesh>>>,
        ready: &Arc<Mutex<HashSet<u64>>>,
    ) {
        let (Ok(meshes), Ok(ready)) = (meshes.lock(), ready.lock()) else {
            return;
        };

        // Drop sections that went away.
        if !ready.is_empty() {
            let gone: Vec<u64> = self
                .sections
                .keys()
                .copied()
                .filter(|k| !ready.contains(k))
                .collect();
            for key in gone {
                if let Some(section) = self.sections.remove(&key) {
                    self.free_slots.push(section.slot);
                }
            }
        }

        for key in ready.iter().copied() {
            if self.sections.contains_key(&key) {
                continue;
            }
            let Some(mesh) = meshes.get(&key) else {
                continue;
            };
            if mesh.vertices.is_empty() {
                continue;
            }
            let slot = match self.free_slots.pop() {
                Some(s) => s,
                None if self.next_slot < self.slots => {
                    self.next_slot += 1;
                    self.next_slot - 1
                }
                // Out of uniform slots: the oldest sections stay until the ring grows, which
                // happens on a reconnect (the renderer is rebuilt with the world).
                None => break,
            };
            let buffer = world.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("vsbridge lod section"),
                size: mesh.vertices.len() as wgpu::BufferAddress,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            world.queue.write_buffer(&buffer, 0, &mesh.vertices);
            self.sections.insert(
                key,
                Section {
                    buffer,
                    verts: mesh.total_verts,
                    slot,
                },
            );
        }
    }

    /// Writes `view_proj * translate(section_origin - camera)` per section.
    ///
    /// The transform is rebuilt every frame because the camera moves; the section origins never
    /// do. Vertices stay section-local, which is what keeps the vertex data tiny (a Level 4
    /// section is 1024 blocks across and its coordinates never leave 0..1024).
    fn write_transforms(&mut self, world: &WorldDrawn<'_>, _lod_max: f32) {
        // glam's `Mat4::to_cols_array` is column-major, which is what WGSL `mat4x4<f32>` expects.
        let mut data = vec![0u8; 64 * self.slots as usize];
        let cam = world.camera;
        for (key, section) in &self.sections {
            let level = crate::lod::unpack_level(*key);
            let span = (64i32 << level) as f64;
            let base_x = crate::lod::unpack_sx(*key) as f64 * span - cam.x;
            let base_z = crate::lod::unpack_sz(*key) as f64 * span - cam.z;

            // Column-major translate * view_proj, composed here so the shader stays a single
            // matrix multiply.
            let vp = world.view_proj.to_cols_array();
            let mut m = vp;
            // mv = vp * T, with T a translation: rows of vp scaled by the offset added to w.
            for col in 0..4 {
                let (bx, by, bz) = (vp[col], vp[4 + col], vp[8 + col]);
                m[12 + col] = vp[12 + col] + bx * base_x as f32 + by * 0.0 + bz * base_z as f32;
            }
            let start = section.slot as usize * SLOT as usize;
            for (i, word) in m.iter().enumerate() {
                data[start + i * 4..start + i * 4 + 4].copy_from_slice(&word.to_ne_bytes());
            }
        }
        // `write_buffer` with the whole ring: 64 KiB for 256 sections, once a frame.
        world.queue.write_buffer(
            &self.transforms,
            0,
            &data[..64 * self.slots as usize],
        );
    }
}
