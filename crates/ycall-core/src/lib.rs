//! Ycall control core: device identity, local settings/bookmarks, server pins
//! and the Server control session. This crate has no UI dependency.
pub mod connection;
mod fs;
pub mod identity;
mod pins;
pub mod settings;

pub use connection::{Connection, Options, Status, origin};
pub use identity::Identity;
pub use settings::{bookmark_id, bookmark_options, credentials, load_bookmarks, save_bookmark};
