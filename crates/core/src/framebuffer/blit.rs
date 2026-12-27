//! Row-based drawing for 32-bit framebuffers.
//!
//! The generic [`Framebuffer`](super::Framebuffer) drawing methods go through
//! one or more indirect calls for every pixel. A full page on a 1264×1680 panel
//! is 2.1 million pixels, so the routines here work on whole rows instead and
//! write complete 32-bit words, which suits memory the CPU writes but rarely
//! reads back.
//!
//! Every routine clips to the surface and to its source, so rectangles that
//! stick out of the screen are safe.

use super::image::Pixmap;
use super::tiles::ColorTiles;
use crate::color::{Color, WHITE};
use crate::geom::{Point, Rectangle, lerp};

const OPAQUE: u32 = 0xFF00_0000;
const CHANNELS: u32 = 0x00FF_FFFF;

/// Order of the red and blue bytes inside a 32-bit pixel.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum ChannelOrder {
    /// Blue in the lowest byte.
    Bgr,
    /// Red in the lowest byte.
    Rgb,
}

impl ChannelOrder {
    #[inline(always)]
    fn pack(self, [red, green, blue]: [u8; 3]) -> u32 {
        let (low, high) = match self {
            ChannelOrder::Bgr => (blue, red),
            ChannelOrder::Rgb => (red, blue),
        };
        OPAQUE | (high as u32) << 16 | (green as u32) << 8 | low as u32
    }

    /// The bytes of a pixel in the order they have in memory.
    #[inline(always)]
    fn bytes(self, [red, green, blue]: [u8; 3]) -> [u8; 4] {
        match self {
            ChannelOrder::Bgr => [blue, green, red, u8::MAX],
            ChannelOrder::Rgb => [red, green, blue, u8::MAX],
        }
    }

    #[inline(always)]
    fn unpack(self, pixel: u32) -> [u8; 3] {
        let [low, green, high, _] = pixel.to_le_bytes();
        match self {
            ChannelOrder::Bgr => [high, green, low],
            ChannelOrder::Rgb => [low, green, high],
        }
    }
}

/// Views pixels as their bytes.
///
/// Copying whole pages this way compiles to NEON's interleaved stores on a
/// Kobo, which takes a tenth of the instructions that assembling words does.
fn as_bytes(row: &mut [u32]) -> &mut [[u8; 4]] {
    let (_, pixels, _) = unsafe { row.align_to_mut::<[u8; 4]>() };
    pixels
}

/// A lookup table applied to every colour component while copying.
pub type Curve = [u8; 256];

/// Builds the table equivalent to
/// [`draw_framed_pixmap_contrast`](super::Framebuffer::draw_framed_pixmap_contrast).
///
/// Returns `None` when `exponent` leaves pixels unchanged.
pub fn contrast_curve(exponent: f32, gray: f32) -> Option<Curve> {
    if (exponent - 1.0).abs() < f32::EPSILON {
        return None;
    }
    let rem_gray = 255.0 - gray;
    let inv_exponent = 1.0 / exponent;
    Some(std::array::from_fn(|component| {
        let c = component as f32;
        if c < gray {
            (gray * (c / gray).powf(exponent)) as u8
        } else if c > gray {
            (gray + rem_gray * ((c - gray) / rem_gray).powf(inv_exponent)) as u8
        } else {
            gray as u8
        }
    }))
}

/// A borrowed 32-bit framebuffer and its record of coloured regions.
pub struct Surface<'a> {
    pixels: &'a mut [u32],
    stride: usize,
    bounds: Rectangle,
    order: ChannelOrder,
    tiles: &'a mut ColorTiles,
}

