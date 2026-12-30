use crate::{feature_logic::MAX_CLIPBOARD, geometry, protocol::Content};
use std::{io::Cursor, mem::size_of};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{DataExchange::*, Memory::*},
    },
    core::w,
};

const UNICODE: u32 = 13;
const BITMAP_FORMAT: u32 = 2;
const DIB_V5: u32 = 17;
const PIXEL_LIMIT: usize = 64 * 1024 * 1024;

struct Open;
impl Open {
    fn new(owner: Option<HWND>) -> Result<Self, &'static str> {
        unsafe {
            OpenClipboard(owner).map_err(|_| "busy")?;
        }
        Ok(Self)
    }
}
impl Drop for Open {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn png_format() -> u32 {
    unsafe { RegisterClipboardFormatW(w!("PNG")) }
}

fn read_memory(format: u32, limit: usize) -> Result<Vec<u8>, &'static str> {
    unsafe {
        let handle = HGLOBAL(GetClipboardData(format).map_err(|_| "empty")?.0);
        let size = GlobalSize(handle);
        if size > limit {
            return Err("tooLarge");
        }
        let ptr = GlobalLock(handle);
        if ptr.is_null() {
            return Err("broken");
        }
        let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), size).to_vec();
        let _ = GlobalUnlock(handle);
        Ok(bytes)
    }
}

pub fn read() -> Result<(Content, Vec<u8>), &'static str> {
    let _open = Open::new(None)?;
    let bytes = unsafe {
        let excluded = RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"));
        if excluded == 0 || IsClipboardFormatAvailable(excluded).is_ok() {
            return Err("empty");
        }
        let format = png_format();
        if format != 0 && IsClipboardFormatAvailable(format).is_ok() {
            let bytes = read_memory(format, MAX_CLIPBOARD)?;
            decode_png(&bytes)?;
            return Ok((Content::ClipboardPng {}, bytes));
        }
        if IsClipboardFormatAvailable(BITMAP_FORMAT).is_ok() {
            return Ok((Content::ClipboardPng {}, bitmap_png()?));
        }
        read_memory(UNICODE, MAX_CLIPBOARD * 2 + 2)?
    };
    let utf16: Vec<_> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .take_while(|&v| v != 0)
        .collect();
    let value = String::from_utf16(&utf16)
        .map_err(|_| "broken")?
        .into_bytes();
    if value.is_empty() {
        return Err("empty");
    }
    if value.len() > MAX_CLIPBOARD {
        return Err("tooLarge");
    }
    Ok((Content::ClipboardText {}, value))
}

fn decode_png(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), &'static str> {
    let mut decoder =
        png::Decoder::new_with_limits(Cursor::new(bytes), png::Limits { bytes: PIXEL_LIMIT });
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(|_| "broken")?;
    let size = reader.output_buffer_size();
    if size > PIXEL_LIMIT
        || reader.info().width as u64 * reader.info().height as u64 * 4 > PIXEL_LIMIT as u64
    {
        return Err("broken");
    }
    if reader.info().animation_control.is_some() {
        return Err("broken");
    }
    let mut pixels = vec![0; size];
    let info = reader.next_frame(&mut pixels).map_err(|_| "broken")?;
    reader.finish().map_err(|_| "broken")?;
    let mut bgra = Vec::with_capacity(info.width as usize * info.height as usize * 4);
    for pixel in pixels[..info.buffer_size()].chunks_exact(info.color_type.samples()) {
        use png::ColorType::*;
        let b = match info.color_type {
            Grayscale => [pixel[0], pixel[0], pixel[0], 255],
            GrayscaleAlpha => [pixel[0], pixel[0], pixel[0], pixel[1]],
            Rgb => [pixel[2], pixel[1], pixel[0], 255],
            Rgba => [pixel[2], pixel[1], pixel[0], pixel[3]],
            Indexed => return Err("broken"),
        };
        bgra.extend(b);
    }
    Ok((info.width, info.height, bgra))
}

fn bitmap_png() -> Result<Vec<u8>, &'static str> {
    unsafe {
        let bitmap = HBITMAP(GetClipboardData(BITMAP_FORMAT).map_err(|_| "empty")?.0);
        let mut details = BITMAP::default();
        if GetObjectW(
            bitmap.into(),
            size_of::<BITMAP>() as i32,
            Some((&raw mut details).cast()),
        ) == 0
        {
            return Err("broken");
        }
        let (w, h) = (details.bmWidth, details.bmHeight);
        if w <= 0 || h <= 0 || (w as u64 * h as u64 * 4) > PIXEL_LIMIT as u64 {
            return Err("tooLarge");
        }
        let mut pixels = vec![0; w as usize * h as usize * 4];
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let dc = GetDC(None);
        let rows = GetDIBits(
            dc,
            bitmap,
            0,
            h as u32,
            Some(pixels.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, dc);
        if rows != h {
            return Err("broken");
        }
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
            pixel[3] = 255;
        }
        geometry::png(w as u32, h as u32, &pixels)
            .filter(|v| v.len() <= MAX_CLIPBOARD)
            .ok_or("tooLarge")
    }
}

struct Block(HGLOBAL);
impl Block {
    fn new(bytes: &[u8]) -> Result<Self, &'static str> {
        unsafe {
            let block = Self(GlobalAlloc(GMEM_MOVEABLE, bytes.len()).map_err(|_| "broken")?);
            let ptr = GlobalLock(block.0);
            if ptr.is_null() {
                return Err("broken");
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast(), bytes.len());
            let _ = GlobalUnlock(block.0);
            Ok(block)
        }
    }
    fn set(self, format: u32) -> Result<(), &'static str> {
        unsafe {
            SetClipboardData(format, Some(HANDLE(self.0.0))).map_err(|_| "broken")?;
        }
        std::mem::forget(self);
        Ok(())
    }
}
impl Drop for Block {
    fn drop(&mut self) {
        unsafe {
            let _ = GlobalFree(Some(self.0));
        }
    }
}

pub fn write(owner: isize, content: Content, bytes: &[u8]) -> Result<(), &'static str> {
    let (format, data, extra) = match content {
        Content::ClipboardText {} => {
            let text = std::str::from_utf8(bytes).map_err(|_| "broken")?;
            if text.contains('\0') {
                return Err("broken");
            }
            let utf16: Vec<_> = text
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect();
            (UNICODE, Block::new(&utf16)?, None)
        }
        Content::ClipboardPng {} => {
            let (width, height, pixels) = decode_png(bytes)?;
            let mut dib = vec![0; 124];
            for (offset, value) in [
                (0, 124),
                (4, width),
                (8, (-(height as i32)) as u32),
                (12, 1 | (32 << 16)),
                (16, 3),
                (20, pixels.len() as u32),
                (40, 0xff0000),
                (44, 0xff00),
                (48, 0xff),
                (52, 0xff000000),
                (56, 0x73524742),
                (108, 4),
            ] {
                dib[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
            dib.extend(pixels);
            (DIB_V5, Block::new(&dib)?, Some(Block::new(bytes)?))
        }
        Content::File { .. } => return Err("broken"),
    };
    let _open = Open::new(Some(HWND(owner as *mut _)))?;
    unsafe {
        EmptyClipboard().map_err(|_| "busy")?;
    }
    data.set(format)?;
    if let Some(png) = extra {
        let format = png_format();
        if format != 0 {
            let _ = png.set(format);
        }
    }
    Ok(())
}
