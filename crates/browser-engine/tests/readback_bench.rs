//! P1.5 readback research prototype (ignored benchmark).
//!
//! Measures three ways to move the Servo framebuffer to CPU on the current
//! macOS `SoftwareRenderingContext` (CGL, IOSurface-backed):
//!
//! 1. `read_to_image` — the production path: `glReadPixels` into a fresh
//!    `Vec`, then a full-frame `clone` and a per-row vertical flip.
//! 2. `read_pixels` into a reused buffer — synchronous `glReadPixels`, no
//!    clone, no flip.
//! 3. PBO + fence — issue `glReadPixels` into a pixel-pack buffer, fence it,
//!    and map/copy one iteration later (double-buffered).
//!
//! The surface is empty (no Servo paint), but the GPU→CPU transfer and the
//! userspace copies scale with the buffer, which is what this compares.
//!
//! ```text
//! cargo test -p browser-engine --release --test readback_bench -- --ignored --nocapture
//! ```
//!
//! Research only; nothing here is wired into production.

use gleam::gl::GLsync;
use glow::HasContext;
use servo::{DeviceIntRect, RenderingContext, SoftwareRenderingContext};
use std::time::Instant;
use winit::dpi::PhysicalSize;

const SIZES: [(u32, u32, &str); 3] = [
    (2304, 1296, "3 MP cap"),
    (2560, 1440, "1440p"),
    (5120, 2880, "5K"),
];

fn stats(mut v: Vec<u128>) -> (f64, f64) {
    v.sort_unstable();
    let p50 = v[v.len() / 2] as f64 / 1000.0;
    let mean = v.iter().sum::<u128>() as f64 / v.len() as f64 / 1000.0;
    (mean, p50)
}

fn probe(w: u32, h: u32, label: &str) {
    let size = PhysicalSize::new(w, h);
    let ctx = match SoftwareRenderingContext::new(size) {
        Ok(ctx) => ctx,
        Err(err) => {
            eprintln!("{label} {w}x{h}: cannot create context: {err:?}");
            return;
        }
    };
    if let Err(err) = ctx.make_current() {
        eprintln!("{label} {w}x{h}: make_current failed: {err:?}");
        return;
    }
    ctx.prepare_for_rendering();
    let glow_gl = ctx.glow_gl_api();
    let gl = ctx.gleam_gl_api();
    let bytes = (w as usize) * (h as usize) * 4;

    let renderer = unsafe { glow_gl.get_parameter_string(glow::RENDERER) };
    let version = unsafe { glow_gl.get_parameter_string(glow::VERSION) };
    let supported = glow_gl.supported_extensions();
    let pbo_adv = supported.contains("GL_ARB_pixel_buffer_object");
    let fence_adv = supported.contains("GL_ARB_sync");
    // PBO (GL 2.1) and fence sync (GL 3.2) are core on a 4.1 context even when
    // not listed, so probe the PBO path directly below.
    eprintln!(
        "{label} {w}x{h} ({:.1} MiB): renderer={renderer:?} version={version:?} PBO_ext={pbo_adv} fence_ext={fence_adv}",
        bytes as f64 / (1024.0 * 1024.0)
    );

    let rect = DeviceIntRect::new(
        euclid::Point2D::new(0, 0),
        euclid::Point2D::new(w as i32, h as i32),
    );

    // The surface is uninitialized before the first paint; clear it so the
    // driver has a defined buffer to read.
    unsafe {
        gl.clear_color(0.1, 0.2, 0.3, 1.0);
        gl.clear(glow::COLOR_BUFFER_BIT);
        gl.flush();
    }

    // Warm up.
    for _ in 0..3 {
        let _ = ctx.read_to_image(rect);
    }

    // 1. Production path (readPixels + clone + flip).
    eprintln!("  measuring read_to_image…");
    let n = 10;
    let mut a = Vec::with_capacity(n);
    for i in 0..n {
        let started = Instant::now();
        let _ = ctx.read_to_image(rect);
        a.push(started.elapsed().as_micros());
        if i % 3 == 0 {
            eprintln!("    read_to_image iter {i}");
        }
    }
    let (a_mean, a_p50) = stats(a);

    // 2. Synchronous into a reused buffer (no clone, no flip). Uses the same
    // gleam loader as the production `read_to_image`.
    ctx.prepare_for_rendering();
    let mut buf = vec![0u8; bytes];
    let mut b = Vec::with_capacity(n);
    for _ in 0..n {
        let started = Instant::now();
        gl.read_pixels_into_buffer(
            0,
            0,
            w as i32,
            h as i32,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            &mut buf,
        );
        b.push(started.elapsed().as_micros());
    }
    let (b_mean, b_p50) = stats(b);

    // 3. Double-buffered PBO + fence. PBO and fence are core GL, so attempt
    // them directly and report a null map instead of trusting the extension
    // string.
    let mut pbo_stats: Option<(f64, f64, f64)> = None;
    {
        ctx.prepare_for_rendering();
        let pbos = gl.gen_buffers(2);
        for p in &pbos {
            gl.bind_buffer(glow::PIXEL_PACK_BUFFER, *p);
            gl.buffer_data_untyped(
                glow::PIXEL_PACK_BUFFER,
                bytes as isize,
                std::ptr::null(),
                glow::STREAM_READ,
            );
        }
        gl.bind_buffer(glow::PIXEL_PACK_BUFFER, 0);
        if pbos.len() == 2 {
            let mut pending: Option<(u32, GLsync, Instant)> = None;
            let mut c = Vec::with_capacity(n);
            let mut waits = Vec::with_capacity(n);
            let mut mapped = 0usize;
            for i in 0..n {
                // Reap the previous transfer.
                if let Some((p, fence, issued)) = pending.take() {
                    let wait_started = Instant::now();
                    gl.client_wait_sync(fence, glow::SYNC_FLUSH_COMMANDS_BIT, 1_000_000_000);
                    waits.push(wait_started.elapsed().as_micros());
                    gl.bind_buffer(glow::PIXEL_PACK_BUFFER, p);
                    let ptr = gl.map_buffer_range(
                        glow::PIXEL_PACK_BUFFER,
                        0,
                        bytes as isize,
                        glow::MAP_READ_BIT,
                    );
                    if !ptr.is_null() {
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                ptr as *const u8,
                                buf.as_mut_ptr(),
                                bytes,
                            );
                        }
                        gl.unmap_buffer(glow::PIXEL_PACK_BUFFER);
                        mapped += 1;
                    }
                    gl.delete_sync(fence);
                    c.push(issued.elapsed().as_micros());
                }
                // Issue the next transfer into the other PBO.
                let p = pbos[i % 2];
                gl.bind_buffer(glow::PIXEL_PACK_BUFFER, p);
                unsafe {
                    gl.read_pixels_into_pbo(
                        0,
                        0,
                        w as i32,
                        h as i32,
                        glow::RGBA,
                        glow::UNSIGNED_BYTE,
                    );
                }
                gl.bind_buffer(glow::PIXEL_PACK_BUFFER, 0);
                let fence = gl.fence_sync(glow::SYNC_GPU_COMMANDS_COMPLETE, 0);
                gl.flush();
                pending = Some((p, fence, Instant::now()));
            }
            if let Some((_, fence, _)) = pending.take() {
                gl.client_wait_sync(fence, glow::SYNC_FLUSH_COMMANDS_BIT, 1_000_000_000);
                gl.delete_sync(fence);
            }
            gl.delete_buffers(&pbos);
            let (c_mean, c_p50) = stats(c);
            let wait_mean = waits.iter().sum::<u128>() as f64 / waits.len() as f64 / 1000.0;
            if mapped > 0 {
                pbo_stats = Some((c_mean, c_p50, wait_mean));
            } else {
                eprintln!("  PBO+fence: map failed for every frame — unsupported");
            }
        }
    }

    eprintln!(
        "  read_to_image (clone+flip): mean {a_mean:.2} ms p50 {a_p50:.2} ms\n  \
         read_pixels into buffer:    mean {b_mean:.2} ms p50 {b_p50:.2} ms  (saves {:.2} ms)\n  \
         PBO+fence (double buffered): mean {:.2} ms p50 {:.2} ms, fence wait {:.2} ms",
        a_mean - b_mean,
        pbo_stats.map(|s| s.0).unwrap_or(f64::NAN),
        pbo_stats.map(|s| s.1).unwrap_or(f64::NAN),
        pbo_stats.map(|s| s.2).unwrap_or(f64::NAN),
    );
}

