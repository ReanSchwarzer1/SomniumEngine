//! glTF and image files read through `somnium_vfs`, so a model or picture that exists only in a game's pack files
//! loads exactly as a loose one does (TSF's packed Steam copy, 19 Nov 2026).
//!
//! Each function here stands in for one that opens files itself: `open_gltf` for `gltf::Gltf::open`, `import_buffers`
//! and `import_images` for the `gltf` crate's functions of those names, `image_from_source` for
//! `gltf::image::Data::from_source`, `import_gltf` for `gltf::import`, `open_image` for `image::open`. They follow the
//! `gltf` 1.4 importer step for step (URI schemes, percent-decoding, padding, the image format rules with
//! `guess_mime_type` off), so formats, pixels and errors are the same; only where the bytes come from differs.
use std::borrow::Cow;
use std::io::{self, BufReader};
use std::path::Path;

use base64::Engine as _;
use gltf::{buffer, Document, Error, Gltf, Result};
use image::ImageFormat::{Jpeg, Png};

/// A URI as the `gltf` importer reads it.
enum Scheme<'a> {
    /// `data:[<media type>];base64,<data>`.
    Data(Option<&'a str>, &'a str),
    /// `file:[//]<absolute path>`.
    File(&'a str),
    /// `../textures/wall.png`, percent-decoded.
    Relative(Cow<'a, str>),
    Unsupported,
}

impl Scheme<'_> {
    fn parse(uri: &str) -> Scheme<'_> {
        if uri.contains(':') {
            if let Some(rest) = uri.strip_prefix("data:") {
                let mut it = rest.split(";base64,");
                match (it.next(), it.next()) {
                    (media, Some(data)) => Scheme::Data(media, data),
                    (Some(data), _) => Scheme::Data(None, data),
                    _ => Scheme::Unsupported,
                }
            } else if let Some(rest) = uri.strip_prefix("file://") {
                Scheme::File(rest)
            } else if let Some(rest) = uri.strip_prefix("file:") {
                Scheme::File(rest)
            } else {
                Scheme::Unsupported
            }
        } else {
            Scheme::Relative(percent_decode(uri))
        }
    }

    fn read(base: Option<&Path>, uri: &str) -> Result<Vec<u8>> {
        match Scheme::parse(uri) {
            Scheme::Data(_, data) => decode_base64(data),
            Scheme::File(path) if base.is_some() => somnium_vfs::read(path).map_err(Error::Io),
            Scheme::Relative(path) => match base {
                Some(base) => somnium_vfs::read(base.join(&*path)).map_err(Error::Io),
                None => Err(Error::ExternalReferenceInSliceImport),
            },
            Scheme::Unsupported => Err(Error::UnsupportedScheme),
            Scheme::File(_) => Err(Error::ExternalReferenceInSliceImport),
        }
    }
}

/// `%XX` to its byte, as `urlencoding::decode` does (anything else stays as written). Text that isn't UTF-8 afterwards
/// keeps the URI as it was written: the importer this follows would have stopped the program there.
fn percent_decode(uri: &str) -> Cow<'_, str> {
    if !uri.contains('%') {
        return Cow::Borrowed(uri);
    }
    let bytes = uri.as_bytes();
    let hex = |byte: u8| (byte as char).to_digit(16).map(|digit| digit as u8);
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escape = (bytes[at] == b'%' && at + 2 < bytes.len())
            .then(|| hex(bytes[at + 1]).zip(hex(bytes[at + 2])))
            .flatten();
        match escape {
            Some((high, low)) => {
                out.push(high << 4 | low);
                at += 3;
            }
            None => {
                out.push(bytes[at]);
                at += 1;
            }
        }
    }
    match String::from_utf8(out) {
        Ok(text) => Cow::Owned(text),
        Err(_) => Cow::Borrowed(uri),
    }
}

/// Standard base64, with or without its padding (the importer's base64 took both).
fn decode_base64(data: &str) -> Result<Vec<u8>> {
    const LENIENT: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
    );
    LENIENT.decode(data).map_err(|error| Error::Io(io::Error::new(io::ErrorKind::InvalidData, error)))
}

