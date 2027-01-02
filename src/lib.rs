mod asset;
pub mod dsl;
mod engine;
pub mod font;
mod icon;
mod layout;
pub mod mcp;
pub mod motion;
pub mod oracle;
pub mod probe;
pub mod qr;
pub mod render;
pub mod workflow;

pub use dsl::parse_size_or_preset;
pub use engine::{
    execute_dsl, execute_dsl_pixmap, execute_single_page_pixmap, execute_tweak,
    prepare_page_layout, render_resolved_fast, render_resolved_with_oracle, roll_up_status,
    save_contact_sheet, RunOptions,
};
pub use font::FontCtx;
pub use mcp::serve_stdio as serve_mcp_stdio;
pub use motion::{
    export_timeline, is_timeline_dsl, parse_timeline, render_timeline_at,
    render_timeline_storyboard, AnimateOptions,
};
pub use probe::probe_image_with_scaffold;
pub use workflow::{load_data_rows, preprocess_pages, TweakOp};
