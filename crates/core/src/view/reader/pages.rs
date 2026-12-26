//! Pages rendered ahead of time.
//!
//! Rendering a page and extracting its words is the slowest part of a page turn
//! that is under our control, so the reader keeps the neighbours of the current
//! page ready. A [`PageAhead`] job renders them on the blocking pool, which
//! leaves the main loop free to handle input.
//!
//! Two counters keep the shared state honest. A new *request* supersedes the
//! previous one: its job stops before the next page, so a turn never waits
//! behind work it no longer needs. A new *generation* means that finished pages
//! are wrong, for example after a font size change; pages from an earlier
//! generation are dropped, including those still being rendered.

use super::{Resource, scaling_factor};
use crate::document::{BoundedText, Document, Location};
use crate::framebuffer::{Framebuffer as _, Pixmap};
use crate::geom::{CycleDir, Rectangle};
use crate::metadata::{CroppingMargins, ZoomMode};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

/// Dimensions to lay out a page that the document can't measure.
const FALLBACK_DIMS: (f32, f32) = (3.0, 4.0);

/// Finished pages kept around, on top of the reader's own cache.
const MAX_READY: usize = 4;

pub(super) type SharedDocument = Arc<Mutex<Box<dyn Document>>>;

/// A rendered page and its words.
pub(super) struct PreparedPage {
    pub resource: Resource,
    pub words: Vec<BoundedText>,
}

/// Everything a rendered page depends on besides the document.
#[derive(Clone)]
pub(super) struct PageSpec {
    pub rect: Rectangle,
    pub margin_width: i32,
    pub zoom_mode: ZoomMode,
    pub cropping_margins: Option<CroppingMargins>,
    pub color_samples: usize,
}

impl PageSpec {
    /// Renders the page at `location` and extracts its words.
    pub(super) fn prepare(&self, doc: &mut dyn Document, location: usize) -> PreparedPage {
        let cropping_margin = self
            .cropping_margins
            .as_ref()
            .map(|margins| margins.margin(location).clone())
            .unwrap_or_default();
        let dims = doc.dims(location).unwrap_or(FALLBACK_DIMS);
        let scale = scaling_factor(
            &self.rect,
            &cropping_margin,
            self.margin_width,
            dims,
            self.zoom_mode,
        );
        let resource = match doc.pixmap(Location::Exact(location), scale, self.color_samples) {
            Some((pixmap, _)) => {
                let pixmap = pixmap.into_grayscale_if_colorless();
                let (width, height) = (pixmap.width as f32, pixmap.height as f32);
                Resource {
                    frame: rect![
                        (cropping_margin.left * width).ceil() as i32,
                        (cropping_margin.top * height).ceil() as i32,
                        ((1.0 - cropping_margin.right) * width).floor() as i32,
                        ((1.0 - cropping_margin.bottom) * height).floor() as i32
                    ],
                    pixmap,
                    scale,
                }
            }
            None => {
                let pixmap = Pixmap::empty(
                    (dims.0 * scale).max(1.0) as u32,
                    (dims.1 * scale).max(1.0) as u32,
                    1,
                );
                Resource {
                    frame: pixmap.rect(),
                    pixmap,
                    scale,
                }
            }
        };
        let words = doc
            .words(Location::Exact(location))
            .map(|(words, _)| words)
            .unwrap_or_default();
        PreparedPage { resource, words }
    }
}

#[derive(Default)]
struct State {
    generation: u64,
    request: u64,
    ready: BTreeMap<usize, PreparedPage>,
}

/// Pages rendered ahead, shared between the reader and its background job.
#[derive(Clone, Default)]
pub(super) struct ReadyPages(Arc<Mutex<State>>);

impl ReadyPages {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Takes the finished page at `location`, if there is one.
    pub(super) fn take(&self, location: usize) -> Option<PreparedPage> {
        self.state().ready.remove(&location)
    }

    /// Takes every finished page.
    pub(super) fn take_all(&self) -> BTreeMap<usize, PreparedPage> {
        std::mem::take(&mut self.state().ready)
    }

    /// Asks the running job to stop after the page it is on. Finished pages
    /// stay available.
    pub(super) fn supersede(&self) {
        self.state().request += 1;
    }

