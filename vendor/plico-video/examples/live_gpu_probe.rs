//! End-to-end probe for the bounded live stream and external GPU surface.

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use plico_renderer::{GpuContext, PaintContext, Widget};
    use plico_live_mpv::{GpuPlayer, LiveFormat, PlayerOptions, PushResult};
    use plico_wgpu::Renderer;
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    let input = std::env::args()
        .nth(1)
        .ok_or("usage: live_gpu_probe <annex-b-h264-file>")?;
    let encoded = std::fs::read(input)?;
    let (width, height) = (640_u32, 360_u32);
    let mut renderer = pollster::block_on(Renderer::new())?;
    let gpu = renderer.external_gpu_context();
    let adapter = gpu.adapter.clone();
    let (player, mut surface) = GpuPlayer::with_options(PlayerOptions {
        width,
        height,
        muted: true,
        ..Default::default()
    })?;
    surface.set_wake_callback(Arc::new(|| {}));
    surface.set_gpu_context(Some(GpuContext::new("wgpu", gpu)));
    let stream = player.open_live(LiveFormat::H264)?;
    std::thread::spawn(move || {
        for (index, chunk) in encoded.chunks(16 * 1024).enumerate() {
            if stream.push(chunk.to_vec(), index == 0) != PushResult::Queued {
                break;
            }
            std::thread::sleep(Duration::from_millis(4));
        }
    });

    let deadline = Instant::now() + Duration::from_secs(8);
    let mut pixels = Vec::new();
    while Instant::now() < deadline {
        surface.poll_async_changes();
        if player.snapshot().frames >= 3 {
            let mut text = plico_renderer::TextContext::new();
            let mut paint = PaintContext::new(width as f32, height as f32, 1., &mut text);
            surface.paint(&mut paint);
            pixels =
                renderer.render_scene(&paint.finish(), [width, height], [0., 0., 0., 1.], false)?;
            break;
        }
        std::thread::sleep(Duration::from_millis(4));
    }

    let snapshot = player.snapshot();
    let lit = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| pixel[0] > 8 || pixel[1] > 8 || pixel[2] > 8)
        .count();
    if snapshot.frames < 3 || lit < width as usize * height as usize / 100 {
        return Err(format!(
            "live GPU video produced {} frames and {lit} lit pixels: {:?}",
            snapshot.frames, snapshot.error
        )
        .into());
    }
    println!(
        "PASS: {} live frames composed through Plico on {} ({:?}), hwdec={:?}; {lit} lit pixels",
        snapshot.frames, adapter.name, adapter.backend, snapshot.hwdec
    );
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    Err("live GPU probe currently implements the Linux EGL/GLES path only".into())
}