/// `gltf::Gltf::open`: the document, and a `.glb`'s binary chunk.
pub fn open_gltf(path: impl AsRef<Path>) -> Result<Gltf> {
    Gltf::from_slice(&somnium_vfs::read(path).map_err(Error::Io)?)
}

/// `gltf::import_buffers`: every buffer of the document, external ones resolved from `base`.
pub fn import_buffers(document: &Document, base: Option<&Path>, mut blob: Option<Vec<u8>>) -> Result<Vec<buffer::Data>> {
    let mut buffers = Vec::new();
    for buffer in document.buffers() {
        let mut data = match buffer.source() {
            buffer::Source::Uri(uri) => Scheme::read(base, uri),
            buffer::Source::Bin => blob.take().ok_or(Error::MissingBlob),
        }?;
        while data.len() % 4 != 0 {
            data.push(0);
        }
        if data.len() < buffer.length() {
            return Err(Error::BufferLength { buffer: buffer.index(), expected: buffer.length(), actual: data.len() });
        }
        buffers.push(buffer::Data(data));
    }
    Ok(buffers)
}

/// `gltf::image::Data::from_source`: one image, decoded.
pub fn image_from_source(
    source: gltf::image::Source<'_>,
    base: Option<&Path>,
    buffers: &[buffer::Data],
) -> Result<gltf::image::Data> {
    let decoded = match source {
        gltf::image::Source::Uri { uri, mime_type } if base.is_some() => match Scheme::parse(uri) {
            Scheme::Data(Some(media), data) => {
                let format = match media {
                    "image/png" => Png,
                    "image/jpeg" => Jpeg,
                    _ => return Err(Error::UnsupportedImageEncoding),
                };
                image::load_from_memory_with_format(&decode_base64(data)?, format)?
            }
            Scheme::Unsupported => return Err(Error::UnsupportedScheme),
            _ => {
                let encoded = Scheme::read(base, uri)?;
                let format = match mime_type {
                    Some("image/png") => Png,
                    Some("image/jpeg") => Jpeg,
                    Some(_) => return Err(Error::UnsupportedImageEncoding),
                    None => match uri.rsplit('.').next() {
                        Some("png") => Png,
                        Some("jpg") | Some("jpeg") => Jpeg,
                        _ => return Err(Error::UnsupportedImageEncoding),
                    },
                };
                image::load_from_memory_with_format(&encoded, format)?
            }
        },
        gltf::image::Source::View { view, mime_type } => {
            let parent = &buffers[view.buffer().index()].0;
            let encoded = &parent[view.offset()..view.offset() + view.length()];
            let format = match mime_type {
                "image/png" => Png,
                "image/jpeg" => Jpeg,
                _ => return Err(Error::UnsupportedImageEncoding),
            };
            image::load_from_memory_with_format(encoded, format)?
        }
        _ => return Err(Error::ExternalReferenceInSliceImport),
    };
    image_data(decoded)
}

/// The `gltf` crate's own (private) step from a decoded picture to its image data.
fn image_data(image: image::DynamicImage) -> Result<gltf::image::Data> {
    use gltf::image::Format;
    use image::DynamicImage as Image;
    let format = match image {
        Image::ImageLuma8(_) => Some(Format::R8),
        Image::ImageLumaA8(_) => Some(Format::R8G8),
        Image::ImageRgb8(_) => Some(Format::R8G8B8),
        Image::ImageRgba8(_) => Some(Format::R8G8B8A8),
        Image::ImageLuma16(_) => Some(Format::R16),
        Image::ImageLumaA16(_) => Some(Format::R16G16),
        Image::ImageRgb16(_) => Some(Format::R16G16B16),
        Image::ImageRgba16(_) => Some(Format::R16G16B16A16),
        Image::ImageRgb32F(_) => Some(Format::R32G32B32FLOAT),
        Image::ImageRgba32F(_) => Some(Format::R32G32B32A32FLOAT),
        _ => None,
    };
    let Some(format) = format else {
        return Err(Error::UnsupportedImageFormat(image));
    };
    let (width, height) = (image.width(), image.height());
    Ok(gltf::image::Data { pixels: image.into_bytes(), format, width, height })
}

