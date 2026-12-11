//! auto_exposure.wgsl's metering weight was written afresh on 11 Dec 2026 as `metering_weight` (the old inline code
//! said "Weighted metering, after Spartan's `auto_exposure.hlsl`"). The picture and the exposure must not change, so
//! this runs the old text and the shipped function side by side on the GPU and requires the weight, and the integer
//! count the histogram actually adds, to be equal. The old text lives here only, as the reference.
#[allow(dead_code)]
#[path = "support/gpu.rs"]
mod gpu;

const OLD: &str = r#"
fn old_weight(gid: vec2<u32>, dims: vec2<u32>, lum: f32, start_nits: f32, end_nits: f32) -> f32 {
    let uv = vec2<f32>(gid.xy) / vec2<f32>(dims) * 2.0 - 1.0;
    let centre_weight = mix(0.15, 1.0, exp(-dot(uv, uv) * 1.5));
    let highlight = 1.0 - smoothstep(start_nits, end_nits, lum);
    let weight = centre_weight * mix(0.25, 1.0, highlight);
    return weight;
}
"#;

/// Frame sizes x knee pairs x luminances x 65 x 65 pixel positions.
const SIZES: u32 = 3;
const KNEES: u32 = 2;
const LUMS: u32 = 40;
const STEPS: u32 = 65;

const KERNEL: &str = r#"
@group(0) @binding(7) var<storage, read_write> out: array<u32>;

@compute @workgroup_size(64)
fn weight_main(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = id.x;
    if i >= SIZESu * KNEESu * LUMSu * STEPSu * STEPSu { return; }
    let sizes = array<vec2<u32>, 3>(vec2<u32>(1920u, 1080u), vec2<u32>(1280u, 720u), vec2<u32>(1366u, 767u));
    let knees = array<vec2<f32>, 2>(vec2<f32>(8000.0, 40000.0), vec2<f32>(100.0, 1000.0));
    let px = i % STEPSu;
    let py = (i / STEPSu) % STEPSu;
    let l = (i / (STEPSu * STEPSu)) % LUMSu;
    let k = (i / (STEPSu * STEPSu * LUMSu)) % KNEESu;
    let s = i / (STEPSu * STEPSu * LUMSu * KNEESu);
    let dims = sizes[s];
    let pixel = vec2<u32>(px * (dims.x - 1u) / (STEPSu - 1u), py * (dims.y - 1u) / (STEPSu - 1u));
    let knee = knees[k];
    // 1e-3 to 1e6 cd/m2 in log steps, with the two knees themselves in the list.
    var lum = exp2(-10.0 + f32(l) * 30.0 / f32(LUMSu - 3u));
    if l == LUMSu - 2u { lum = knee.x; }
    if l == LUMSu - 1u { lum = knee.y; }
    let w_old = old_weight(pixel, dims, lum, knee.x, knee.y);
    let w_new = metering_weight(pixel, dims, lum, knee.x, knee.y);
    let o = i * 4u;
    out[o + 0u] = bitcast<u32>(w_old);
    out[o + 1u] = bitcast<u32>(w_new);
    out[o + 2u] = u32(w_old * 64.0);
    out[o + 3u] = u32(w_new * 64.0);
}
"#;

#[test]
#[ignore = "Requires a graphics adapter; run for auto_exposure.wgsl changes"]
fn the_rewritten_metering_weight_equals_the_old_one() {
    let kernel = KERNEL
        .replace("SIZESu", &format!("{SIZES}u"))
        .replace("KNEESu", &format!("{KNEES}u"))
        .replace("LUMSu", &format!("{LUMS}u"))
        .replace("STEPSu", &format!("{STEPS}u"));
    let source = format!("{}\n{}\n{}", include_str!("../src/shaders/auto_exposure.wgsl"), OLD, kernel);
    let (device, queue) = gpu::device();
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("auto exposure weight old vs new"),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: None,
        layout: None,
        module: &module,
        entry_point: Some("weight_main"),
        compilation_options: Default::default(),
        cache: None,
    });
    let count = (SIZES * KNEES * LUMS * STEPS * STEPS) as usize;
    let size = (count * 4 * 4) as u64;
    let storage = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[wgpu::BindGroupEntry { binding: 7, resource: storage.as_entire_binding() }],
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_compute_pass(&Default::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.dispatch_workgroups((count as u32).div_ceil(64), 1, 1);
    }
    encoder.copy_buffer_to_buffer(&storage, 0, &readback, 0, size);
    queue.submit([encoder.finish()]);
    let (send, recv) = std::sync::mpsc::channel();
    readback.slice(..).map_async(wgpu::MapMode::Read, move |r| send.send(r).unwrap());
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    recv.recv().unwrap().unwrap();
    let mapped = readback.slice(..).get_mapped_range().unwrap();
    let v: Vec<u32> = mapped.chunks_exact(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();

    let (mut worst, mut bit_equal, mut lowest) = (0.0_f32, 0usize, f32::MAX);
    for t in 0..count {
        let (old, new) = (f32::from_bits(v[t * 4]), f32::from_bits(v[t * 4 + 1]));
        assert!(old.is_finite() && new.is_finite(), "not finite at grid point {t}: {old} vs {new}");
        let rel = (old - new).abs() / old.abs().max(1e-3);
        worst = worst.max(rel);
        lowest = lowest.min(new);
        bit_equal += usize::from(old.to_bits() == new.to_bits());
        assert!(rel <= 1e-6, "weight: old {old} new {new} at grid point {t} (relative {rel})");
        assert_eq!(v[t * 4 + 2], v[t * 4 + 3], "the histogram count differs at grid point {t}: old {old} new {new}");
    }
    assert!(lowest > 0.03 && lowest < 0.05, "the grid never reached a dim corner glint (lowest weight {lowest})");
    println!("metering weight over {count} grid points: largest relative difference {worst:e}, bit-equal {bit_equal}, histogram counts all equal, lowest weight {lowest}");
}
