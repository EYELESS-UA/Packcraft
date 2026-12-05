#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[macro_use]
mod i18n;
mod core;
mod fs;
mod shell;
mod ui;
mod worker;

/// Application icon (also embedded into the .exe by build.rs).
const ICON_ICO: &[u8] = include_bytes!("ICON.ico");

/// Pick the largest image of an .ico file and decode it for the window icon.
fn window_icon() -> Option<egui::IconData> {
    let ico = ICON_ICO;
    let count = u16::from_le_bytes([*ico.get(4)?, *ico.get(5)?]) as usize;
    let mut best: Option<(u32, &[u8])> = None;
    for i in 0..count {
        let e = ico.get(6 + i * 16..6 + i * 16 + 16)?;
        let w = if e[0] == 0 { 256 } else { e[0] as u32 };
        let size = u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as usize;
        let off = u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as usize;
        let data = ico.get(off..off + size)?;
        if best.is_none_or(|(bw, _)| w > bw) {
            best = Some((w, data));
        }
    }
    let (_, data) = best?;
    if data.starts_with(b"\x89PNG") {
        return eframe::icon_data::from_png_bytes(data).ok();
    }
    // BMP (DIB) entry: 32-bit BGRA, bottom-up, height doubled for the AND mask.
    let hdr = u32::from_le_bytes(data.get(0..4)?.try_into().ok()?) as usize;
    let w = i32::from_le_bytes(data.get(4..8)?.try_into().ok()?) as usize;
    let h = (i32::from_le_bytes(data.get(8..12)?.try_into().ok()?) / 2) as usize;
    let bpp = u16::from_le_bytes(data.get(14..16)?.try_into().ok()?);
    if bpp != 32 {
        return None;
    }
    let pixels = data.get(hdr..hdr + w * h * 4)?;
    let mut rgba = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let s = ((h - 1 - y) * w + x) * 4;
            let d = (y * w + x) * 4;
            rgba[d] = pixels[s + 2];
            rgba[d + 1] = pixels[s + 1];
            rgba[d + 2] = pixels[s];
            rgba[d + 3] = pixels[s + 3];
        }
    }
    Some(egui::IconData {
        rgba,
        width: w as u32,
        height: h as u32,
    })
}

fn main() -> eframe::Result {
    let start = match shell::parse_args(std::env::args_os().skip(1)) {
        shell::Cli::Register => std::process::exit(shell::register().is_err() as i32),
        shell::Cli::Unregister => std::process::exit(shell::unregister().is_err() as i32),
        // No arguments: plain launch, nothing to coalesce.
        shell::Cli::Run(None) => None,
        shell::Cli::Run(a) => match shell::coalesce(a) {
            Some(a) => Some(a),
            None => return Ok(()),
        },
    };
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("PackCraft")
        .with_app_id("PackCraft")
        .with_inner_size([1100.0, 700.0])
        .with_min_inner_size([640.0, 400.0])
        .with_drag_and_drop(true);
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(std::sync::Arc::new(icon));
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "PackCraft",
        options,
        Box::new(move |cc| Ok(Box::new(ui::PackCraftApp::new(cc, start)))),
    )
}
