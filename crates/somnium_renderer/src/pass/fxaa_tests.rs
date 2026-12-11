//! The edge anti-aliasing pass on a device: flat colour comes through untouched and a stair-stepped edge is softened.
use super::*;
#[path = "../../tests/support/gpu.rs"]
mod gpu;

#[test]
#[ignore = "Requires a graphics adapter; run for FXAA changes"]
fn a_stepped_edge_is_softened_and_flat_colour_is_left_alone() {
    let (device, queue) = gpu::device();
    let size = 64_u32;
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let mut pass = FxaaPass::new(&device, &crate::shaders::Shaders::new(), format, size, size);
    // White over black along a shallow diagonal: one step every four pixels.
    let edge = |x: u32| 20 + x / 4;
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let v = if y < edge(x) { 255 } else { 0 };
            pixels.extend_from_slice(&[v, v, v, 255]);
        }
    }
    let source = gpu::texture(&device, size, format, wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST);
    queue.write_texture(
        source.as_image_copy(),
        &pixels,
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(size * 4), rows_per_image: Some(size) },
        source.size(),
    );
    let view = source.create_view(&Default::default());
    pass.bind_group = FxaaPass::make_bind_group(&device, &pass.bind_group_layout, &view, &pass.sampler, &pass.params_buffer);
    pass.update(&queue, size, size);
    let target = gpu::texture(&device, size, format, wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC);
    let mut encoder = device.create_command_encoder(&Default::default());
    pass.record(&mut encoder, &target.create_view(&Default::default()));
    let out = gpu::read_rgba(&device, &queue, encoder, &target);
    let at = |x: u32, y: u32| out[((y * size + x) * 4) as usize];

    for y in 0..size {
        for x in 0..size {
            if (y as i32 - edge(x) as i32).abs() > 2 {
                assert_eq!(at(x, y), pixels[((y * size + x) * 4) as usize], "flat colour changed at {x},{y}");
            }
        }
    }
    let softened = (4..60).filter(|&x| (0..size).any(|y| (17..239).contains(&at(x, y)))).count();
    assert!(softened >= 50, "only {softened} of 56 columns have a softened pixel on the edge");
    // The first pixel of each white run sits at the step's end and takes the most of its neighbour.
    assert!(at(8, edge(8) - 1) < at(10, edge(10) - 1), "the step's end is not softer than its middle");
}