    /// Drops all finished pages, and the one in progress when it completes.
    pub(super) fn invalidate(&self) {
        let mut state = self.state();
        state.generation += 1;
        state.request += 1;
        state.ready.clear();
    }

    /// Starts a new request for the pages around the ones on screen.
    pub(super) fn request(&self, doc: SharedDocument, spec: PageSpec, around: Around) -> PageAhead {
        let mut state = self.state();
        state.request += 1;
        PageAhead {
            pages: self.clone(),
            generation: state.generation,
            request: state.request,
            doc,
            spec,
            around,
        }
    }
}

/// Which pages are on screen and where the reader is heading.
pub(super) struct Around {
    pub first: usize,
    pub last: usize,
    pub direction: CycleDir,
    /// Pages the reader holds already.
    pub cached: Vec<usize>,
}

/// A pending request, to be run on the blocking pool.
pub(super) struct PageAhead {
    pages: ReadyPages,
    generation: u64,
    request: u64,
    doc: SharedDocument,
    spec: PageSpec,
    around: Around,
}

impl PageAhead {
    /// Renders two pages in the reading direction, then one the other way.
    pub(super) fn run(self) {
        let Around { first, last, .. } = self.around;
        let (ahead, behind): ([Step; 2], Step) = match self.around.direction {
            CycleDir::Next => ([Location::Next; 2], Location::Previous),
            CycleDir::Previous => ([Location::Previous; 2], Location::Next),
        };
        let (start, back) = match self.around.direction {
            CycleDir::Next => (last, first),
            CycleDir::Previous => (first, last),
        };

        let mut location = Some(start);
        for step in ahead {
            location = location.and_then(|from| self.prepare(step(from)));
        }
        self.prepare(behind(back));
    }

    fn is_current(&self) -> bool {
        self.pages.state().request == self.request
    }

    /// Prepares the page at `location` unless it is ready or the request was
    /// superseded. Returns where the page is, to step further from it.
    ///
    /// The page is published before the document is released: a turn to it that
    /// was waiting for the document then finds it finished.
    fn prepare(&self, location: Location) -> Option<usize> {
        if !self.is_current() {
            return None;
        }
        let mut doc = self.doc.lock().ok()?;
        if !self.is_current() {
            return None;
        }
        let location = doc.resolve_location(location)?;
        if self.around.cached.contains(&location)
            || self.pages.state().ready.contains_key(&location)
        {
            return Some(location);
        }
        let page = self.spec.prepare(doc.as_mut(), location);
        let mut state = self.pages.state();
        if state.generation == self.generation {
            state.ready.insert(location, page);
            while state.ready.len() > MAX_READY {
                let distance = |candidate: &usize| candidate.abs_diff(self.around.first);
                let farthest = state.ready.keys().copied().max_by_key(distance);
                farthest.and_then(|key| state.ready.remove(&key));
            }
        }
        Some(location)
    }
}

