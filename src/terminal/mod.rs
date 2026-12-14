//! Terminal emulation, framebuffer and display diffing.

pub mod cell;
pub mod complete;
pub mod display;
pub mod emulator;
pub mod framebuffer;
pub mod kitty;

pub use complete::Complete;
pub use display::Display;
pub use framebuffer::Framebuffer;
