//! The avatars and role icons MentionAvatars draws. The proxy fetches them
//! from Discord's CDN; Windows decodes them, or the `png` crate on Linux.

use std::collections::HashMap;
use std::sync::Mutex;

#[cfg(windows)]
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppRGBA, IWICImagingFactory,
    WICConvertBitmapSource, WICDecodeMetadataCacheOnDemand,
};
#[cfg(windows)]
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
#[cfg(windows)]
use windows::core::Result;

use crate::log::log;

/// The most pictures kept; more than one screen of messages mentions.
const CAP: usize = 256;
/// The widest and tallest picture taken; the proxy asks for 64.
const MAX_SIDE: u32 = 512;

/// A decoded picture: straight-alpha RGBA, row by row.
#[derive(Clone)]
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// By path. `None`: asked for and not here yet, or it couldn't be had.
static PICTURES: Mutex<Option<HashMap<String, Option<Picture>>>> = Mutex::new(None);

/// The picture at `path` (`Mention::image`). The first time it's asked for
/// it's fetched on a thread of its own, and the windows redraw once it's here.
pub fn get(path: &str) -> Option<Picture> {
    let mut pictures = PICTURES.lock().ok()?;
    let pictures = pictures.get_or_insert_with(HashMap::new);
    if let Some(known) = pictures.get(path) {
        return known.clone();
    }
    if pictures.len() >= CAP {
        pictures.clear();
    }
    pictures.insert(path.to_owned(), None);
    let path = path.to_owned();
    std::thread::spawn(move || {
        let picture = crate::link::image(&path).and_then(|png| {
            decode(&png)
                .inspect_err(|e| log!("couldn't decode an avatar: {e}"))
                .ok()
        });
        if picture.is_some()
            && let Ok(mut pictures) = PICTURES.lock()
        {
            pictures
                .get_or_insert_with(HashMap::new)
                .insert(path, picture);
            crate::window::wake_all();
        }
    });
    None
}

#[cfg(target_os = "linux")]
fn decode(png: &[u8]) -> Result<Picture, png::DecodingError> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
    decoder.set_transformations(png::Transformations::ALPHA | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info()?;
    let (width, height) = reader.info().size();
    if width > MAX_SIDE || height > MAX_SIDE {
        return Err(png::DecodingError::LimitsExceeded);
    }
    let size = reader
        .output_buffer_size()
        .ok_or(png::DecodingError::LimitsExceeded)?;
    let mut pixels = vec![0; size];
    let frame = reader.next_frame(&mut pixels)?;
    pixels.truncate(frame.buffer_size());
    // With an alpha channel asked for, it's one of these.
    if frame.color_type == png::ColorType::GrayscaleAlpha {
        let gray = pixels.as_chunks::<2>().0;
        pixels = gray.iter().flat_map(|&[l, a]| [l, l, l, a]).collect();
    }
    Ok(Picture {
        width: width as usize,
        height: height as usize,
        rgba: pixels,
    })
}

#[cfg(windows)]
fn decode(png: &[u8]) -> Result<Picture> {
    // SAFETY: plain COM calls on a thread that joins the multithreaded
    // apartment; `png` outlives the stream reading it, and the pixels fit
    // the buffer, which is `width` four-byte pixels by `height`.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = factory.CreateStream()?;
        stream.InitializeFromMemory(png)?;
        let decoder = factory.CreateDecoderFromStream(
            &stream,
            std::ptr::null(),
            WICDecodeMetadataCacheOnDemand,
        )?;
        let frame = decoder.GetFrame(0)?;
        let source = WICConvertBitmapSource(&GUID_WICPixelFormat32bppRGBA, &frame)?;
        let (mut width, mut height) = (0, 0);
        source.GetSize(&mut width, &mut height)?;
        if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
            return Err(windows::Win32::Foundation::E_INVALIDARG.into());
        }
        let mut rgba = vec![0; (width * height * 4) as usize];
        source.CopyPixels(std::ptr::null(), width * 4, &mut rgba)?;
        Ok(Picture {
            width: width as usize,
            height: height as usize,
            rgba,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pngs_decode_to_rgba() {
        // One pixel, half-transparent red.
        let png = [
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, 0x49, 0x48, 0x44, 0x52,
            0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 0x0d, 0x49,
            0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xd0, 0, 0, 4, 0x81, 1, 0x80,
            0x2c, 0x55, 0xce, 0xb0, 0, 0, 0, 0, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        let picture = decode(&png).unwrap();
        assert_eq!((picture.width, picture.height), (1, 1));
        assert_eq!(picture.rgba, [255, 0, 0, 128]);
        assert!(decode(b"not a picture").is_err());
    }
}
