//! Row-based drawing for 32-bit framebuffers.
//!
//! The generic [`Framebuffer`](super::Framebuffer) methods go through
//! `set_pixel`, which costs several indirect calls per pixel. A page turn
//! touches two million pixels, so the operations it uses work on whole rows
//! here instead. The loops have no branches per pixel, which lets the compiler
//! vectorise them, and they write each pixel as one aligned word.

use super::{Pixmap, ToneCurve};
use crate::color::Color;
use crate::geom::{Point, Rectangle};

const BYTES_PER_PIXEL: usize = 4;
const OPAQUE: u8 = 0xFF;

/// Side of the square tiles [`ColorTiles`] tracks, in pixels.
const TILE_SIZE: i32 = 16;

/// Position of the red component within a pixel; blue takes the other end.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub(super) enum PixelOrder {
    Rgbx,
    Bgrx,
}

impl PixelOrder {
    fn pack(self, [red, green, blue]: [u8; 3]) -> [u8; BYTES_PER_PIXEL] {
        match self {
            PixelOrder::Rgbx => [red, green, blue, OPAQUE],
            PixelOrder::Bgrx => [blue, green, red, OPAQUE],
        }
    }
}

/// A 32-bit pixel buffer, viewed as rows.
pub(super) struct Surface<'a> {
    data: &'a mut [u8],
    stride: usize,
    bounds: Rectangle,
    order: PixelOrder,
}

impl<'a> Surface<'a> {
    /// Wraps `data`, whose rows are `stride` bytes apart and start at x = 0.
    pub(super) fn new(
        data: &'a mut [u8],
        stride: usize,
        width: u32,
        height: u32,
        order: PixelOrder,
    ) -> Surface<'a> {
        Surface {
            data,
            stride,
            bounds: rect![0, 0, width as i32, height as i32],
            order,
        }
    }

    /// Bytes of row `y` between columns `left` and `right`, which must lie
    /// within the bounds.
    fn row(&mut self, y: i32, left: i32, right: i32) -> &mut [u8] {
        let start = y as usize * self.stride;
        &mut self.data
            [start + left as usize * BYTES_PER_PIXEL..start + right as usize * BYTES_PER_PIXEL]
    }

    /// Calls `f` for each row of `rect` that is on screen.
    fn for_each_row(&mut self, rect: &Rectangle, mut f: impl FnMut(&mut [u8])) {
        if let Some(rect) = rect.intersection(&self.bounds) {
            for y in rect.min.y..rect.max.y {
                f(self.row(y, rect.min.x, rect.max.x));
            }
        }
    }

    pub(super) fn fill(&mut self, rect: &Rectangle, color: Color) {
        let value = self.order.pack(color.rgb());
        self.for_each_row(rect, |row| fill_row(row, value));
    }

    pub(super) fn invert(&mut self, rect: &Rectangle) {
        self.for_each_row(rect, |row| {
            for pixel in row.as_chunks_mut::<BYTES_PER_PIXEL>().0 {
                let [a, b, c, _] = *pixel;
                *pixel = [!a, !b, !c, OPAQUE];
            }
        });
    }

    pub(super) fn shift(&mut self, rect: &Rectangle, drift: u8) {
        self.for_each_row(rect, |row| {
            for pixel in row.as_chunks_mut::<BYTES_PER_PIXEL>().0 {
                let [a, b, c, _] = *pixel;
                *pixel = [
                    a.saturating_sub(drift),
                    b.saturating_sub(drift),
                    c.saturating_sub(drift),
                    OPAQUE,
                ];
            }
        });
    }

    /// Copies the part of `pixmap` inside `frame` so that `frame.min` lands on
    /// `position`. Returns the screen area that was written.
    pub(super) fn draw_pixmap(
        &mut self,
        pixmap: &Pixmap,
        frame: &Rectangle,
        position: Point,
        curve: Option<&ToneCurve>,
    ) -> Option<Rectangle> {
        let pixmap_rect = rect![0, 0, pixmap.width as i32, pixmap.height as i32];
        let offset = position - frame.min;
        let target = (frame.intersection(&pixmap_rect)? + offset).intersection(&self.bounds)?;
        let source = target.min - offset;

        if pixmap.data.is_empty() {
            self.fill(&target, crate::color::WHITE);
            return Some(target);
        }

        let samples = pixmap.samples;
        let length = target.width() as usize * samples;
        let order = self.order;
        for y in target.min.y..target.max.y {
            let source_y = (source.y + y - target.min.y) as usize;
            let start = samples * (source_y * pixmap.width as usize + source.x as usize);
            let pixels = &pixmap.data[start..start + length];
            let row = self.row(y, target.min.x, target.max.x);
            match (samples, curve) {
                (1, None) => copy_gray_row(row, pixels, |v| v),
                (1, Some(curve)) => copy_gray_row(row, pixels, |v| curve[v as usize]),
                (_, None) => copy_rgb_row(row, pixels, samples, order, |v| v),
                (_, Some(curve)) => {
                    copy_rgb_row(row, pixels, samples, order, |v| curve[v as usize])
                }
            }
        }
        Some(target)
    }
}

