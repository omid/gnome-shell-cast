//! Casting to `UPnP`/DLNA media renderers: TVs, speakers, AV receivers.
//!
//! [`discovery`] finds them, [`renderer`] knows what they can do, and
//! [`session`] encodes the desktop ([`media`]), serves it ([`serve`]) and tells
//! the renderer over [`soap`] to play it.

pub mod discovery;
mod media;
mod renderer;
mod serve;
mod session;
mod soap;

pub use renderer::Renderer;
pub use session::run;
