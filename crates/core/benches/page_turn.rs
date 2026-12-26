//! CPU cost of the stages of a page turn.
//!
//! - `render`: laying a page of the documentation EPUB out as a pixmap. This
//!   happens ahead of time, or in the foreground when the reader is outpaced.
//! - `compose`: drawing a full 1264×1680 page into a 32-bit framebuffer.
//!   `per_pixel` reproduces the indirect calls the Kobo framebuffer made for
//!   every pixel; `rows` is [`Surface`].
//! - `glyphs`: drawing coverage masks the size of body text, the same two ways.
//!
//! The framebuffer is ordinary memory, so these are lower bounds for a device,
//! where panel memory is slower. Panel latency is measured by `eink_update`.
//!
//! ```text
//! cargo bench -p cadmus-core --features deviceless,bench --bench page_turn
//! cadmuscli kobo bench --bench page_turn
//! ```
//!
//! `render` needs the bundled fonts. It looks for them in `CADMUS_BENCH_INSTALL_DIR`,
//! then in the installation on the device, then in the source tree, and is
//! skipped when there are none.

use cadmus_core::assets::DocumentationAssets;
use cadmus_core::document::epub::EpubDocumentStatic;
use cadmus_core::document::{Document, Location};
use cadmus_core::framebuffer::blit::{ChannelOrder, Surface, contrast_curve};
use cadmus_core::framebuffer::tiles::ColorTiles;
use cadmus_core::framebuffer::{BLACK, Color, Framebuffer, Pixmap, UpdateMode, WHITE};
use cadmus_core::geom::{Point, Rectangle};
use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use std::hint::black_box;
use std::path::PathBuf;

/// How many pages to look at for one full of text.
const SAMPLED_PAGES: usize = 60;
const WIDTH: u32 = 1264;
const HEIGHT: u32 = 1680;
const DPI: u16 = 300;
const FONT_SIZE: f32 = 11.0;
const GLYPH: (u32, u32) = (28, 36);
const GLYPHS: i32 = 1500;

type SetPixel = fn(&mut PerPixelPanel, u32, u32, [u8; 3]);
type GetPixel = fn(&PerPixelPanel, u32, u32) -> [u8; 3];

/// Stand-in for the Kobo framebuffer before rows were drawn at once.
struct PerPixelPanel {
    data: Vec<u8>,
    transform: fn(u32, u32, Color) -> Color,
    set_pixel: SetPixel,
    get_pixel: GetPixel,
}

impl PerPixelPanel {
    fn new() -> Self {
        PerPixelPanel {
            data: vec![0; (WIDTH * HEIGHT * 4) as usize],
            transform: black_box(|_, _, color| color),
            set_pixel: black_box(|panel, x, y, [r, g, b]| {
                let start = ((y * WIDTH + x) * 4) as usize;
                panel.data[start] = b;
                panel.data[start + 1] = g;
                panel.data[start + 2] = r;
            }),
            get_pixel: black_box(|panel, x, y| {
                let start = ((y * WIDTH + x) * 4) as usize;
                [
                    panel.data[start + 2],
                    panel.data[start + 1],
                    panel.data[start],
                ]
            }),
        }
    }
}

