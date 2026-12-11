//! Ray-tracing scene: acceleration structures (Phase 24J).
//!
//! The entry point for everything in 24K–24O. Builds a bottom-level
//! acceleration structure per uploaded mesh and a top-level structure per
//! frame, and exposes the TLAS as a bind group so shaders can trace against it.
//!
//! Why hardware first, rather than the software distance-field path: the wgpu
//! feature gap is genuinely just `EXPERIMENTAL_RAY_QUERY`. The binding arrays
//! and non-uniform indexing that Bevy's Solari also needs are already mandatory
//! here for the bindless resource pool, so nothing structural had to change.
//! The software fallback (24P) remains planned for hardware without it.
//!
//! Degrading is not optional. `EXPERIMENTAL_RAY_QUERY` is exactly what its name
//! says, and effectively Vulkan-only, so every entry point here checks whether
//! the device granted it and does nothing when it did not.


/// Geometry registered for tracing, keyed by its vertex offset in the pool.
///
/// The same key the draw queue and meshlet cache use, so a mesh has one
/// identity across the whole renderer rather than three parallel ones.
struct MeshBlas {
    blas: wgpu::Blas,
    /// Kept so the TLAS build can be skipped when nothing references it.
    index_count: u32,
    /// The geometry this BLAS was sized for, so a rebuild can reissue it
    /// without the caller having to remember (Phase 25B).
    size: wgpu::BlasTriangleGeometrySizeDescriptor,
    vertex_offset: u32,
    index_offset: u32,
}

pub struct RaytracePass {
    /// `None` when the device did not grant ray query.
    tlas: Option<wgpu::Tlas>,
    blas: crate::fast_hash::FastMap<u32, MeshBlas>,
    /// Bottom-level structures whose geometry changed and must be (re)built.
    ///
    /// Phase 25B. `build` used to reissue **every** BLAS every frame, which was
    /// affordable only because the scene held a handful of meshes; terrain adds
    /// 256 chunks of 8 192 triangles each and it stops being affordable
    /// immediately. Bevy's `BlasManager` builds only meshes that were added or
    /// modified and rebuilds the top level alone per frame
    /// (`bevy_solari/src/scene/blas.rs`, `binder.rs`), which is what this is.
    pending_blas: Vec<u32>,
    layout: Option<wgpu::BindGroupLayout>,
    bind_group: Option<wgpu::BindGroup>,
    supported: bool,
    /// Instances submitted this frame, rebuilt each time the scene changes.
    instance_count: u32,
    max_instances: u32,
    /// True when this frame's draw queue exceeded `max_instances`.
    overflowed: bool,
    /// Hash of the instance list the current TLAS was built from.
    built: Option<u64>,
}

/// FNV-1a over the words that decide a TLAS, including shadow participation.
fn instance_signature(instances: &[(u32, u32, glam::Mat4, bool)]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    let mut word = |w: u32| h = (h ^ u64::from(w)).wrapping_mul(0x0100_0000_01b3);
    word(u32::try_from(instances.len()).unwrap_or(u32::MAX));
    for (index, vertex_offset, model, casts_shadow) in instances {
        word(*index);
        word(*vertex_offset);
        word(u32::from(*casts_shadow));
        for v in model.to_cols_array() {
            word(v.to_bits());
        }
    }
    h
}

/// Upper bound requested for the top-level structure.
///
/// The historical 1024 cap silently dropped late draws. Reflections make that
/// visible, so the pass now asks for the adapter limit (clamped) and logs
/// overflow once per frame rather than dropping without a trace.
const MAX_TLAS_INSTANCES: u32 = 8192;

