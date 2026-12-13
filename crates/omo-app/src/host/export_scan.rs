//! Backwards-compatible app host facade for shared UI-free export recovery.

pub use omo_protocol::export::recovery::{
    ExportRecovery, ExportVerdict, is_saved, scan_export_dir,
};
