pub fn vk(code: u16) -> Option<u16> {
    const MAP: [u8; 128] = [
        65, 83, 68, 70, 72, 71, 90, 88, 67, 86, 226, 66, 81, 87, 69, 82, 89, 84, 49, 50, 51, 52,
        54, 53, 187, 57, 55, 189, 56, 48, 221, 79, 85, 219, 73, 80, 13, 76, 74, 222, 75, 186, 220,
        188, 191, 78, 77, 190, 9, 32, 192, 8, 0, 27, 17, 17, 16, 20, 18, 17, 161, 165, 163, 0, 128,
        110, 0, 106, 0, 107, 0, 12, 175, 174, 173, 111, 13, 0, 109, 129, 130, 187, 96, 97, 98, 99,
        100, 101, 102, 103, 131, 104, 105, 220, 226, 108, 116, 117, 118, 114, 119, 120, 21, 122,
        25, 124, 127, 125, 0, 121, 0, 123, 0, 126, 45, 36, 33, 46, 115, 35, 113, 34, 112, 37, 39,
        40, 38, 0,
    ];
    MAP.get(code as usize)
        .copied()
        .filter(|x| *x != 0)
        .map(u16::from)
}
pub fn chord(code: u16, m: u8) -> Vec<u16> {
    let Some(key) = vk(code) else { return vec![] };
    let tab = code == 48 && m & 8 != 0;
    let mut keys = vec![];
    if m & 1 != 0 {
        keys.push(16)
    }
    if m & 2 != 0 || m & 8 != 0 && !tab {
        keys.push(17)
    }
    if tab || m & 4 != 0 {
        keys.push(18)
    }
    if !keys.contains(&key) {
        keys.push(key)
    }
    keys
}
pub fn absolute(x: f64, scale: f64, size: i32) -> i32 {
    ((x * scale).round().clamp(0., (size - 1) as f64) * 65535. / (size - 1).max(1) as f64).round()
        as i32
}
#[derive(Clone, Copy)]
pub struct Fingers {
    pub x: f64,
    pub y: f64,
    pub radius: f64,
}
impl Default for Fingers {
    fn default() -> Self {
        Self {
            x: 6000.,
            y: 4000.,
            radius: 1500.,
        }
    }
}
impl Fingers {
    pub fn update(&mut self, dx: f64, dy: f64, zoom: f64) {
        self.radius = (self.radius + 1500. * zoom).clamp(250., 5000.);
        self.x = (self.x + dx * 10.).clamp(self.radius, 11999. - self.radius);
        self.y = (self.y + dy * 10.).clamp(0., 7999.);
    }
    pub fn points(self) -> [(i32, i32); 2] {
        [-self.radius, self.radius].map(|d| ((self.x + d) as i32, self.y as i32))
    }
}
// Monochrome planes use AND then XOR. Inversion needs the desktop pixel.
pub fn rgba(
    kind: u32,
    w: usize,
    h: usize,
    pitch: usize,
    src: &[u8],
    background: impl Fn(usize, usize) -> [u8; 3],
) -> Option<Vec<u8>> {
    if w == 0
        || h == 0
        || w > 1024
        || h > 1024
        || pitch < if kind == 1 { w.div_ceil(8) } else { 4 * w }
        || src.len() < pitch.checked_mul(if kind == 1 { 2 * h } else { h })?
    {
        return None;
    }
    let mut out = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            let row = y * pitch;
            let pixel = if kind == 1 {
                let bit = |base: usize| src[base + row + x / 8] & (128 >> (x % 8)) != 0;
                match (bit(0), bit(h * pitch)) {
                    (true, false) => [0; 4],
                    (false, false) => [0, 0, 0, 255],
                    (false, true) => [255; 4],
                    (true, true) => {
                        let [r, g, b] = background(x, y);
                        [!r, !g, !b, 255]
                    }
                }
            } else {
                let i = row + x * 4;
                let [b, g, r, a] = src[i..i + 4].try_into().ok()?;
                if kind == 4 {
                    if a == 0 {
                        [r, g, b, 255]
                    } else {
                        let c = background(x, y);
                        [r ^ c[0], g ^ c[1], b ^ c[2], 255]
                    }
                } else {
                    [r, g, b, a]
                }
            };
            out.extend(pixel)
        }
    }
    Some(out)
}
pub fn png(w: u32, h: u32, pixels: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = vec![];
    let mut enc = png::Encoder::new(&mut bytes, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().ok()?.write_image_data(pixels).ok()?;
    Some(bytes)
}
pub fn source(x: usize, y: usize, w: usize, h: usize, rotation: i32) -> (usize, usize) {
    match rotation {
        2 => (y, h - 1 - x),
        3 => (w - 1 - x, h - 1 - y),
        4 => (w - 1 - y, x),
        _ => (x, y),
    }
}
pub fn pattern(w: usize, h: usize, seq: u32) -> Vec<u8> {
    let mut buf = vec![128; w * h * 3 / 2];

    buf[..w * h].fill(50);
    let bar = w.min(96);
    let x = (seq as usize * 9) % (w - bar + 1);
    for y in h / 4..3 * h / 4 {
        buf[y * w + x..y * w + x + bar].fill(210)
    }
    buf
}
#[cfg(test)]
pub fn nv12(pixels: &[u8], width: usize, height: usize, w: usize, h: usize) -> Vec<u8> {
    let mut buf = vec![128; w * h * 3 / 2];
    let (luma, chroma) = buf.split_at_mut(w * h);
    let offsets: Vec<_> = (0..w).map(|x| 4 * (x * width / w)).collect();
    for (y, luma) in luma.chunks_exact_mut(w).enumerate() {
        let start = 4 * (y * height / h) * width;
        let row = &pixels[start..start + width * 4];
        let chroma = &mut chroma[y / 2 * w..(y / 2 + 1) * w];
        for (x, (&i, luma)) in offsets.iter().zip(luma).enumerate() {
            let b = row[i] as i32;
            let g = row[i + 1] as i32;
            let r = row[i + 2] as i32;
            *luma = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8;
            if (x | y) & 1 == 0 {
                chroma[x] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128) as u8;
                chroma[x + 1] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128) as u8;
            }
        }
    }
    buf
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mapping() {
        assert_eq!(chord(48, 8), [18, 9]);
        assert_eq!(chord(8, 10), [17, 67]);
        assert_eq!(chord(51, 9), [16, 17, 8]);
        assert_eq!(vk(123), Some(37));
        assert_eq!(vk(128), None)
    }
    #[test]
    fn coords() {
        assert_eq!(absolute(500., 1.5, 1501), 32768);
        assert_eq!(absolute(-2., 2., 100), 0);
        assert_eq!(source(0, 1, 3, 2, 2), (1, 1));
        assert_eq!(source(1, 2, 3, 2, 4), (0, 1))
    }
    #[test]
    fn contacts() {
        let mut f = Fingers::default();
        f.update(1., -2., 0.1);
        assert_eq!(f.points(), [(4360, 3980), (7660, 3980)]);
        f.update(1e4, 1e4, 2.);
        assert_eq!(f.points()[1], (11999, 7999))
    }
    #[test]
    fn shapes() {
        let bg = |_, _| [2, 3, 4];
        assert_eq!(
            rgba(1, 4, 1, 1, &[0x30, 0x50], bg).unwrap(),
            [
                0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 0, 253, 252, 251, 255
            ]
        );
        assert_eq!(rgba(2, 1, 1, 4, &[3, 2, 1, 90], bg).unwrap(), [1, 2, 3, 90]);
        assert_eq!(
            rgba(4, 1, 1, 4, &[3, 2, 1, 255], bg).unwrap(),
            [3, 1, 7, 255]
        );
        assert!(rgba(1, 1, 1, 1, &[0], bg).is_none())
    }
}

#[test]
fn color_conversion() {
    assert_eq!(nv12(&[0; 16], 2, 2, 2, 2), [16, 16, 16, 16, 128, 128]);
    assert_eq!(nv12(&[255; 64], 4, 4, 2, 2), [235, 235, 235, 235, 128, 128]);
    assert_eq!(
        nv12(&[0, 0, 255, 255].repeat(4), 2, 2, 2, 2),
        [82, 82, 82, 82, 90, 240]
    );
    assert_ne!(pattern(320, 180, 1), pattern(320, 180, 2));
}
