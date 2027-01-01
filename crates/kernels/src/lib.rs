//! Generated code that several parts need, and everything around it that checks what goes in and out. It knows nothing about queries or file formats.

pub mod bloom;
pub mod cached;
pub mod compress;
pub mod decompress;
pub mod generate;
pub mod pick;
pub mod snappy;
pub mod unpack;
pub mod zstd;

pub use generate::copy::TEXT_DECODE_SLACK;

/// Bytes that must be readable after data, also if it was decompressed. The pipeline reads up to the end of a step, and kernels that decode values always take 8 of
/// them. Snappy and zstd need 64 bytes.
pub const PADDING: usize = 192;

/// About how much to decompress at first if probably only the start of something is needed. After that, it's as much as there is already, so
/// there are only a few steps. If all of it is needed in the end, that takes up to 4% longer than without them.
pub const FIRST_STEP: usize = 32 << 10;

/// Part of something after decompressing it.
pub enum Piece<'a> {
    /// It wasn't compressed, so it's still where it was.
    InPlace(&'a [u8]),
    /// It comes right after all earlier output, and is valid as long as the buffer isn't used for something else.
    Buffered(&'a [u8]),
}
