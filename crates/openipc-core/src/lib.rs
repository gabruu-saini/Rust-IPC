pub mod discovery;
pub mod entities;
pub mod error;
pub mod events;
pub mod majestic;
pub mod onvif;
pub mod recording;
pub mod snapshots;
pub mod ssh;
pub mod status;
pub mod traits;
pub mod video;

pub use error::{CoreError, CoreResult};

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
