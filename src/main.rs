#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod browser;
mod config;
mod http;
mod icons;
mod manager;
mod ops;
mod s3;
mod theme;
mod update;

use eframe::egui;

/// Release builds have no console, so record panics to a log file next to the
/// executable (falls back to %TEMP%) and tell the user where it is.
fn install_panic_logger() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info); // still print to the console in debug builds
        let report = format!(
            "[{}] s3surfer {} panicked on thread '{}'\n{info}\n\nBacktrace:\n{}\n\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            env!("CARGO_PKG_VERSION"),
            std::thread::current().name().unwrap_or("<unnamed>"),
            std::backtrace::Backtrace::force_capture(),
        );
        let dirs = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf()));
        let mut written = None;
        for dir in dirs.into_iter().chain([std::env::temp_dir()]) {
            let path = dir.join("s3surfer-crash.log");
            let ok = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut f| std::io::Write::write_all(&mut f, report.as_bytes()))
                .is_ok();
            if ok {
                written = Some(path);
                break;
            }
        }
        let where_ = written.map(|p| p.display().to_string()).unwrap_or_else(|| "(could not write log)".into());
        let _ = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title("S3 Surfer crashed")
            .set_description(format!("{info}\n\nDetails were written to:\n{where_}"))
            .show();
    }));
}

fn main() -> eframe::Result {
    install_panic_logger();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("S3 Surfer")
            .with_decorations(false)
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([900.0, 520.0])
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon-256.png"))
                    .expect("embedded icon is a valid PNG"),
            ),
        ..Default::default()
    };
    eframe::run_native("S3 Surfer", options, Box::new(|cc| Ok(Box::new(app::App::new(cc)))))
}
