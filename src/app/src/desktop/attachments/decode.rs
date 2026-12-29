use super::{Attachment, Image, ImageFormat, Preview, Source};
use crate::Result;
use image::{DynamicImage, ImageDecoder, ImageFormat as Format, ImageReader};
use std::{
    fs::File,
    io::{Cursor, Read},
};

// Bound draft memory independently of each provider's request limits.
const MAX_BYTES: usize = 20 * 1024 * 1024;

pub(super) fn supported(format: Format) -> bool {
    matches!(
        format,
        Format::Png | Format::Jpeg | Format::Gif | Format::WebP | Format::Bmp
    )
}

pub(super) fn preview(source: Source) -> Result<Preview> {
    let bytes = match source {
        Source::Encoded(bytes) => bytes,
        Source::File(path) => {
            let file = File::open(path)?;
            if !file.metadata()?.is_file() {
                return Err("Choose an image file.".into());
            }
            let mut bytes = Vec::new();
            file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
            bytes
        }
        #[cfg(windows)]
        Source::Bitmap(bytes) => {
            let decoder =
                image::codecs::bmp::BmpDecoder::new_without_file_header(Cursor::new(bytes))?;
            let image = decode(decoder)?;
            return thumbnail(&image, "image/png", png(&image)?);
        }
    };
    check_size(&bytes)?;
    let format = image::guess_format(&bytes)
        .ok()
        .filter(|format| supported(*format))
        .ok_or("Choose a PNG, JPEG, GIF, WebP or BMP image.")?;
    let decoder = ImageReader::with_format(Cursor::new(&bytes), format).into_decoder()?;
    let image = decode(decoder)?;
    if format == Format::Bmp {
        thumbnail(&image, "image/png", png(&image)?)
    } else {
        thumbnail(&image, format.to_mime_type(), bytes)
    }
}

fn check_size(bytes: &[u8]) -> Result<()> {
    if bytes.len() > MAX_BYTES {
        return Err("Choose an image up to 20 MiB.".into());
    }
    Ok(())
}

fn decode(decoder: impl ImageDecoder) -> Result<DynamicImage> {
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 || w > 16384 || h > 16384 || decoder.total_bytes() > 128 * 1024 * 1024 {
        return Err("Image dimensions are too large or invalid.".into());
    }
    Ok(DynamicImage::from_decoder(decoder)?)
}

fn png(image: &DynamicImage) -> Result<Vec<u8>> {
    let mut bytes = Cursor::new(Vec::new());
    image.write_to(&mut bytes, Format::Png)?;
    Ok(bytes.into_inner())
}

fn thumbnail(image: &DynamicImage, media_type: &'static str, bytes: Vec<u8>) -> Result<Preview> {
    check_size(&bytes)?;
    let small = png(&image.thumbnail(180, 116))?;
    Ok(Preview {
        file: Attachment {
            media_type,
            bytes: bytes.into(),
        },
        thumbnail: Image::from_bytes(ImageFormat::Png, small).into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_images_and_truncated_images() {
        for bytes in [b"/temp/file.png".as_slice(), b"\x89PNG\r\n\x1a\n"] {
            assert!(preview(Source::Encoded(bytes.to_vec())).is_err());
        }
    }

    #[cfg(windows)]
    #[test]
    fn bitmap_only_clipboard_becomes_png() {
        let image = image::RgbImage::from_pixel(5, 2, image::Rgb([3, 25, 128]));
        let mut bmp = Cursor::new(Vec::new());
        image.write_to(&mut bmp, Format::Bmp).unwrap();
        // CF_DIB contains a BMP without its 14-byte file header.
        let preview = preview(Source::Bitmap(bmp.into_inner()[14..].to_vec())).unwrap();
        assert_eq!(preview.file.media_type, "image/png");
        assert_eq!(
            image::load_from_memory(&preview.file.bytes)
                .unwrap()
                .to_rgb8(),
            image
        );
    }
}