impl<'a> Surface<'a> {
    /// Wraps `pixels`, whose rows are `stride` pixels apart.
    ///
    /// # Panics
    ///
    /// Panics when `pixels` is too short for `width` × `height`.
    pub fn new(
        pixels: &'a mut [u32],
        stride: usize,
        (width, height): (u32, u32),
        order: ChannelOrder,
        tiles: &'a mut ColorTiles,
    ) -> Self {
        assert!(stride >= width as usize);
        assert!(height == 0 || pixels.len() >= stride * (height as usize - 1) + width as usize);
        Surface {
            pixels,
            stride,
            bounds: rect![0, 0, width as i32, height as i32],
            order,
            tiles,
        }
    }

    #[inline]
    fn row(&mut self, y: i32, x0: i32, x1: i32) -> &mut [u32] {
        let start = y as usize * self.stride;
        &mut self.pixels[start + x0 as usize..start + x1 as usize]
    }

    /// Fills `rect` with one colour.
    pub fn fill(&mut self, rect: &Rectangle, color: Color) {
        let Some(rect) = self.bounds.intersection(rect) else {
            return;
        };
        let rgb = color.rgb();
        let pixel = self.order.pack(rgb);
        for y in rect.min.y..rect.max.y {
            self.row(y, rect.min.x, rect.max.x).fill(pixel);
        }
        self.tiles.set(&rect, is_colored(rgb));
    }

    /// Copies the `frame` part of `pixmap` to `position`.
    pub fn copy(
        &mut self,
        pixmap: &Pixmap,
        frame: &Rectangle,
        position: Point,
        curve: Option<&Curve>,
    ) {
        let source = rect![0, 0, pixmap.width as i32, pixmap.height as i32];
        let shift = position - frame.min;
        let Some(target) = source
            .intersection(frame)
            .and_then(|visible| (visible + shift).intersection(&self.bounds))
        else {
            return;
        };

        if pixmap.data().is_empty() {
            self.fill(&target, WHITE);
        } else if pixmap.samples == 1 {
            self.copy_gray(pixmap, &target, shift, curve);
        } else {
            match (self.order, curve) {
                (ChannelOrder::Bgr, None) => {
                    self.copy_rgb(pixmap, &target, shift, |r, g, b| {
                        ChannelOrder::Bgr.bytes([r, g, b])
                    });
                }
                (order, None) => {
                    self.copy_rgb(pixmap, &target, shift, |r, g, b| order.bytes([r, g, b]));
                }
                (order, Some(curve)) => {
                    self.copy_rgb(pixmap, &target, shift, |r, g, b| {
                        order.bytes([curve[r as usize], curve[g as usize], curve[b as usize]])
                    });
                }
            }
        }
    }

    fn copy_gray(
        &mut self,
        pixmap: &Pixmap,
        target: &Rectangle,
        shift: Point,
        curve: Option<&Curve>,
    ) {
        let width = target.width() as usize;
        for y in target.min.y..target.max.y {
            let start =
                (y - shift.y) as usize * pixmap.width as usize + (target.min.x - shift.x) as usize;
            let source = &pixmap.data()[start..start + width];
            let row = as_bytes(self.row(y, target.min.x, target.max.x));
            match curve {
                None => {
                    for (pixel, &level) in row.iter_mut().zip(source) {
                        *pixel = [level, level, level, u8::MAX];
                    }
                }
                Some(curve) => {
                    for (pixel, &level) in row.iter_mut().zip(source) {
                        let level = curve[level as usize];
                        *pixel = [level, level, level, u8::MAX];
                    }
                }
            }
        }
        self.tiles.set(target, false);
    }

    fn copy_rgb(
        &mut self,
        pixmap: &Pixmap,
        target: &Rectangle,
        shift: Point,
        pack: impl Fn(u8, u8, u8) -> [u8; 4],
    ) {
        for cell in ColorTiles::cells(target) {
            let width = cell.width() as usize;
            let mut chroma = 0;
            for y in cell.min.y..cell.max.y {
                let start = 3
                    * ((y - shift.y) as usize * pixmap.width as usize
                        + (cell.min.x - shift.x) as usize);
                let source = &pixmap.data()[start..start + 3 * width];
                let row = as_bytes(self.row(y, cell.min.x, cell.max.x));
                for (pixel, rgb) in row.iter_mut().zip(source.as_chunks::<3>().0) {
                    let [r, g, b] = *rgb;
                    chroma |= (r ^ g) | (g ^ b);
                    *pixel = pack(r, g, b);
                }
            }
            self.tiles.set(&cell, chroma != 0);
        }
    }