impl RaytracePass {
    pub fn new(device: &wgpu::Device, supported: bool) -> Self {
        if !supported {
            return Self {
                tlas: None,
                blas: Default::default(),
                pending_blas: Vec::new(),
                layout: None,
                bind_group: None,
                supported: false,
                instance_count: 0,
                max_instances: 0,
                overflowed: false,
                built: None,
            };
        }

        let max_instances = device
            .limits()
            .max_tlas_instance_count
            .min(MAX_TLAS_INSTANCES)
            .max(1);

        let tlas = device.create_tlas(&wgpu::CreateTlasDescriptor {
            label: Some("Scene TLAS"),
            max_instances,
            flags: wgpu::AccelerationStructureFlags::PREFER_FAST_TRACE,
            update_mode: wgpu::AccelerationStructureUpdateMode::Build,
        });

        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Raytrace BGL"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT | wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::AccelerationStructure {
                    vertex_return: false,
                },
                count: None,
            }],
        });

        Self {
            tlas: Some(tlas),
            blas: Default::default(),
            pending_blas: Vec::new(),
            layout: Some(layout),
            bind_group: None,
            supported: true,
            instance_count: 0,
            max_instances,
            overflowed: false,
            built: None,
        }
    }

    pub fn supported(&self) -> bool {
        self.supported
    }

    pub fn layout(&self) -> Option<&wgpu::BindGroupLayout> {
        self.layout.as_ref()
    }

    pub fn bind_group(&self) -> Option<&wgpu::BindGroup> {
        self.bind_group.as_ref()
    }

    /// Register a mesh, building its bottom-level structure.
    ///
    /// Called once per mesh at upload. A BLAS describes geometry in its own
    /// object space, so it is built once and then referenced by however many
    /// instances place it in the world — which is the whole reason the
    /// two-level split exists.
    pub fn register_mesh(
        &mut self,
        device: &wgpu::Device,
        vertex_offset: u32,
        vertex_count: u32,
        index_offset: u32,
        index_count: u32,
    ) {
        self.register(device, vertex_offset, vertex_count, index_offset, index_count, wgpu::AccelerationStructureFlags::PREFER_FAST_TRACE);
    }

    /// A skinned mesh's bottom level, rebuilt from its pose again and again: built for a fast build rather than a
    /// fast trace (wgpu 30 has no refit; `PreferUpdate` still rebuilds).
    pub fn register_posed_mesh(
        &mut self,
        device: &wgpu::Device,
        vertex_offset: u32,
        vertex_count: u32,
        index_offset: u32,
        index_count: u32,
    ) {
        self.register(device, vertex_offset, vertex_count, index_offset, index_count, wgpu::AccelerationStructureFlags::PREFER_FAST_BUILD);
    }

    fn register(
        &mut self,
        device: &wgpu::Device,
        vertex_offset: u32,
        vertex_count: u32,
        index_offset: u32,
        index_count: u32,
        flags: wgpu::AccelerationStructureFlags,
    ) {
        if !self.supported || vertex_count == 0 || index_count == 0 {
            return;
        }
        if self.blas.contains_key(&vertex_offset) {
            return;
        }

        let size = wgpu::BlasTriangleGeometrySizeDescriptor {
            vertex_format: wgpu::VertexFormat::Float32x3,
            vertex_count,
            index_format: Some(wgpu::IndexFormat::Uint32),
            index_count: Some(index_count),
            flags: wgpu::AccelerationStructureGeometryFlags::OPAQUE,
        };

        let blas = device.create_blas(
            &wgpu::CreateBlasDescriptor {
                label: Some("Mesh BLAS"),
                flags,
                update_mode: wgpu::AccelerationStructureUpdateMode::Build,
            },
            wgpu::BlasGeometrySizeDescriptors::Triangles {
                descriptors: vec![size.clone()],
            },
        );

        self.blas.insert(
            vertex_offset,
            MeshBlas {
                blas,
                index_count,
                size,
                vertex_offset,
                index_offset,
            },
        );
        self.pending_blas.push(vertex_offset);
    }

    /// Mark an already-registered BLAS as needing a rebuild (Phase 25B).
    ///
    /// Terrain is the first geometry in the engine whose *contents* change
    /// without its allocation changing: a sculpt stroke rewrites a chunk's
    /// heights in place, keeping the same `vertex_offset`, vertex count and
    /// index range. The BLAS is still correctly sized, so it needs rebuilding
    /// rather than recreating — which is also why the chunk spans are stable
    /// (see the note in `geometry.rs`).
    pub fn mark_geometry_dirty(&mut self, vertex_offset: u32) {
        if self.supported
            && self.blas.contains_key(&vertex_offset)
            && !self.pending_blas.contains(&vertex_offset)
        {
            self.pending_blas.push(vertex_offset);
        }
    }

    /// Remove acceleration data before a scene-owned vertex reservation is reused.
    pub fn unregister_mesh(&mut self, vertex_offset: u32) {
        if self.blas.remove(&vertex_offset).is_some() {
            // The TLAS may still name this BLAS; force the next build to
            // re-encode even if the new scene's instance words happen to match.
            self.built = None;
        }
        self.pending_blas.retain(|offset| *offset != vertex_offset);
    }

    /// Empty the top level and build it so, before a scene change. Until its next build the TLAS holds (in wgpu-core)
    /// every BLAS it last named, so the old level's bottom levels stayed on the card through the whole next load
    /// (release101 MEMORY.md: 192 MB of Gardens' under the title's load). Nothing is freed here: a BLAS goes when
    /// its owner drops it and no submission still uses it, as before. The next `build` fills the top level again.
    pub fn clear_instances(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
        let Some(tlas) = self.tlas.as_mut() else {
            return;
        };
        for slot in 0..self.instance_count as usize {
            tlas[slot] = None;
        }
        self.instance_count = 0;
        self.built = None;
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Scene TLAS emptied"),
        });
        encoder.build_acceleration_structures(std::iter::empty(), std::iter::once(&*tlas));
        queue.submit(std::iter::once(encoder.finish()));
    }

    /// Build any BLAS whose geometry changed, and a TLAS from `instances`.
    ///
    /// The bottom level is rebuilt **only for geometry that changed** — see
    /// `pending_blas`. Reissuing every BLAS per frame was affordable with a
    /// handful of meshes and is not with a terrain's worth of chunks.
    /// Build the acceleration structures for this frame.
    ///
    /// `instances` is `(instance_buffer_index, vertex_offset, model, casts_shadow)`. The first
    /// field is Phase 24L's requirement: `instance_index` on an intersection is
    /// the TLAS *slot*, which is not the instance-buffer index — instances
    /// without a BLAS are skipped below, so the two drift apart the moment one
    /// mesh is missing. Carrying the real index in custom data makes
    /// `instances[hit.instance_custom_data]` exact, and lets a ray hit resolve
    /// through the same array the visibility buffer uses. Every instance keeps
    /// visibility bit 1 for GI/reflections; shadow rays select bit 0, which is
    /// present only on authored shadow casters.
    pub fn build(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        vertex_buffer: &wgpu::Buffer,
        index_buffer: &wgpu::Buffer,
        instances: &[(u32, u32, glam::Mat4, bool)],
    ) {
        if !self.supported {
            return;
        }
        let Some(tlas) = self.tlas.as_mut() else {
            return;
        };
        // TOWN-PERF: a static scene submits the same instances every frame;
        // re-encoding thousands of them cost ~1 ms of CPU for an identical
        // structure. Rebuilt when a BLAS changed or any instance differs.
        let signature = instance_signature(instances);
        if self.pending_blas.is_empty()
            && self.built == Some(signature)
            && self.bind_group.is_some()
        {
            return;
        }
        self.built = Some(signature);

        // ── Bottom level ────────────────────────────────────────────────────
        // A BLAS is described by offsets into the engine's single global
        // vertex and index pools rather than owning any memory of its own, so
        // rebuilding one is just re-reading the range it was registered with.
        let pending = std::mem::take(&mut self.pending_blas);
        let entries: Vec<wgpu::BlasBuildEntry> = pending
            .iter()
            .filter_map(|offset| self.blas.get(offset))
            .map(|mesh| wgpu::BlasBuildEntry {
                blas: &mesh.blas,
                geometry: wgpu::BlasGeometries::TriangleGeometries(vec![
                    wgpu::BlasTriangleGeometry {
                        size: &mesh.size,
                        vertex_buffer,
                        // Positions are the first 12 bytes of the 32-byte
                        // vertex, so the whole interleaved pool can be used
                        // directly — no separate position-only copy.
                        first_vertex: mesh.vertex_offset,
                        vertex_stride: std::mem::size_of::<somnium_asset::Vertex>() as u64,
                        index_buffer: Some(index_buffer),
                        first_index: Some(mesh.index_offset),
                        transform_buffer: None,
                        transform_buffer_offset: None,
                    },
                ]),
            })
            .collect();

        // ── Top level ───────────────────────────────────────────────────────
        // Slots are filled densely, by `count` rather than by the draw's index
        // in the queue. Those were the same number while every draw had a BLAS;
        // Phase 25A-2 put terrain chunks in the draw queue, and they have none
        // until 25B, so the two diverge the moment one is skipped.
        //
        // Writing at the queue index instead left holes and, worse, put live
        // instances beyond `count` — which the clear loop below then treats as
        // leftovers and wipes, or misses entirely on a shorter frame. The
        // symptom was not a missing shadow but an *unstable* one: two runs of
        // the same build had the terrain fully lit and fully shadowed, because
        // whether the helmet survived into the TLAS depended on how many
        // terrain chunks sorted ahead of it.
        let mut count = 0u32;
        let mut dropped = 0u32;
        for (instance_index, vertex_offset, model, casts_shadow) in instances.iter() {
            let Some(mesh) = self.blas.get(vertex_offset) else {
                continue;
            };
            if mesh.index_count == 0 {
                continue;
            }
            if count >= self.max_instances {
                dropped += 1;
                continue;
            }

            // Acceleration structures want a 3x4 row-major affine transform;
            // glam is column-major, so this is a transpose of the upper 3x4,
            // not a copy.
            let m = model.to_cols_array();
            let transform: [f32; 12] = [
                m[0], m[4], m[8], m[12], m[1], m[5], m[9], m[13], m[2], m[6], m[10], m[14],
            ];

            tlas[count as usize] = Some(wgpu::TlasInstance::new(
                &mesh.blas,
                transform,
                // Custom data carries the instance-buffer index, so a hit
                // resolves to geometry and material through the same array the
                // visibility buffer uses — one resolve path, not two.
                *instance_index,
                // Keep non-casters visible to GI and reflection intersections.
                // Shadow-only queries use mask 0x1; general queries use 0xff.
                0x2 | u8::from(*casts_shadow),
            ));
            count += 1;
        }

        // Clear any slot left over from a busier frame; a stale instance would
        // otherwise keep being traced against long after its object was gone.
        for slot in (count as usize)..(self.instance_count as usize) {
            tlas[slot] = None;
        }
        self.instance_count = count;
        self.overflowed = dropped > 0;
        if self.overflowed {
            tracing::warn!(
                dropped,
                cap = self.max_instances,
                kept = count,
                "TLAS instance cap overflow; ray-traced reflections will be rejected this frame"
            );
        }

        encoder.build_acceleration_structures(entries.iter(), std::iter::once(&*tlas));

        if self.bind_group.is_none() {
            if let Some(layout) = self.layout.as_ref() {
                self.bind_group = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("Raytrace BG"),
                    layout,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::AccelerationStructure(tlas),
                    }],
                }));
            }
        }
    }

    /// The scene's top-level structure, for passes that trace against it.
    pub fn tlas(&self) -> Option<&wgpu::Tlas> {
        self.tlas.as_ref()
    }

    pub fn instance_count(&self) -> u32 {
        self.instance_count
    }

    /// Whether `vertex_offset` has a bottom level: a draw without one never reaches the top level.
    #[must_use]
    pub fn has_blas(&self, vertex_offset: u32) -> bool {
        self.blas.contains_key(&vertex_offset)
    }

    pub fn overflowed(&self) -> bool {
        self.overflowed
    }
}