#[async_trait::async_trait(?Send)]
impl Framebuffer for PerPixelPanel {
    fn set_pixel(&mut self, x: u32, y: u32, color: Color) {
        let color = (self.transform)(x, y, color);
        (self.set_pixel)(self, x, y, color.rgb());
    }
    fn set_blended_pixel(&mut self, x: u32, y: u32, color: Color, alpha: f32) {
        if alpha >= 1.0 {
            self.set_pixel(x, y, color);
            return;
        }
        let under = Color::from_rgb(&(self.get_pixel)(self, x, y));
        let color = (self.transform)(x, y, under.lerp(color, alpha));
        (self.set_pixel)(self, x, y, color.rgb());
    }
    fn invert_region(&mut self, _rect: &Rectangle) {}
    fn shift_region(&mut self, _rect: &Rectangle, _drift: u8) {}
    fn update(&mut self, _rect: &Rectangle, _mode: UpdateMode) -> Result<u32, anyhow::Error> {
        Ok(0)
    }
    async fn wait(&self, _token: u32) -> Result<i32, anyhow::Error> {
        Ok(0)
    }
    fn save(&self, _path: &str) -> Result<(), anyhow::Error> {
        Ok(())
    }
    fn set_rotation(&mut self, _n: i8) -> Result<(u32, u32), anyhow::Error> {
        Ok((WIDTH, HEIGHT))
    }
    fn set_monochrome(&mut self, _enable: bool) {}
    fn set_dithered(&mut self, _enable: bool) {}
    fn set_inverted(&mut self, _enable: bool) {}
    fn monochrome(&self) -> bool {
        false
    }
    fn dithered(&self) -> bool {
        false
    }
    fn inverted(&self) -> bool {
        false
    }
    fn width(&self) -> u32 {
        WIDTH
    }
    fn height(&self) -> u32 {
        HEIGHT
    }
    fn rotation(&self) -> i8 {
        0
    }
}

struct RowPanel {
    data: Vec<u32>,
    tiles: ColorTiles,
}

impl RowPanel {
    fn new() -> Self {
        RowPanel {
            data: vec![0; (WIDTH * HEIGHT) as usize],
            tiles: ColorTiles::new(WIDTH, HEIGHT),
        }
    }

    fn surface(&mut self) -> Surface<'_> {
        Surface::new(
            &mut self.data,
            WIDTH as usize,
            (WIDTH, HEIGHT),
            ChannelOrder::Bgr,
            &mut self.tiles,
        )
    }
}

/// A page of text-like content: mostly white, with shades of gray at edges.
fn text_page(samples: usize) -> Pixmap {
    let mut page = Pixmap::new(WIDTH, HEIGHT, samples);
    for y in (0..HEIGHT).filter(|y| y % 48 < 24) {
        for x in (0..WIDTH).filter(|x| x % 9 < 4) {
            page.set_pixel(x, y, Color::Gray((x * 31 + y * 17) as u8));
        }
    }
    page
}

fn compose(c: &mut Criterion) {
    let screen = Rectangle::new(Point::new(0, 0), Point::new(WIDTH as i32, HEIGHT as i32));
    let origin = Point::new(0, 0);
    let mut group = c.benchmark_group("compose");
    group.throughput(Throughput::Elements((WIDTH * HEIGHT) as u64));
    group.sample_size(20);

    let rgb = text_page(3);
    let gray = text_page(1);
    let mut old: Box<dyn Framebuffer> = black_box(Box::new(PerPixelPanel::new()));
    let mut new = RowPanel::new();

    for (name, exponent) in [("plain", 1.0), ("contrast", 1.6)] {
        group.bench_function(format!("per_pixel/rgb/{name}"), |b| {
            b.iter(|| {
                per_pixel_rectangle(old.as_mut(), &screen, WHITE);
                per_pixel_page(old.as_mut(), &rgb, &screen, exponent, 224.0);
            });
        });
        for (kind, page) in [("rgb", &rgb), ("gray", &gray)] {
            group.bench_function(format!("rows/{kind}/{name}"), |b| {
                b.iter(|| {
                    let curve = contrast_curve(exponent, 224.0);
                    new.surface().copy(page, &screen, origin, curve.as_ref());
                });
            });
        }
    }
    group.finish();
}

fn per_pixel_rectangle(fb: &mut dyn Framebuffer, rect: &Rectangle, color: Color) {
    for y in rect.min.y..rect.max.y {
        for x in rect.min.x..rect.max.x {
            fb.set_pixel(x as u32, y as u32, color);
        }
    }
}