    /// Blends `color` over the surface through an 8-bit coverage mask.
    ///
    /// Fully transparent pixels are not touched and fully covered ones are not
    /// read, which leaves only glyph edges to blend.
    pub fn draw_mask(
        &mut self,
        coverage: &[u8],
        pitch: usize,
        (width, height): (u32, u32),
        position: Point,
        color: Color,
    ) {
        let mask = rect![
            position.x,
            position.y,
            position.x + width as i32,
            position.y + height as i32
        ];
        let Some(target) = self.bounds.intersection(&mask) else {
            return;
        };
        let order = self.order;
        let rgb = color.rgb();
        let solid = order.pack(rgb);
        for y in target.min.y..target.max.y {
            let start = (y - position.y) as usize * pitch + (target.min.x - position.x) as usize;
            let source = &coverage[start..start + target.width() as usize];
            let row = self.row(y, target.min.x, target.max.x);
            for (pixel, &level) in row.iter_mut().zip(source) {
                match level {
                    0 => {}
                    255 => *pixel = solid,
                    _ => {
                        let alpha = level as f32 / 255.0;
                        let under = order.unpack(*pixel);
                        *pixel = order.pack(std::array::from_fn(|i| {
                            lerp(under[i] as f32, rgb[i] as f32, alpha) as u8
                        }));
                    }
                }
            }
        }
        if is_colored(rgb) {
            self.tiles.set(&target, true);
        }
    }

    /// Inverts the colours inside `rect`.
    pub fn invert(&mut self, rect: &Rectangle) {
        let Some(rect) = self.bounds.intersection(rect) else {
            return;
        };
        for y in rect.min.y..rect.max.y {
            for pixel in self.row(y, rect.min.x, rect.max.x) {
                *pixel ^= CHANNELS;
            }
        }
    }

    /// Darkens every component inside `rect` by `drift`, stopping at zero.
    pub fn darken(&mut self, rect: &Rectangle, drift: u8) {
        let Some(rect) = self.bounds.intersection(rect) else {
            return;
        };
        for y in rect.min.y..rect.max.y {
            for pixel in self.row(y, rect.min.x, rect.max.x) {
                let [a, b, c, alpha] = pixel.to_le_bytes();
                *pixel = u32::from_le_bytes([
                    a.saturating_sub(drift),
                    b.saturating_sub(drift),
                    c.saturating_sub(drift),
                    alpha,
                ]);
            }
        }
    }
}

