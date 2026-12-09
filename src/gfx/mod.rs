mod device;
mod paint;
mod text;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Error(crate::platform::win32::Error);

impl Error {
    pub(super) fn win32_code(&self) -> crate::platform::win32::HRESULT {
        self.0.code()
    }
}

impl From<crate::platform::win32::Error> for Error {
    fn from(err: crate::platform::win32::Error) -> Self {
        Self(err)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for Error {}

pub(crate) type Result<T> = std::result::Result<T, Error>;

pub(crate) use device::{Gpu, ResizePolicy, ShadowElevation, WindowSurface};
pub(crate) use paint::{Color, PaintCtx};
pub(crate) use text::{
    FontProbeMetrics, FontWeight, LineMetrics, ParagraphAlign, TextAlign, TextEngine, TextFormat,
    TextFormatSpec, TextHitRect, TextLayout, WordWrap, encode_sanitized_utf16,
};