#[test]
#[ignore = "research benchmark: needs a GL context (run with --ignored --nocapture)"]
fn readback_paths() {
    // One context per process is the stable mode on the Metal-backed GL
    // driver (the agent session can crash on repeated context creation).
    // `RB_READBACK_SIZE=2304x1296` selects a single size.
    let selected = std::env::var("RB_READBACK_SIZE").ok();
    for (w, h, label) in SIZES {
        let key = format!("{w}x{h}");
        if selected.as_deref().is_some_and(|s| s != key) {
            continue;
        }
        probe(w, h, label);
    }
}

/// Verify the production readback replacement matches Servo's
/// `read_to_image` byte for byte: same RGBA order, same vertical orientation.
/// Draws asymmetric horizontal bands (scissor + clear), so a missing or wrong
/// flip would fail.
#[test]
#[ignore = "needs a GL context (run with --ignored --nocapture)"]
fn readback_parity_with_read_to_image() {
    let (w, h) = (64u32, 48u32);
    let size = PhysicalSize::new(w, h);
    let ctx = match SoftwareRenderingContext::new(size) {
        Ok(ctx) => ctx,
        Err(err) => {
            eprintln!("cannot create context: {err:?}");
            return;
        }
    };
    ctx.make_current().expect("make_current");
    ctx.prepare_for_rendering();
    let gl = ctx.glow_gl_api();

    unsafe {
        gl.enable(glow::SCISSOR_TEST);
        for band in 0..h as i32 {
            let t = band as f32 / h as f32;
            gl.scissor(0, band, w as i32, 1);
            gl.clear_color(t, 1.0 - t, (t * 7.0) % 1.0, 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
        }
        gl.disable(glow::SCISSOR_TEST);
    }

    let rect = DeviceIntRect::new(
        euclid::Point2D::new(0, 0),
        euclid::Point2D::new(w as i32, h as i32),
    );
    let reference = ctx.read_to_image(rect).expect("read_to_image").into_raw();

    ctx.prepare_for_rendering();
    let gleam = ctx.gleam_gl_api();
    let stride = w as usize * 4;
    let mut buf = vec![0u8; stride * h as usize];
    gleam.read_pixels_into_buffer(
        0,
        0,
        w as i32,
        h as i32,
        glow::RGBA,
        glow::UNSIGNED_BYTE,
        &mut buf,
    );
    browser_engine::flip_rows_in_place(&mut buf, stride, h as usize);

    assert_eq!(buf.len(), reference.len());
    let first_diff = buf
        .iter()
        .zip(&reference)
        .position(|(a, b)| a != b);
    assert_eq!(
        first_diff, None,
        "readback differs from read_to_image at byte {first_diff:?}"
    );
    // Sanity: the image is not a single flat color, so the parity check has
    // real orientation content.
    assert!(reference.chunks(4).any(|p| p != &reference[0..4]));
}