type Step = fn(usize) -> Location;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::TocEntry;
    use crate::geom::Boundary;
    use crate::metadata::TextAlign;

    /// A document of blank pages that remembers which ones were rendered.
    struct Blank {
        rendered: Arc<Mutex<Vec<usize>>>,
        on_render: Box<dyn Fn() + Send + Sync>,
    }

    impl Document for Blank {
        fn dims(&self, _index: usize) -> Option<(f32, f32)> {
            Some((30.0, 40.0))
        }
        fn pages_count(&self) -> usize {
            10
        }
        fn toc(&mut self) -> Option<Vec<TocEntry>> {
            None
        }
        fn chapter<'a>(&mut self, _: usize, _: &'a [TocEntry]) -> Option<(&'a TocEntry, f32)> {
            None
        }
        fn chapter_relative<'a>(
            &mut self,
            _: usize,
            _: CycleDir,
            _: &'a [TocEntry],
        ) -> Option<&'a TocEntry> {
            None
        }
        fn words(&mut self, _: Location) -> Option<(Vec<BoundedText>, usize)> {
            None
        }
        fn lines(&mut self, _: Location) -> Option<(Vec<BoundedText>, usize)> {
            None
        }
        fn links(&mut self, _: Location) -> Option<(Vec<BoundedText>, usize)> {
            None
        }
        fn images(&mut self, _: Location) -> Option<(Vec<Boundary>, usize)> {
            None
        }
        fn pixmap(&mut self, loc: Location, _: f32, samples: usize) -> Option<(Pixmap, usize)> {
            let location = self.resolve_location(loc)?;
            self.rendered.lock().unwrap().push(location);
            (self.on_render)();
            Some((Pixmap::new(30, 40, samples), location))
        }
        fn layout(&mut self, _: u32, _: u32, _: f32, _: u16) {}
        fn set_font_family(&mut self, _: &str, _: &str) {}
        fn set_margin_width(&mut self, _: i32) {}
        fn set_text_align(&mut self, _: TextAlign) {}
        fn set_line_height(&mut self, _: f32) {}
        fn set_hyphen_penalty(&mut self, _: i32) {}
        fn set_stretch_tolerance(&mut self, _: f32) {}
        fn set_ignore_document_css(&mut self, _: bool) {}
        fn title(&self) -> Option<String> {
            None
        }
        fn author(&self) -> Option<String> {
            None
        }
        fn metadata(&self, _: &str) -> Option<String> {
            None
        }
        fn is_reflowable(&self) -> bool {
            false
        }
    }

    fn spec() -> PageSpec {
        PageSpec {
            rect: rect![0, 0, 30, 40],
            margin_width: 0,
            zoom_mode: ZoomMode::FitToPage,
            cropping_margins: None,
            color_samples: 3,
        }
    }

    fn around(page: usize, direction: CycleDir) -> Around {
        Around {
            first: page,
            last: page,
            direction,
            cached: vec![page],
        }
    }

    fn document(
        on_render: impl Fn() + Send + Sync + 'static,
    ) -> (SharedDocument, Arc<Mutex<Vec<usize>>>) {
        let rendered = Arc::new(Mutex::new(Vec::new()));
        let doc: Box<dyn Document> = Box::new(Blank {
            rendered: Arc::clone(&rendered),
            on_render: Box::new(on_render),
        });
        (Arc::new(Mutex::new(doc)), rendered)
    }

    #[test]
    fn prepares_in_reading_order_and_stops_at_the_ends() {
        for (page, direction, expected) in [
            (4, CycleDir::Next, vec![5, 6, 3]),
            (4, CycleDir::Previous, vec![3, 2, 5]),
            (8, CycleDir::Next, vec![9, 7]),
            (0, CycleDir::Previous, vec![1]),
        ] {
            let (doc, rendered) = document(|| ());
            ReadyPages::default()
                .request(doc, spec(), around(page, direction))
                .run();
            assert_eq!(*rendered.lock().unwrap(), expected);
        }
    }

    #[test]
    fn finished_pages_are_gray_when_they_have_no_color_and_not_rendered_twice() {
        let (doc, rendered) = document(|| ());
        let pages = ReadyPages::default();
        for _ in 0..2 {
            pages
                .request(Arc::clone(&doc), spec(), around(4, CycleDir::Next))
                .run();
        }
        assert_eq!(rendered.lock().unwrap().len(), 3);
        assert!(pages.take(5).unwrap().resource.pixmap.is_grayscale());
        assert!(pages.take(5).is_none());
    }

    #[test]
    fn superseded_request_keeps_the_page_in_progress_and_stops() {
        let pages = ReadyPages::default();
        let interrupt = pages.clone();
        let (doc, rendered) = document(move || interrupt.supersede());
        pages.request(doc, spec(), around(4, CycleDir::Next)).run();
        assert_eq!(*rendered.lock().unwrap(), [5]);
        assert!(pages.take(5).is_some());
    }

    #[test]
    fn invalidated_page_in_progress_is_dropped() {
        let pages = ReadyPages::default();
        let interrupt = pages.clone();
        let (doc, rendered) = document(move || interrupt.invalidate());
        pages.request(doc, spec(), around(4, CycleDir::Next)).run();
        assert_eq!(*rendered.lock().unwrap(), [5]);
        assert!(pages.take_all().is_empty());
    }
}