fn fill_row(row: &mut [u8], value: [u8; BYTES_PER_PIXEL]) {
    row.as_chunks_mut::<BYTES_PER_PIXEL>().0.fill(value);
}

fn copy_gray_row(row: &mut [u8], pixels: &[u8], tone: impl Fn(u8) -> u8) {
    let row = row.as_chunks_mut::<BYTES_PER_PIXEL>().0;
    for (out, &level) in row.iter_mut().zip(pixels) {
        let level = tone(level);
        *out = [level, level, level, OPAQUE];
    }
}

fn copy_rgb_row(
    row: &mut [u8],
    pixels: &[u8],
    samples: usize,
    order: PixelOrder,
    tone: impl Fn(u8) -> u8,
) {
    let row = row.as_chunks_mut::<BYTES_PER_PIXEL>().0;
    match (samples, order) {
        (3, PixelOrder::Bgrx) => {
            for (out, &[red, green, blue]) in row.iter_mut().zip(pixels.as_chunks::<3>().0) {
                *out = [tone(blue), tone(green), tone(red), OPAQUE];
            }
        }
        _ => {
            for (out, pixel) in row.iter_mut().zip(pixels.chunks_exact(samples)) {
                *out = order.pack([tone(pixel[0]), tone(pixel[1]), tone(pixel[2])]);
            }
        }
    }
}

/// Tracks which parts of the screen may hold colored pixels.
///
/// Color processing costs 25 to 35 ms on a full-screen update and does nothing
/// useful for gray content, so updates of gray areas skip it. The answer errs
/// on the side of color: drawing color marks every tile it touches, and only
/// overwriting a whole tile with gray clears it. What an unknown program left on
/// the screen counts as color.
pub(super) struct ColorTiles {
    bounds: Rectangle,
    columns: usize,
    tiles: Vec<bool>,
}

impl ColorTiles {
    pub(super) fn new(width: u32, height: u32) -> ColorTiles {
        let columns = (width as usize).div_ceil(TILE_SIZE as usize);
        let rows = (height as usize).div_ceil(TILE_SIZE as usize);
        ColorTiles {
            bounds: rect![0, 0, width as i32, height as i32],
            columns,
            tiles: vec![true; columns * rows],
        }
    }

    fn set(&mut self, rect: Rectangle, colored: bool) {
        if rect.min.x >= rect.max.x {
            return;
        }
        for row in rect.min.y..rect.max.y {
            let start = row as usize * self.columns;
            self.tiles[start + rect.min.x as usize..start + rect.max.x as usize].fill(colored);
        }
    }

    /// Tiles that `rect` touches, in tile coordinates.
    fn touched(&self, rect: &Rectangle) -> Option<Rectangle> {
        let rect = rect.intersection(&self.bounds)?;
        Some(rect![
            rect.min.x / TILE_SIZE,
            rect.min.y / TILE_SIZE,
            (rect.max.x + TILE_SIZE - 1) / TILE_SIZE,
            (rect.max.y + TILE_SIZE - 1) / TILE_SIZE
        ])
    }

