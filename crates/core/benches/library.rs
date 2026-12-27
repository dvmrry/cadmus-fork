//! Cost of showing and searching a large library.
//!
//! Measures what the home screen waits for before it can draw: a page of books
//! in several sort orders, a page of search results, the subdirectories, and
//! the covers of one page. The library holds [`BOOKS`] generated books, a third
//! of them started and some with many annotations, in an on-disk database.
//!
//! ```text
//! cargo bench -p cadmus-core --features kobo,bench --bench library
//! ```

use std::path::{Path, PathBuf};
use std::time::Duration;

use cadmus_core::db::Database;
use cadmus_core::document::TextLocation;
use cadmus_core::document::file_extension::FileExtension;
use cadmus_core::framebuffer::Pixmap;
use cadmus_core::geom::CycleDir;
use cadmus_core::helpers::Fp;
use cadmus_core::library::Library;
use cadmus_core::metadata::{Annotation, BookQuery, Info, ReaderInfo, SortMethod};
use chrono::{DateTime, NaiveDateTime};
use criterion::{Criterion, criterion_group, criterion_main};
use tokio::runtime::Runtime;

const BOOKS: usize = 2000;
const PAGE_SIZE: usize = 8;
const COVER: (u32, u32) = (130, 180);

fn moment(seconds: usize) -> NaiveDateTime {
    DateTime::from_timestamp(1_700_000_000 + seconds as i64 * 3600, 0)
        .expect("valid timestamp")
        .naive_utc()
}

fn fingerprint(index: usize) -> Fp {
    format!("{index:064x}").parse().expect("valid fingerprint")
}

fn annotation(index: usize) -> Annotation {
    Annotation {
        note: String::new(),
        text: "A highlighted sentence of ordinary length, taken from the book.".to_string(),
        selection: [
            TextLocation::Dynamic(index * 400),
            TextLocation::Dynamic(index * 400 + 60),
        ],
        modified: moment(index),
    }
}

fn reading_state(index: usize) -> ReaderInfo {
    let annotations = if index.is_multiple_of(9) { 60 } else { 0 };
    ReaderInfo {
        opened: moment(index),
        current_page: index * 7 % 300,
        pages_count: 300,
        finished: index.is_multiple_of(6),
        annotations: (0..annotations).map(annotation).collect(),
        ..Default::default()
    }
}

fn book(index: usize) -> Info {
    let shuffled = index * 7919 % BOOKS;
    let mut info = Info {
        title: format!("The Book of Chapter {shuffled}"),
        author: format!("Author {}, Editor {}", index % 300, index % 17),
        year: (1900 + index % 120).to_string(),
        series: format!("Series {}", index % 100),
        added: moment(index),
        ..Default::default()
    };
    info.categories = [format!("Genre {}", index % 12), "Fiction".to_string()].into();
    info.file.path = PathBuf::from(format!("Shelf {}/{shuffled}.epub", index % 40));
    info.file.kind = Some(FileExtension::Epub);
    info.file.size = 400_000 + index as u64;
    if index.is_multiple_of(3) {
        let reader = reading_state(index);
        info.reader = Some(reader.clone());
        info.reader_info = Some(reader);
    }
    info
}

fn cover(index: usize) -> Vec<u8> {
    let mut pixmap = Pixmap::new(COVER.0, COVER.1, 3);
    for (offset, value) in pixmap.data_mut().iter_mut().enumerate() {
        *value = ((offset / 390) ^ (offset * (index % 7 + 1) / 50)) as u8;
    }
    pixmap.to_png_bytes().expect("cover encodes")
}

async fn fill(dir: &Path) -> Library {
    let database = Database::new(dir.join("cadmus.sqlite"))
        .await
        .expect("database opens");
    database.init_schema().await.expect("schema applies");
    let library = Library::new(dir.join("books"), &database, "bench")
        .await
        .expect("library registers");
    let books: Vec<Info> = (0..BOOKS).map(book).collect();
    let entries: Vec<(Fp, &Info)> = books
        .iter()
        .enumerate()
        .map(|(index, info)| (fingerprint(index), info))
        .collect();
    library
        .db
        .batch_insert_books(library.library_id, &entries)
        .await
        .expect("books insert");
    library
        .db
        .compute_sort_keys(library.library_id)
        .await
        .expect("sort keys compute");
    for index in 0..200 {
        library
            .db
            .save_thumbnail(fingerprint(index), &cover(index))
            .await
            .expect("cover saves");
    }
    library
}

fn scratch_dir() -> tempfile::TempDir {
    match std::env::var_os("CADMUS_BENCH_DIR") {
        Some(dir) => tempfile::tempdir_in(dir),
        None => tempfile::tempdir(),
    }
    .expect("scratch directory")
}

fn browse(c: &mut Criterion) {
    let runtime = Runtime::new().expect("runtime starts");
    let dir = scratch_dir();
    let mut library = runtime.block_on(fill(dir.path()));
    let home = library.home.clone();
    let shelf = home.join("Shelf 3");
    let mut group = c.benchmark_group("library");

    for (name, method) in [
        ("opened", SortMethod::Opened),
        ("title", SortMethod::Title),
        ("progress", SortMethod::Progress),
    ] {
        library.set_sort(method, method.reverse_order());
        for (position, page) in [("first", 0), ("middle", BOOKS / PAGE_SIZE / 2)] {
            group.bench_function(format!("page_{name}_{position}"), |b| {
                b.iter(|| {
                    runtime
                        .block_on(library.page(&home, None, page, PAGE_SIZE))
                        .expect("page loads")
                })
            });
        }
    }

    group.bench_function("page_in_directory", |b| {
        b.iter(|| runtime.block_on(library.page(&shelf, None, 0, PAGE_SIZE)))
    });
    for (name, text) in [
        ("common", "book"),
        ("rare", "chapter 1234"),
        ("annotated", "'A"),
    ] {
        let query = BookQuery::new(text);
        group.bench_function(format!("search_{name}"), |b| {
            b.iter(|| runtime.block_on(library.page(&home, query.as_ref(), 0, PAGE_SIZE)))
        });
    }
    group.bench_function("directories", |b| {
        b.iter(|| runtime.block_on(library.list(&home, None, true)))
    });
    group.bench_function("next_status_change", |b| {
        b.iter(|| {
            runtime.block_on(library.neighbor_status_change_page(
                &home,
                None,
                0,
                PAGE_SIZE,
                CycleDir::Next,
            ))
        })
    });

    let covered: Vec<PathBuf> = (0..PAGE_SIZE).map(|index| book(index).file.path).collect();
    group.bench_function("covers", |b| {
        b.iter(|| {
            runtime.block_on(async {
                for path in &covered {
                    library.thumbnail_preview(path).await.expect("cover loads");
                }
            })
        })
    });
    group.finish();
}

fn config() -> Criterion {
    Criterion::default()
        .sample_size(20)
        .warm_up_time(Duration::from_millis(300))
        .measurement_time(Duration::from_secs(2))
}

criterion_group! {
    name = benches;
    config = config();
    targets = browse
}
criterion_main!(benches);
