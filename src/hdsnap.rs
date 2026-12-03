// 无窗口离屏渲染：把界面画到内存位图，便于后台验证而不弹窗
use std::rc::Rc;
use std::time::{Duration, Instant};

use i_slint_core::graphics::Rgb8Pixel;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, PhysicalSize};

use crate::MainWindow;

const W: usize = 1120;
const H: usize = 780;

pub struct Headless {
    window: Rc<MinimalSoftwareWindow>,
}

struct Plat(Rc<MinimalSoftwareWindow>);

impl Platform for Plat {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

pub fn install() -> Result<Headless, slint::PlatformError> {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    if slint::platform::set_platform(Box::new(Plat(window.clone()))).is_err() {
        return Err(slint::PlatformError::Other("platform already set".into()));
    }
    Ok(Headless { window })
}

fn pump(ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(16));
    }
}

fn click(h: &Headless, x: f32, y: f32) {
    let pos = LogicalPosition::new(x, y);
    h.window.window().dispatch_event(WindowEvent::PointerMoved { position: pos });
    pump(40);
    h.window.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Left,
    });
    pump(60);
    h.window.window().dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button: PointerEventButton::Left,
    });
    pump(120);
}

fn hover(h: &Headless, x: f32, y: f32) {
    h.window
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position: LogicalPosition::new(x, y) });
}

fn write_bmp(path: &str, buf: &[Rgb8Pixel], w: usize, h: usize) {
    let row = w * 3;
    let pad = (4 - row % 4) % 4;
    let data_len = (row + pad) * h;
    let file_len = 54 + data_len;
    let mut out = Vec::with_capacity(file_len);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_len as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(data_len as u32).to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..h).rev() {
        for x in 0..w {
            let p = buf[y * w + x];
            out.push(p.b);
            out.push(p.g);
            out.push(p.r);
        }
        for _ in 0..pad {
            out.push(0);
        }
    }
    let _ = std::fs::write(path, out);
}

fn shot(ui: &MainWindow, h: &Headless, path: &str) {
    ui.window().request_redraw();
    pump(120);
    let mut buf = vec![Rgb8Pixel::default(); W * H];
    h.window.draw_if_needed(|r| {
        r.render(&mut buf, W);
    });
    write_bmp(path, &buf, W, H);
}

pub fn run(ui: &MainWindow, h: &Headless, out: &str) -> Result<(), slint::PlatformError> {
    h.window.set_size(PhysicalSize::new(W as u32, H as u32));
    ui.show()?;
    pump(150);

    pump(3200);
    shot(ui, h, &format!("{}/01_monitor.bmp", out));

    click(h, 148.0, 193.0);
    pump(300);
    shot(ui, h, &format!("{}/02_class.bmp", out));

    click(h, 38.0, 230.0);
    pump(6500);
    shot(ui, h, &format!("{}/03_class_data.bmp", out));

    click(h, 335.0, 193.0);
    pump(300);
    click(h, 38.0, 230.0);
    pump(4500);
    shot(ui, h, &format!("{}/04_threads.bmp", out));

    click(h, 150.0, 241.0);
    pump(300);
    shot(ui, h, &format!("{}/04_threads_runnable.bmp", out));
    click(h, 150.0, 241.0);
    pump(300);

    for (i, y) in [244u32, 256, 268, 280, 292, 304, 322, 352, 392, 432, 482, 532].iter().enumerate() {
        hover(h, 92.0, *y as f32);
        pump(160);
        shot(ui, h, &format!("{}/h{:02}_{}.bmp", out, i, y));
    }

    click(h, 92.0, 302.0);
    pump(600);
    shot(ui, h, &format!("{}/05_stack.bmp", out));

    click(h, 260.0, 193.0);
    pump(300);
    shot(ui, h, &format!("{}/06_alloc.bmp", out));

    click(h, 558.0, 193.0);
    pump(4000);
    shot(ui, h, &format!("{}/07_gc.bmp", out));
    click(h, 140.0, 241.0);
    pump(12000);
    shot(ui, h, &format!("{}/08_gc_activity.bmp", out));

    Ok(())
}
