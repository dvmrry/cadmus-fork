//! CPU cost of a page turn on a Libra Colour sized screen.
//!
//! `compose` covers the work between a turn and the panel update: drawing an
//! already rendered page into the real 32-bit Kobo framebuffer type, backed by
//! memory instead of the panel. `overlay` covers selections and highlights.
//! `document` covers producing a page: rendering it and extracting its words,
//! using the documentation EPUB embedded in the crate.
//!
//! No panel is touched, so it runs on the host as well as on a Kobo. The
//! `document` group needs the bundled fonts; set `CADMUS_BENCH_INSTALL_DIR` to a
//! directory with a `fonts` folder. It is skipped when that is missing.
//!
//! ```text
//! cargo bench -p cadmus-core --features kobo,bench --bench page_turn
//! ```

use std::hint::black_box;
use std::path::PathBuf;
use std::time::Duration;

use cadmus_core::assets::DocumentationAssets;
use cadmus_core::document::epub::EpubDocumentStatic;
use cadmus_core::document::{Document, Location};
use cadmus_core::framebuffer::{BLACK, Framebuffer, KoboFramebuffer1, PageImage, Pixmap, WHITE};
use cadmus_core::geom::{BorderSpec, CornerSpec, Point, Rectangle};
use criterion::{Criterion, criterion_group, criterion_main};

const WIDTH: u32 = 1264;
const HEIGHT: u32 = 1680;
const MARK: u8 = 13;
const DPI: u16 = 300;

fn screen() -> Box<dyn Framebuffer> {
    Box::new(KoboFramebuffer1::in_memory(WIDTH, HEIGHT, MARK, 3).expect("memory framebuffer"))
}

/// A page of thin dark strokes on white, roughly as dense as text.
fn page(samples: usize) -> Pixmap {
    let mut pixmap = Pixmap::new(WIDTH, HEIGHT, samples);
    for (index, value) in pixmap.data_mut().iter_mut().enumerate() {
        let pixel = index / samples;
        if pixel % 11 < 3 && (pixel / WIDTH as usize) % 40 < 24 {
            *value = (pixel % 7 * 36) as u8;
        }
    }
    pixmap
}

fn full() -> Rectangle {
    Rectangle::new(Point::new(0, 0), Point::new(WIDTH as i32, HEIGHT as i32))
}

fn compose(c: &mut Criterion) {
    let mut group = c.benchmark_group("compose");
    let mut fb = screen();
    let rect = full();
    let color_page = page(3);
    let gray_page = page(1);
    group.bench_function("clear", |b| b.iter(|| fb.draw_rectangle(&rect, WHITE)));
    for (name, pixmap) in [("rgb", &color_page), ("gray", &gray_page)] {
        group.bench_function(format!("page_{name}"), |b| {
            b.iter(|| {
                fb.draw_framed_pixmap_contrast(black_box(pixmap), &rect, rect.min, 1.0, 224.0)
            })
        });
        group.bench_function(format!("page_{name}_contrast"), |b| {
            b.iter(|| {
                fb.draw_framed_pixmap_contrast(black_box(pixmap), &rect, rect.min, 2.0, 224.0)
            })
        });
    }
    for (name, pixmap) in [("rgb", &color_page), ("gray", &gray_page)] {
        let image = PageImage {
            pixmap,
            frame: rect,
            position: rect.min,
            contrast_exponent: 1.0,
            contrast_gray: 224.0,
        };
        group.bench_function(format!("whole_turn_{name}"), |b| {
            b.iter(|| fb.draw_page(&rect, WHITE, black_box(&image)))
        });
    }
    group.finish();
}

/// The background of a large menu and of a keyboard's worth of keys.
fn widgets(c: &mut Criterion) {
    let mut group = c.benchmark_group("widgets");
    let mut fb = screen();
    let border = BorderSpec {
        thickness: 3,
        color: BLACK,
    };
    let menu = Rectangle::new(Point::new(300, 100), Point::new(1140, 1100));
    group.bench_function("menu", |b| {
        b.iter(|| {
            fb.draw_rounded_rectangle_with_border(
                black_box(&menu),
                &CornerSpec::Uniform(16),
                &border,
                &WHITE,
            )
        })
    });
    group.bench_function("menu_patterned", |b| {
        b.iter(|| {
            fb.draw_rounded_rectangle_with_border(
                black_box(&menu),
                &CornerSpec::Uniform(16),
                &border,
                &|_, _| WHITE,
            )
        })
    });
    group.bench_function("keys", |b| {
        b.iter(|| {
            for index in 0..44 {
                let corner = Point::new(index % 11 * 114, 1200 + index / 11 * 110);
                let key = Rectangle::new(corner, corner + Point::new(100, 100));
                fb.draw_rounded_rectangle_with_border(
                    black_box(&key),
                    &CornerSpec::Uniform(12),
                    &border,
                    &WHITE,
                );
            }
        })
    });
    group.finish();
}

fn overlay(c: &mut Criterion) {
    let mut group = c.benchmark_group("overlay");
    let mut fb = screen();
    let paragraph = Rectangle::new(Point::new(80, 400), Point::new(1180, 800));
    group.bench_function("invert_paragraph", |b| {
        b.iter(|| fb.invert_region(black_box(&paragraph)))
    });
    group.bench_function("shift_paragraph", |b| {
        b.iter(|| fb.shift_region(black_box(&paragraph), 1))
    });
    group.finish();
}

/// The page with the most words among an even sample of the document.
fn densest_page(doc: &mut EpubDocumentStatic) -> usize {
    let mut densest = (0, 0);
    for index in (0..doc.pages_count()).step_by(4096) {
        if let Some((words, location)) = doc.words(Location::Exact(index)) {
            densest = densest.max((words.len(), location));
        }
    }
    assert!(densest.0 > 100, "expected a dense text page");
    densest.1
}

fn document(c: &mut Criterion) {
    let install_dir = PathBuf::from(
        std::env::var("CADMUS_BENCH_INSTALL_DIR").unwrap_or_else(|_| "../..".to_string()),
    );
    let Some(epub) = DocumentationAssets::get("Cadmus Documentation.epub") else {
        return;
    };
    let bytes: &'static [u8] = Box::leak(epub.data.into_owned().into_boxed_slice());
    let Ok(mut doc) = EpubDocumentStatic::new_from_static(bytes, &install_dir) else {
        eprintln!("skipping document benchmarks: no fonts under {install_dir:?}");
        return;
    };
    doc.layout(WIDTH, HEIGHT, 11.0, DPI);
    let location = densest_page(&mut doc);
    let mut group = c.benchmark_group("document");
    for samples in [1, 3] {
        group.bench_function(format!("render_page_{samples}"), |b| {
            b.iter(|| doc.pixmap(Location::Exact(location), 1.0, samples))
        });
    }
    group.bench_function("words", |b| b.iter(|| doc.words(Location::Exact(location))));
    group.finish();
}

fn config() -> Criterion {
    Criterion::default()
        .sample_size(20)
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(2))
}

criterion_group! {
    name = benches;
    config = config();
    targets = compose, widgets, overlay, document
}
criterion_main!(benches);
