//! Keel in a browser, served by `keel-daemon --web` (see README.md here for why this is a
//! purpose-built egui app rather than keel-app compiled to wasm). It talks only to the
//! daemon's `/rpc` WebSocket on its own origin, authenticating with the daemon token as
//! the first message; the token is typed in (never read from the address) and kept in
//! `localStorage` only when "remember on this device" is ticked.
//!
//! The connection state machine, the address guard, the layout breakpoint, the gestures,
//! the share-sheet flow, what a library change reads again and the display helpers build
//! and are tested on every target; the UI and the browser glue only on wasm32.

/// keel-core's filter chips (Task 57), shared by path: the same terms the daemon's
/// `search` parses.
#[path = "../../keel-core/src/chips.rs"]
pub mod chips;
pub mod conn;
pub mod gesture;
pub mod guard;
pub mod layout;
pub mod refresh;
pub mod share;
/// keel-api's parameter and result types, shared by path: keel-api itself (keel-core,
/// SQLite, tokio's network stack) does not build for wasm32.
#[path = "../../keel-api/src/types.rs"]
pub mod types;
pub mod util;

#[cfg(target_arch = "wasm32")]
mod app;
/// keel-app's filter chip row, shared by path.
#[cfg(target_arch = "wasm32")]
#[path = "../../keel-app/src/chip_row.rs"]
mod chip_row;
/// `crate::i18n::tr` for the shared chip row: the web client keeps keel-app's English.
#[cfg(target_arch = "wasm32")]
mod i18n {
    pub fn tr(key: &str) -> &str {
        match key {
            "chip_row.contents_on_tip" => {
                "Words also match the text inside documents. Off adds contents:off"
            }
            "chip_row.contents_off_tip" => {
                "Names only (contents:off). On searches the text inside documents too"
            }
            "chip_row.ext_name" => "Type: another extension",
            "chip_row.ext_tip" => "Type an extension and press Enter: ext:<extension>",
            _ => key,
        }
    }
}
/// `window.__keel` for tests/web-e2e: only with the `e2e` feature and `?e2e=1`.
#[cfg(all(target_arch = "wasm32", feature = "e2e"))]
mod e2e;
/// keel-app's fonts, shared by path: Hack fills in the arrows and symbols egui's interface
/// font lacks, in the daemon's messages too ("Settings \u{2192} Devices").
#[cfg(target_arch = "wasm32")]
#[path = "../../keel-app/src/fonts.rs"]
mod fonts;
#[cfg(target_arch = "wasm32")]
mod web;