    /// Records that a colored pixel was drawn at the given coordinates.
    pub(super) fn mark_pixel(&mut self, x: u32, y: u32) {
        let index =
            (y / TILE_SIZE as u32) as usize * self.columns + (x / TILE_SIZE as u32) as usize;
        if let Some(tile) = self.tiles.get_mut(index) {
            *tile = true;
        }
    }

    /// Records that colored pixels were drawn somewhere in `rect`.
    pub(super) fn mark(&mut self, rect: &Rectangle) {
        if let Some(tiles) = self.touched(rect) {
            self.set(tiles, true);
        }
    }

    /// Records that every pixel of `rect` was overwritten with gray.
    pub(super) fn clear(&mut self, rect: &Rectangle) {
        let Some(rect) = rect.intersection(&self.bounds) else {
            return;
        };
        let end = |value: i32, limit: i32| {
            if value == limit {
                (value + TILE_SIZE - 1) / TILE_SIZE
            } else {
                value / TILE_SIZE
            }
        };
        let tiles = rect![
            (rect.min.x + TILE_SIZE - 1) / TILE_SIZE,
            (rect.min.y + TILE_SIZE - 1) / TILE_SIZE,
            end(rect.max.x, self.bounds.max.x),
            end(rect.max.y, self.bounds.max.y)
        ];
        self.set(tiles, false);
    }

    /// Whether `rect` may contain colored pixels.
    pub(super) fn any(&self, rect: &Rectangle) -> bool {
        self.touched(rect).is_some_and(|tiles| {
            (tiles.min.y..tiles.max.y).any(|row| {
                let start = row as usize * self.columns;
                self.tiles[start + tiles.min.x as usize..start + tiles.max.x as usize]
                    .contains(&true)
            })
        })
    }
}

