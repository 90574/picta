mod asset;
pub mod dsl;
mod engine;
pub mod font;
mod icon;
mod layout;
pub mod mcp;
pub mod oracle;
pub mod probe;
pub mod qr;
pub mod render;
pub mod workflow;

pub use dsl::parse_size_or_preset;
pub use engine::{
    execute_dsl, execute_dsl_pixmap, execute_single_page_pixmap, execute_tweak, roll_up_status,
    save_contact_sheet, RunOptions,
};
pub use font::FontCtx;
pub use mcp::serve_stdio as serve_mcp_stdio;
pub use probe::probe_image_with_scaffold;
pub use workflow::{load_data_rows, preprocess_pages, TweakOp};