/// Ray-traced shadow, as the acceptance test for the structures above.
///
/// See the note at the top of `rt_debug.wgsl`: 24J is otherwise unverifiable,
/// because a correctly built acceleration structure and a silently broken one
/// look identical until something traces against them.
pub struct RtDebugPass {
    pipeline: Option<wgpu::ComputePipeline>,
    layout: Option<wgpu::BindGroupLayout>,
    params: Option<wgpu::Buffer>,
    bind: Option<wgpu::BindGroup>,
    pub enabled: bool,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct RtParams {
    inv_view_proj: [[f32; 4]; 4],
    sun_direction: [f32; 3],
    ray_bias: f32,
}

impl RtDebugPass {
    pub fn new(
        device: &wgpu::Device,
        shaders: &crate::shaders::Shaders,
        accel_layout: Option<&wgpu::BindGroupLayout>,
    ) -> Self {
        let Some(_) = accel_layout else {
            return Self {
                pipeline: None,
                layout: None,
                params: None,
                bind: None,
                enabled: false,
            };
        };

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("rt_debug.wgsl"),
            source: wgpu::ShaderSource::Wgsl(shaders.source_or_panic("rt_debug.wgsl").into()),
        });

        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("RT debug BGL"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::AccelerationStructure {
                        vertex_return: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Depth,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: wgpu::TextureFormat::Rgba16Float,
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("RT debug PL"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });

        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("RT debug"),
            layout: Some(&pl),
            module: &shader,
            entry_point: Some("main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });

        Self {
            pipeline: Some(pipeline),
            layout: Some(layout),
            params: Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("RT debug params"),
                size: std::mem::size_of::<RtParams>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })),
            bind: None,
            enabled: std::env::var("SOMNIUM_RT_DEBUG").as_deref() == Ok("1"),
        }
    }

    pub fn invalidate(&mut self) {
        self.bind = None;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        tlas: &wgpu::Tlas,
        depth_view: &wgpu::TextureView,
        out_view: &wgpu::TextureView,
        view_proj: glam::Mat4,
        sun_direction: glam::Vec3,
        width: u32,
        height: u32,
    ) {
        if !self.enabled {
            return;
        }
        let (Some(pipeline), Some(layout), Some(params)) = (
            self.pipeline.as_ref(),
            self.layout.as_ref(),
            self.params.as_ref(),
        ) else {
            return;
        };

        if self.bind.is_none() {
            self.bind = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("RT debug BG"),
                layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::AccelerationStructure(tlas),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(depth_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(out_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: params.as_entire_binding(),
                    },
                ],
            }));
        }
        let Some(bind) = self.bind.as_ref() else {
            return;
        };

        queue.write_buffer(
            params,
            0,
            bytemuck::bytes_of(&RtParams {
                inv_view_proj: view_proj.inverse().to_cols_array_2d(),
                sun_direction: sun_direction.normalize_or(glam::Vec3::Y).to_array(),
                // Metres. Large enough to clear the surface the ray starts on;
                // too small and every pixel shadows itself.
                ray_bias: 0.05,
            }),
        );

        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("RT debug"),
            timestamp_writes: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, bind, &[]);
        pass.dispatch_workgroups(width.div_ceil(8), height.div_ceil(8), 1);
    }
}