/// The parts of `outer` that `inner` does not cover, as up to four rectangles.
pub(super) fn margins(outer: &Rectangle, inner: &Rectangle) -> [Rectangle; 4] {
    [
        rect![outer.min.x, outer.min.y, outer.max.x, inner.min.y],
        rect![outer.min.x, inner.min.y, inner.min.x, inner.max.y],
        rect![inner.max.x, inner.min.y, outer.max.x, inner.max.y],
        rect![outer.min.x, inner.max.y, outer.max.x, outer.max.y],
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::WHITE;
    use crate::framebuffer::{Framebuffer, KoboFramebuffer1, PageImage};
    use crate::framebuffer::{has_contrast, tone_curve};

    const WIDTH: u32 = 61;
    const HEIGHT: u32 = 47;

    fn panel() -> KoboFramebuffer1 {
        KoboFramebuffer1::in_memory(WIDTH, HEIGHT, 13, 3).unwrap()
    }

    fn noise(width: u32, height: u32, samples: usize) -> Pixmap {
        let mut pixmap = Pixmap::new(width, height, samples);
        let mut state = 7u32;
        for value in pixmap.data_mut() {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            *value = (state >> 16) as u8;
        }
        pixmap
    }

    /// Reads the panel back as RGB through its PNG export.
    fn pixels(fb: &KoboFramebuffer1) -> Vec<u8> {
        let file = tempfile::NamedTempFile::new().unwrap();
        fb.save(file.path().to_str().unwrap()).unwrap();
        Pixmap::from_png(file.path()).unwrap().data
    }

    /// What drawing `frame` pixel by pixel on a white panel gives.
    fn expected(pixmap: &Pixmap, frame: &Rectangle, pt: Point, exponent: f32) -> Vec<u8> {
        let curve = tone_curve(exponent, 224.0);
        let mut reference = Pixmap::new(WIDTH, HEIGHT, 3);
        for y in frame.min.y..frame.max.y {
            for x in frame.min.x..frame.max.x {
                let mut color = pixmap.get_pixel(x as u32, y as u32);
                if has_contrast(exponent) {
                    color = color.apply(|level| curve[level as usize]);
                }
                let target = Point::new(x, y) - frame.min + pt;
                reference.set_pixel(target.x as u32, target.y as u32, color);
            }
        }
        reference.data
    }

    #[test]
    fn page_matches_drawing_pixel_by_pixel() {
        let screen = rect![0, 0, WIDTH as i32, HEIGHT as i32];
        for samples in [1, 3] {
            for exponent in [1.0, 2.5] {
                let pixmap = noise(50, 40, samples);
                let page = PageImage {
                    pixmap: &pixmap,
                    frame: rect![3, 2, 48, 39],
                    position: Point::new(9, 5),
                    contrast_exponent: exponent,
                    contrast_gray: 224.0,
                };
                let mut fb = panel();
                fb.draw_page(&screen, WHITE, &page);
                assert_eq!(
                    pixels(&fb),
                    expected(&pixmap, &page.frame, page.position, exponent),
                    "samples {samples}, exponent {exponent}"
                );
            }
        }
    }

    #[test]
    fn drawing_is_clipped_to_the_screen_and_the_pixmap() {
        let pixmap = noise(30, 30, 3);
        let mut fb = panel();
        fb.clear(WHITE);
        fb.draw_framed_pixmap(&pixmap, &rect![-5, -5, 90, 90], Point::new(40, 30));
        fb.draw_rectangle(&rect![-10, -10, 4, 4], Color::Gray(0));

        let mut reference = Pixmap::new(WIDTH, HEIGHT, 3);
        reference.draw_pixmap(&pixmap, Point::new(45, 35));
        reference.draw_rectangle(&rect![0, 0, 4, 4], Color::Gray(0));
        assert_eq!(pixels(&fb), reference.data);
    }

    #[test]
    fn invert_and_shift_match_the_generic_versions() {
        let pixmap = noise(WIDTH, HEIGHT, 3);
        let mut fb = panel();
        let mut reference = pixmap.clone();
        fb.draw_pixmap(&pixmap, Point::new(0, 0));
        for target in [&mut fb as &mut dyn Framebuffer, &mut reference] {
            target.invert_region(&rect![5, 6, 30, 20]);
            target.shift_region(&rect![20, 10, 61, 47], 0x44);
        }
        assert_eq!(pixels(&fb), reference.data);
    }

    #[test]
    fn margins_cover_what_the_inner_rectangle_leaves() {
        let outer = rect![0, 0, 20, 20];
        let inner = rect![3, 4, 15, 18];
        let mut hits = [[0u8; 20]; 20];
        for part in margins(&outer, &inner).iter().chain([&inner]) {
            for y in part.min.y..part.max.y {
                for x in part.min.x..part.max.x {
                    hits[y as usize][x as usize] += 1;
                }
            }
        }
        assert!(hits.iter().flatten().all(|&count| count == 1));
    }

    #[test]
    fn color_tiles_never_miss_color() {
        let screen = rect![0, 0, 100, 50];
        let mut tiles = ColorTiles::new(100, 50);
        assert!(tiles.any(&rect![0, 0, 1, 1]), "unknown content is color");
        tiles.clear(&screen);
        assert!(!tiles.any(&screen));

        tiles.mark_pixel(40, 20);
        assert!(tiles.any(&rect![35, 17, 36, 18]), "same tile");
        assert!(!tiles.any(&rect![0, 0, 32, 50]));

        tiles.clear(&rect![33, 16, 48, 32]);
        assert!(tiles.any(&screen), "a partly covered tile stays colored");
        tiles.clear(&rect![32, 16, 48, 32]);
        assert!(!tiles.any(&screen));

        tiles.mark(&rect![90, 40, 200, 200]);
        tiles.clear(&rect![80, 32, 100, 50]);
        assert!(!tiles.any(&screen), "edge tiles clear at the screen edge");
    }
}