/// Reports whether a pixel differs from every shade of gray.
#[inline]
pub fn is_colored([red, green, blue]: [u8; 3]) -> bool {
    red != green || green != blue
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::BLACK;
    use crate::framebuffer::Framebuffer as _;

    const WIDTH: u32 = 150;
    const HEIGHT: u32 = 140;
    const STRIDE: usize = 160;

    fn noise(samples: usize) -> Pixmap {
        let mut pixmap = Pixmap::new(120, 130, samples);
        let mut state = 7u32;
        for byte in pixmap.data_mut() {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            *byte = (state >> 16) as u8;
        }
        pixmap
    }

    fn draw(order: ChannelOrder, paint: impl FnOnce(&mut Surface)) -> (Pixmap, ColorTiles) {
        let mut pixels = vec![CHANNELS; STRIDE * HEIGHT as usize];
        let mut tiles = ColorTiles::new(WIDTH, HEIGHT);
        paint(&mut Surface::new(
            &mut pixels,
            STRIDE,
            (WIDTH, HEIGHT),
            order,
            &mut tiles,
        ));
        let mut shown = Pixmap::new(WIDTH, HEIGHT, 3);
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let [r, g, b] = order.unpack(pixels[y as usize * STRIDE + x as usize]);
                shown.set_pixel(x, y, Color::Rgb(r, g, b));
            }
            for x in WIDTH as usize..STRIDE {
                assert_eq!(pixels[y as usize * STRIDE + x], CHANNELS, "wrote padding");
            }
        }
        (shown, tiles)
    }

    fn expected(paint: impl FnOnce(&mut Pixmap)) -> Pixmap {
        let mut pixmap = Pixmap::new(WIDTH, HEIGHT, 3);
        paint(&mut pixmap);
        pixmap
    }

    #[test]
    fn copy_matches_the_generic_path() {
        let frame = rect![3, 5, 117, 121];
        for samples in [1, 3] {
            let source = noise(samples);
            for order in [ChannelOrder::Bgr, ChannelOrder::Rgb] {
                for (exponent, gray) in [(1.0, 224.0), (1.8, 200.0), (0.6, 100.0)] {
                    let curve = contrast_curve(exponent, gray);
                    let (shown, _) = draw(order, |surface| {
                        surface.copy(&source, &frame, pt!(9, 11), curve.as_ref());
                    });
                    let wanted = expected(|fb| {
                        fb.draw_framed_pixmap_contrast(&source, &frame, pt!(9, 11), exponent, gray);
                    });
                    assert_eq!(
                        shown.data(),
                        wanted.data(),
                        "{samples} {order:?} {exponent}"
                    );
                }
            }
        }
    }

    #[test]
    fn copy_clips_to_the_surface_and_the_source() {
        let source = noise(3);
        let (shown, _) = draw(ChannelOrder::Bgr, |surface| {
            surface.copy(&source, &rect![-10, -10, 500, 500], pt!(-30, 100), None);
        });
        assert_eq!(shown.get_pixel(0, 110), source.get_pixel(20, 0));
        assert_eq!(shown.get_pixel(0, 109), Color::Rgb(255, 255, 255));
        assert_eq!(shown.get_pixel(99, 139), source.get_pixel(119, 29));
        assert_eq!(shown.get_pixel(100, 139), Color::Rgb(255, 255, 255));
    }

    #[test]
    fn mask_invert_and_darken_match_the_generic_path() {
        let coverage: Vec<u8> = (0..32 * 20).map(|i| (i * 5 % 256) as u8).collect();
        let area = rect![10, 10, 60, 50];
        let color = Color::Rgb(10, 120, 200);
        let (shown, _) = draw(ChannelOrder::Bgr, |surface| {
            surface.fill(&area, Color::Gray(200));
            surface.draw_mask(&coverage, 32, (30, 20), pt!(20, 20), color);
            surface.invert(&area);
            surface.darken(&area, 0x22);
        });
        let wanted = expected(|fb| {
            fb.draw_rectangle(&area, Color::Gray(200));
            fb.draw_mask(&coverage, 32, (30, 20), pt!(20, 20), color);
            fb.invert_region(&area);
            fb.shift_region(&area, 0x22);
        });
        assert_eq!(shown.data(), wanted.data());
    }

    #[test]
    fn color_is_tracked_per_region() {
        let mut source = Pixmap::new(WIDTH, HEIGHT, 3);
        source.set_pixel(70, 70, Color::Rgb(200, 0, 0));
        let (_, tiles) = draw(ChannelOrder::Bgr, |surface| {
            surface.copy(&source, &rect![0, 0, 150, 140], pt!(0, 0), None);
        });
        assert!(tiles.any(&rect![0, 0, 150, 140]));
        assert!(tiles.any(&rect![64, 64, 80, 80]));
        assert!(!tiles.any(&rect![0, 0, 64, 64]));

        let (_, tiles) = draw(ChannelOrder::Bgr, |surface| {
            surface.copy(&source, &rect![0, 0, 150, 140], pt!(0, 0), None);
            surface.fill(&rect![0, 0, 150, 140], BLACK);
        });
        assert!(!tiles.any(&rect![0, 0, 150, 140]));
    }
}
