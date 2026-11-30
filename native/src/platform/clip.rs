//! What goes over the clipboard, on every system: files, text, or an image as PNG, in that order where what was
//! copied comes as several: a file manager offers its files' paths as text too, and a spreadsheet's cells a
//! picture of themselves.

/// Longer texts and larger images are not passed on.
pub const TEXT_LIMIT: usize = 1 << 20;
pub const IMAGE_LIMIT: usize = 16 << 20;
/// The type an image goes by on the clipboards that name types, and to the client.
pub const PNG: &str = "image/png";

#[derive(Clone, Debug, PartialEq)]
pub enum Clip {
    Text(String),
    Image(Vec<u8>),
    /// Files on the host: offered to the client, which may download them, and what it uploaded, to be pasted.
    Files(Vec<std::path::PathBuf>),
}

/// Receives what is newly on the desktop's clipboard.
pub type Copied = Box<dyn FnMut(Clip) + Send>;