fn per_pixel_page(
    fb: &mut dyn Framebuffer,
    page: &Pixmap,
    rect: &Rectangle,
    exponent: f32,
    gray: f32,
) {
    let plain = (exponent - 1.0).abs() < f32::EPSILON;
    for y in rect.min.y as u32..rect.max.y as u32 {
        for x in rect.min.x as u32..rect.max.x as u32 {
            let color = page.get_pixel(x, y);
            let color = if plain {
                color
            } else {
                color.apply(|component| {
                    let c = component as f32;
                    if c < gray {
                        (gray * (c / gray).powf(exponent)) as u8
                    } else if c > gray {
                        let rest = 255.0 - gray;
                        (gray + rest * ((c - gray) / rest).powf(1.0 / exponent)) as u8
                    } else {
                        gray as u8
                    }
                })
            };
            fb.set_pixel(x, y, color);
        }
    }
}

fn glyph_position(index: i32) -> Point {
    Point::new((index % 40) * 31, (index / 40) * 44)
}

fn glyphs(c: &mut Criterion) {
    let (width, height) = GLYPH;
    let mask: Vec<u8> = (0..width * height)
        .map(|i| match i % 8 {
            0..=3 => 0,
            4 => 90,
            5 => 170,
            _ => 255,
        })
        .collect();
    let mut old: Box<dyn Framebuffer> = black_box(Box::new(PerPixelPanel::new()));
    let mut new = RowPanel::new();
    let mut group = c.benchmark_group("glyphs");
    group.sample_size(20);

    group.bench_function("per_pixel", |b| {
        b.iter(|| {
            for origin in (0..GLYPHS).map(glyph_position) {
                for y in 0..height {
                    for x in 0..width {
                        let alpha = mask[(y * width + x) as usize] as f32 / 255.0;
                        old.set_blended_pixel(
                            origin.x as u32 + x,
                            origin.y as u32 + y,
                            BLACK,
                            alpha,
                        );
                    }
                }
            }
        });
    });
    group.bench_function("rows", |b| {
        b.iter(|| {
            let mut surface = new.surface();
            for origin in (0..GLYPHS).map(glyph_position) {
                surface.draw_mask(&mask, width as usize, GLYPH, origin, BLACK);
            }
        });
    });
    group.finish();
}

fn install_dir() -> Option<PathBuf> {
    let source_tree = std::env::current_dir()
        .ok()
        .into_iter()
        .flat_map(|dir| dir.ancestors().map(PathBuf::from).collect::<Vec<_>>());
    std::env::var_os("CADMUS_BENCH_INSTALL_DIR")
        .map(PathBuf::from)
        .into_iter()
        .chain([PathBuf::from("/mnt/onboard/.adds/cadmus")])
        .chain(source_tree)
        .find(|dir| dir.join("fonts/Libron-Regular.ttf").exists())
}

/// Returns the page with the most words among the first ones of `doc`.
fn densest_page(doc: &mut EpubDocumentStatic) -> usize {
    std::iter::successors(Some(0), |&location| {
        doc.resolve_location(Location::Next(location))
    })
    .take(SAMPLED_PAGES)
    .collect::<Vec<_>>()
    .into_iter()
    .max_by_key(|&location| {
        doc.words(Location::Exact(location))
            .map_or(0, |(words, _)| words.len())
    })
    .expect("the document must have a page")
}

fn render(c: &mut Criterion) {
    let Some(install_dir) = install_dir() else {
        eprintln!("skipping `render`: no fonts found, set CADMUS_BENCH_INSTALL_DIR");
        return;
    };
    let bytes: &'static [u8] = Box::leak(
        DocumentationAssets::get_documentation()
            .data
            .into_owned()
            .into_boxed_slice(),
    );
    let mut doc = EpubDocumentStatic::new_from_static(bytes, &install_dir)
        .expect("the documentation EPUB must open");
    doc.layout(WIDTH, HEIGHT, FONT_SIZE, DPI);
    let location = densest_page(&mut doc);

    let mut group = c.benchmark_group("render");
    group.sample_size(20);
    group.bench_function("epub", |b| {
        b.iter(|| doc.pixmap(Location::Exact(location), 1.0, 3));
    });
    group.bench_function("words", |b| {
        b.iter(|| doc.words(Location::Exact(location)));
    });
    group.finish();
}

criterion_group!(benches, compose, glyphs, render);
criterion_main!(benches);
