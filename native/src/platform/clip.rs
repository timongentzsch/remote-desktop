//! What goes over the clipboard, on every system: text, or else an image as PNG. Where what was copied comes as
//! both, as a spreadsheet's cells do, the text is taken.

/// Longer texts and larger images are not passed on.
pub const TEXT_LIMIT: usize = 1 << 20;
pub const IMAGE_LIMIT: usize = 16 << 20;
/// The type an image goes by on the clipboards that name types, and to the client.
pub const PNG: &str = "image/png";

#[derive(Clone, Debug, PartialEq)]
pub enum Clip {
    Text(String),
    Image(Vec<u8>),
}

/// Receives what is newly on the desktop's clipboard.
pub type Copied = Box<dyn FnMut(Clip) + Send>;
