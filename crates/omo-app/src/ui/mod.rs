//! The M0 NSH workbench and its bounded shell panels.

#[cfg(feature = "map-cef")]
pub mod map_cef;

mod dialogs;
mod map_controls;
mod map_view;
mod plot_view;
mod project_ctl;
mod series_panel;
mod sql_view;
mod stations_view;
mod table_view;
mod tasks_view;
mod window_control;
mod workspace;

pub use workspace::root;