/// `gltf::import_images`: every image of the document, decoded.
pub fn import_images(document: &Document, base: Option<&Path>, buffers: &[buffer::Data]) -> Result<Vec<gltf::image::Data>> {
    document.images().map(|image| image_from_source(image.source(), base, buffers)).collect()
}

/// `gltf::import`: the document, its buffers and its decoded images.
pub fn import_gltf(path: impl AsRef<Path>) -> Result<(Document, Vec<buffer::Data>, Vec<gltf::image::Data>)> {
    let path = path.as_ref();
    let base = path.parent().unwrap_or_else(|| Path::new("./"));
    let Gltf { document, blob } = open_gltf(path)?;
    let buffers = import_buffers(&document, Some(base), blob)?;
    let images = import_images(&document, Some(base), &buffers)?;
    Ok((document, buffers, images))
}

/// `image::ImageReader::open`: a reader over the file with the format its extension names (for a header read such as
/// `into_dimensions`, or `decode`).
pub fn image_reader(path: impl AsRef<Path>) -> io::Result<image::ImageReader<BufReader<Box<dyn somnium_vfs::ReadSeek>>>> {
    let path = path.as_ref();
    let mut reader = image::ImageReader::new(BufReader::new(somnium_vfs::open(path)?));
    if let Ok(format) = image::ImageFormat::from_path(path) {
        reader.set_format(format);
    }
    Ok(reader)
}

/// `image::open`: the picture, its format taken from the extension as `image::open` takes it.
pub fn open_image(path: impl AsRef<Path>) -> image::ImageResult<image::DynamicImage> {
    image_reader(path).map_err(image::ImageError::IoError)?.decode()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_uri_decodes_as_the_importer_decodes_it() {
        assert_eq!(percent_decode("../textures/old%20wall%2Bmoss.png"), "../textures/old wall+moss.png");
        assert_eq!(percent_decode("plain/name.png"), "plain/name.png");
        assert_eq!(percent_decode("odd%2"), "odd%2", "a cut-off escape stays as written");
        assert_eq!(percent_decode("odd%zz.png"), "odd%zz.png");
        assert_eq!(decode_base64("aGk=").unwrap(), b"hi");
        assert_eq!(decode_base64("aGk").unwrap(), b"hi", "padding or none");
    }

    #[test]
    fn a_loose_model_and_picture_read_through_the_packs_layer() {
        let dir = std::env::temp_dir().join(format!("somnium-packed-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("textures")).unwrap();
        image::RgbaImage::from_pixel(2, 1, image::Rgba([10, 20, 30, 255])).save(dir.join("textures/a b.png")).unwrap();
        std::fs::write(dir.join("m.bin"), [0u8; 12]).unwrap();
        std::fs::write(
            dir.join("m.gltf"),
            br#"{"asset":{"version":"2.0"},"buffers":[{"uri":"m.bin","byteLength":12}],"images":[{"uri":"textures/a%20b.png"}]}"#,
        )
        .unwrap();
        let (document, buffers, images) = import_gltf(dir.join("m.gltf")).unwrap();
        let (_, theirs_buffers, theirs_images) = gltf::import(dir.join("m.gltf")).unwrap();
        assert_eq!(document.buffers().count(), 1);
        assert_eq!(buffers[0].0, theirs_buffers[0].0);
        assert_eq!((images[0].width, images[0].height, images[0].format), (2, 1, theirs_images[0].format));
        assert_eq!(images[0].pixels, theirs_images[0].pixels);
        assert_eq!(open_image(dir.join("textures/a b.png")).unwrap().to_rgba8().into_raw(), vec![10, 20, 30, 255, 10, 20, 30, 255]);
        assert_eq!(image_reader(dir.join("textures/a b.png")).unwrap().into_dimensions().unwrap(), (2, 1));
        let _ = std::fs::remove_dir_all(dir);
    }
}
