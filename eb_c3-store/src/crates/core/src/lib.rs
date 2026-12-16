//! c3-store core. Pure logic first (testable without network), IO behind small traits.
pub mod image;
pub mod curl;
pub mod registry;
pub mod docker;
pub mod model;
pub mod cycle;
pub mod tray;
pub mod notify;
