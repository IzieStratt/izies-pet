//! Pillow-compatible drawing and resampling primitives, used for the health chart. A separate crate so the release
//! profile can optimise it for speed while the rest of the bot is built for size.
pub mod imaging;
