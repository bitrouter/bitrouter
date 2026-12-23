//! No document extraction: validation never changes the uploaded bytes.
use super::{Error, Result};
use image::{AnimationDecoder, ImageFormat, ImageReader, Limits};
use std::io::Cursor;

pub(super) fn validate(data: &[u8], declared: Option<&str>) -> Result<&'static str> {
    if data.is_empty() {
        return Err(Error::invalid());
    }
    let mime = if data.starts_with(b"%PDF-") {
        if data.len() > 32 * 1024 * 1024 {
            return Err(Error::large());
        }
        "application/pdf"
    } else if let Ok(format) = image::guess_format(data) {
        let mime = match format {
            ImageFormat::Png => "image/png",
            ImageFormat::Jpeg => "image/jpeg",
            ImageFormat::WebP => "image/webp",
            ImageFormat::Gif => "image/gif",
            _ => {
                return Err(Error::new(
                    http::StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "unsupported_file_type",
                ));
            }
        };
        if data.len() > 20 * 1024 * 1024 {
            return Err(Error::large());
        }
        let mut reader = ImageReader::with_format(Cursor::new(data), format);
        let mut limits = Limits::default();
        limits.max_image_width = Some(8192);
        limits.max_image_height = Some(8192);
        limits.max_alloc = Some(64 * 1024 * 1024);
        if format == ImageFormat::Png
            && image::codecs::png::PngDecoder::with_limits(Cursor::new(data), limits.clone())
                .map_err(|_| Error::invalid())?
                .is_apng()
                .map_err(|_| Error::invalid())?
            || format == ImageFormat::WebP
                && image::codecs::webp::WebPDecoder::new(Cursor::new(data))
                    .map_err(|_| Error::invalid())?
                    .has_animation()
        {
            return Err(Error::invalid());
        }
        reader.limits(limits.clone());
        let mut decoder = reader.into_decoder().map_err(|_| Error::invalid())?;
        image::ImageDecoder::set_limits(&mut decoder, limits.clone())
            .map_err(|_| Error::large())?;
        let (w, h) = image::ImageDecoder::dimensions(&decoder);
        if u64::from(w) * u64::from(h) > 16 * 1024 * 1024 {
            return Err(Error::large());
        }
        if format == ImageFormat::Gif {
            let mut gif = image::codecs::gif::GifDecoder::new(Cursor::new(data))
                .map_err(|_| Error::invalid())?;
            image::ImageDecoder::set_limits(&mut gif, limits).map_err(|_| Error::large())?;
            let mut frames = gif.into_frames();
            if frames
                .next()
                .transpose()
                .map_err(|_| Error::invalid())?
                .is_none()
                || frames.next().is_some()
            {
                return Err(Error::invalid());
            }
        } else {
            image::DynamicImage::from_decoder(decoder).map_err(|_| Error::invalid())?;
        }
        mime
    } else {
        if data.len() > 4 * 1024 * 1024 {
            return Err(Error::large());
        }
        let text = std::str::from_utf8(data).map_err(|_| {
            Error::new(
                http::StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported_file_type",
            )
        })?;
        if text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            return Err(Error::invalid());
        }
        "text/plain"
    };
    if let Some(declared) = declared {
        let declared = declared.split(';').next().unwrap_or_default().trim();
        let text_alias = mime == "text/plain"
            && (declared.starts_with("text/")
                || matches!(
                    declared,
                    "application/json" | "application/xml" | "application/javascript"
                ));
        if declared != mime && declared != "application/octet-stream" && !text_alias {
            return Err(Error::new(
                http::StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported_file_type",
            ));
        }
    }
    Ok(mime)
}
