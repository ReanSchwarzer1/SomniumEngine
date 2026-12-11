//! brdf.wgsl's GGX, Smith, Schlick, Burley and micro-shadow terms were written afresh on 11 Dec 2026 from the
//! published papers (the file's old header said "Ported/Inspired by SpartanEngine"). The picture must not change, so
//! this runs the old text and the new text side by side on the GPU over a grid of inputs and requires them equal.
//! The old text lives here only, as the reference; it is not in any shipped shader.
#[allow(dead_code)]
#[path = "support/gpu.rs"]
mod gpu;

const OLD: &str = r#"
fn old_F_Schlick(f0: vec3<f32>, v_dot_h: f32) -> vec3<f32> {
    return f0 + (vec3<f32>(1.0) - f0) * pow(saturate(1.0 - v_dot_h), 5.0);
}
fn old_D_GGX(n_dot_h: f32, roughness: f32) -> f32 {
    let a = roughness * roughness;
    let a2 = a * a;
    let d = n_dot_h * n_dot_h * (a2 - 1.0) + 1.0;
    return a2 / (PI * d * d + FLT_MIN);
}
fn old_V_SmithGGX(n_dot_v: f32, n_dot_l: f32, roughness: f32) -> f32 {
    let a = roughness * roughness;
    let a2 = a * a;
    let ggxv = n_dot_l * sqrt(n_dot_v * n_dot_v * (1.0 - a2) + a2);
    let ggxl = n_dot_v * sqrt(n_dot_l * n_dot_l * (1.0 - a2) + a2);
    return 0.5 / max(ggxv + ggxl, FLT_MIN);
}
fn old_Diffuse_Burley(albedo: vec3<f32>, roughness: f32, n_dot_v: f32, n_dot_l: f32, v_dot_h: f32) -> vec3<f32> {
    let f90 = 0.5 + 2.0 * v_dot_h * v_dot_h * roughness;
    let light_scatter = 1.0 + (f90 - 1.0) * pow(1.0 - n_dot_l, 5.0);
    let view_scatter = 1.0 + (f90 - 1.0) * pow(1.0 - n_dot_v, 5.0);
    return albedo * (light_scatter * view_scatter * INV_PI);
}
fn old_micro_shadow(n_dot_l: f32, ao: f32, opacity: f32) -> f32 {
    let aperture = 2.0 * ao * ao;
    let shadowed = saturate(n_dot_l + aperture - 1.0);
    return mix(1.0, shadowed, opacity);
}
"#;

const STEPS: u32 = 17;
const OUTPUTS: usize = 10;

const KERNEL: &str = r#"
@group(0) @binding(0) var<storage, read_write> out: array<f32>;

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let n = STEPSu;
    let i = id.x;
    if i >= n * n * n * n { return; }
    let s = 1.0 / f32(n - 1u);
    let a = f32(i % n) * s;
    let b = f32((i / n) % n) * s;
    let c = f32((i / (n * n)) % n) * s;
    let r = f32(i / (n * n * n)) * s;
    let o = i * 10u;
    out[o + 0u] = old_D_GGX(a, r);
    out[o + 1u] = D_GGX(a, r);
    out[o + 2u] = old_V_SmithGGX(a, b, r);
    out[o + 3u] = V_SmithGGX(a, b, r);
    out[o + 4u] = old_F_Schlick(vec3<f32>(r, b, 1.0), a).x + old_F_Schlick(vec3<f32>(r, b, 1.0), a).y;
    out[o + 5u] = F_Schlick(vec3<f32>(r, b, 1.0), a).x + F_Schlick(vec3<f32>(r, b, 1.0), a).y;
    out[o + 6u] = old_Diffuse_Burley(vec3<f32>(1.0), r, a, b, c).x;
    out[o + 7u] = Diffuse_Burley(vec3<f32>(1.0), r, a, b, c).x;
    out[o + 8u] = old_micro_shadow(a, b, c);
    out[o + 9u] = micro_shadow(a, b, c);
}
"#;

#[test]
#[ignore = "Requires a graphics adapter; run for brdf.wgsl changes"]
fn the_rewritten_brdf_terms_equal_the_old_ones_over_a_grid() {
    let source = format!(
        "{}\n{}\n{}",
        include_str!("../src/shaders/brdf.wgsl"),
        OLD,
        KERNEL.replace("STEPS", &STEPS.to_string())
    );
    let (device, queue) = gpu::device();
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("brdf old vs new"),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: None,
        layout: None,
        module: &module,
        entry_point: Some("main"),
        compilation_options: Default::default(),
        cache: None,
    });
    let count = STEPS.pow(4) as usize;
    let size = (count * OUTPUTS * 4) as u64;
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
        entries: &[wgpu::BindGroupEntry { binding: 0, resource: storage.as_entire_binding() }],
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
    let values: Vec<f32> = mapped.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();

    let names = ["D_GGX", "V_SmithGGX", "F_Schlick", "Diffuse_Burley", "micro_shadow"];
    let mut worst = [0.0_f32; 5];
    for t in 0..count {
        for (k, name) in names.iter().enumerate() {
            let old = values[t * OUTPUTS + 2 * k];
            let new = values[t * OUTPUTS + 2 * k + 1];
            assert!(old.is_finite() == new.is_finite(), "{name}: finiteness differs at grid point {t}: {old} vs {new}");
            let rel = (old - new).abs() / old.abs().max(1.0);
            worst[k] = worst[k].max(rel);
            assert!(rel <= 1e-5, "{name}: old {old} new {new} at grid point {t} (relative {rel})");
        }
    }
    for (name, w) in names.iter().zip(worst) {
        println!("{name}: largest difference {w:e} (relative, floor 1) over {count} grid points");
    }
}
