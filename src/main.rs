//! Nicord — desktop Discord scheduled sender (webhook or your own account).
//! Entry point: native eframe/egui window, no React / Electron / WebView.
//!
//! The real startup logic lives in the library (`nicord::run`); this
//! binary is only a thin wrapper so integration tests can
//! `use nicord::...` (see `src/lib.rs`).

fn main() -> eframe::Result<()> {
    nicord::run()
}
