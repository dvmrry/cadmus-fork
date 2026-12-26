//! Page rendering, and rendering of nearby pages ahead of time.
//!
//! A page turn is only as fast as the slowest thing the main loop has to do for
//! it, so the pages around the current one are rendered on the blocking pool
//! and handed over ready to draw.

use super::{Resource, scaling_factor};
use crate::document::{BoundedText, Document, Location};
use crate::framebuffer::{Framebuffer as _, Pixmap};
use crate::geom::{CycleDir, Rectangle};
use crate::metadata::{CroppingMargins, ZoomMode};
use rustc_hash::FxHashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

pub(super) type SharedDocument = Arc<Mutex<Box<dyn Document>>>;

/// Pause between two pages rendered in a row, so that a main loop waiting for
/// the document gets it. `Mutex` is not fair: without the pause the worker
/// would usually take the lock back first.
const LOCK_HANDOVER: Duration = Duration::from_millis(1);

/// Everything besides the document that determines how a page looks.
#[derive(Clone)]
pub(super) struct PageLayout {
    pub rect: Rectangle,
    pub cropping_margins: Option<CroppingMargins>,
    pub screen_margin_width: i32,
    pub zoom_mode: ZoomMode,
    pub color_samples: usize,
}

impl PageLayout {
    /// Renders the page at `location`.
    ///
    /// A page that can't be rendered yields a blank one of the right size.
    pub fn render(&self, doc: &mut dyn Document, location: usize) -> Resource {
        let margin = self
            .cropping_margins
            .as_ref()
            .map(|margins| margins.margin(location).clone())
            .unwrap_or_default();
        let dims = doc.dims(location).unwrap_or((3.0, 4.0));
        let scale = scaling_factor(
            &self.rect,
            &margin,
            self.screen_margin_width,
            dims,
            self.zoom_mode,
        );

        if let Some((pixmap, _)) = doc.pixmap(Location::Exact(location), scale, self.color_samples)
        {
            let pixmap = pixmap.into_gray_if_colorless();
            let frame = rect![
                (margin.left * pixmap.width as f32).ceil() as i32,
                (margin.top * pixmap.height as f32).ceil() as i32,
                ((1.0 - margin.right) * pixmap.width as f32).floor() as i32,
                ((1.0 - margin.bottom) * pixmap.height as f32).floor() as i32
            ];
            Resource {
                pixmap,
                frame,
                scale,
            }
        } else {
            let width = (dims.0 * scale).max(1.0) as u32;
            let height = (dims.1 * scale).max(1.0) as u32;
            let pixmap = Pixmap::empty(width, height, self.color_samples);
            Resource {
                frame: pixmap.rect(),
                pixmap,
                scale,
            }
        }
    }
}

/// A page rendered ahead of time.
pub(super) struct ReadyPage {
    pub resource: Resource,
    pub words: Vec<BoundedText>,
}

/// The pages to prepare after a page was shown.
pub(super) struct Request {
    pub doc: SharedDocument,
    pub layout: PageLayout,
    /// First and last locations on screen.
    pub shown: (usize, usize),
    /// Direction of reading: the page after next is prepared that way.
    pub dir: CycleDir,
    /// Locations the reader already holds.
    pub cached: Vec<usize>,
}

#[derive(Default)]
struct State {
    /// Incremented when rendered pages stop being valid.
    epoch: u64,
    /// Incremented when a newer request replaces the current one.
    ticket: u64,
    pending: Option<Request>,
    ready: FxHashMap<usize, ReadyPage>,
    neighbors: FxHashMap<(usize, bool), Option<usize>>,
}

/// Renders pages near the current one in the background.
///
/// [`request`](Self::request) only records what is needed;
/// [`launch`](Self::launch) starts the work. The reader launches after drawing,
/// so rendering never competes with the page turn that asked for it.
#[derive(Default)]
pub(super) struct Prefetcher {
    state: Arc<Mutex<State>>,
}

impl Prefetcher {
    /// Replaces the pages to prepare.
    pub fn request(&self, request: Request) {
        let mut state = lock(&self.state);
        state.ticket += 1;
        state.pending = Some(request);
    }

    /// Starts preparing the last requested pages, if that hasn't begun yet.
    pub fn launch(&self) {
        let mut state = lock(&self.state);
        let Some(request) = state.pending.take() else {
            return;
        };
        let (epoch, ticket) = (state.epoch, state.ticket);
        drop(state);
        let state = Arc::clone(&self.state);
        crate::runtime::spawn_blocking(move || prepare(&state, &request, epoch, ticket));
    }

    /// Hands over every page prepared so far.
    pub fn take_ready(&self) -> Vec<(usize, ReadyPage)> {
        lock(&self.state).ready.drain().collect()
    }

    /// Hands over the page at `location` if it is ready.
    pub fn take(&self, location: usize) -> Option<ReadyPage> {
        lock(&self.state).ready.remove(&location)
    }

    /// Returns the location next to `location` if it is already known.
    ///
    /// The outer `Option` is `None` when it has to be asked of the document,
    /// the inner one when there is no page in that direction.
    pub fn neighbor(&self, location: usize, dir: CycleDir) -> Option<Option<usize>> {
        lock(&self.state)
            .neighbors
            .get(&(location, dir == CycleDir::Next))
            .copied()
    }

    /// Discards every prepared page, including one still being rendered.
    ///
    /// Must be called after anything that changes the look or the numbering of
    /// pages, once the document has been updated.
    pub fn invalidate(&self) {
        let mut state = lock(&self.state);
        state.epoch += 1;
        state.pending = None;
        state.ready.clear();
        state.neighbors.clear();
    }
}

impl Drop for Prefetcher {
    fn drop(&mut self) {
        self.invalidate();
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|error| error.into_inner())
}

fn is_current(state: &Mutex<State>, epoch: u64, ticket: u64) -> bool {
    let state = lock(state);
    state.epoch == epoch && state.ticket == ticket
}

/// Renders the page ahead, the page behind, then the second page ahead.
fn prepare(state: &Mutex<State>, request: &Request, epoch: u64, ticket: u64) {
    let (first, last) = request.shown;
    let back = match request.dir {
        CycleDir::Next => CycleDir::Previous,
        CycleDir::Previous => CycleDir::Next,
    };
    let (ahead_from, behind_from) = match request.dir {
        CycleDir::Next => (last, first),
        CycleDir::Previous => (first, last),
    };

    let ahead = prepare_neighbor(state, request, epoch, ticket, ahead_from, request.dir);
    prepare_neighbor(state, request, epoch, ticket, behind_from, back);
    if let Some(ahead) = ahead {
        prepare_neighbor(state, request, epoch, ticket, ahead, request.dir);
    }
}

fn prepare_neighbor(
    state: &Mutex<State>,
    request: &Request,
    epoch: u64,
    ticket: u64,
    from: usize,
    dir: CycleDir,
) -> Option<usize> {
    std::thread::sleep(LOCK_HANDOVER);
    let mut doc = request.doc.lock().ok()?;
    if !is_current(state, epoch, ticket) {
        return None;
    }

    let location = doc.resolve_location(match dir {
        CycleDir::Next => Location::Next(from),
        CycleDir::Previous => Location::Previous(from),
    });
    {
        let mut state = lock(state);
        if state.epoch != epoch {
            return None;
        }
        state
            .neighbors
            .insert((from, dir == CycleDir::Next), location);
        if let Some(location) = location
            && (request.cached.contains(&location) || state.ready.contains_key(&location))
        {
            return Some(location);
        }
    }

    let location = location?;
    let page = ReadyPage {
        resource: request.layout.render(doc.as_mut(), location),
        words: doc
            .words(Location::Exact(location))
            .map(|(words, _)| words)
            .unwrap_or_default(),
    };
    let mut state = lock(state);
    if state.epoch != epoch {
        return None;
    }
    state.ready.insert(location, page);
    Some(location)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::TocEntry;
    use crate::geom::Boundary;
    use crate::metadata::TextAlign;

    /// A document of blank pages that remembers which ones were rendered.
    struct FakeDocument {
        pages: usize,
        rendered: Arc<Mutex<Vec<usize>>>,
    }

    impl Document for FakeDocument {
        fn dims(&self, _index: usize) -> Option<(f32, f32)> {
            Some((30.0, 40.0))
        }

        fn pages_count(&self) -> usize {
            self.pages
        }

        fn toc(&mut self) -> Option<Vec<TocEntry>> {
            None
        }

        fn chapter<'a>(
            &mut self,
            _offset: usize,
            _toc: &'a [TocEntry],
        ) -> Option<(&'a TocEntry, f32)> {
            None
        }

        fn chapter_relative<'a>(
            &mut self,
            _offset: usize,
            _dir: CycleDir,
            _toc: &'a [TocEntry],
        ) -> Option<&'a TocEntry> {
            None
        }

        fn words(&mut self, _loc: Location) -> Option<(Vec<BoundedText>, usize)> {
            None
        }

        fn lines(&mut self, _loc: Location) -> Option<(Vec<BoundedText>, usize)> {
            None
        }

        fn links(&mut self, _loc: Location) -> Option<(Vec<BoundedText>, usize)> {
            None
        }

        fn images(&mut self, _loc: Location) -> Option<(Vec<Boundary>, usize)> {
            None
        }

        fn pixmap(&mut self, loc: Location, scale: f32, samples: usize) -> Option<(Pixmap, usize)> {
            let location = self.resolve_location(loc)?;
            self.rendered.lock().unwrap().push(location);
            let (width, height) = self.dims(location)?;
            let pixmap = Pixmap::new((width * scale) as u32, (height * scale) as u32, samples);
            Some((pixmap, location))
        }

        fn layout(&mut self, _width: u32, _height: u32, _font_size: f32, _dpi: u16) {}
        fn set_font_family(&mut self, _family_name: &str, _search_path: &str) {}
        fn set_margin_width(&mut self, _width: i32) {}
        fn set_text_align(&mut self, _text_align: TextAlign) {}
        fn set_line_height(&mut self, _line_height: f32) {}
        fn set_hyphen_penalty(&mut self, _hyphen_penalty: i32) {}
        fn set_stretch_tolerance(&mut self, _stretch_tolerance: f32) {}
        fn set_ignore_document_css(&mut self, _ignore: bool) {}

        fn title(&self) -> Option<String> {
            None
        }

        fn author(&self) -> Option<String> {
            None
        }

        fn metadata(&self, _key: &str) -> Option<String> {
            None
        }

        fn is_reflowable(&self) -> bool {
            false
        }
    }

    struct Fixture {
        prefetcher: Prefetcher,
        doc: SharedDocument,
        rendered: Arc<Mutex<Vec<usize>>>,
    }

    impl Fixture {
        fn new(pages: usize) -> Self {
            let rendered = Arc::default();
            let doc = FakeDocument {
                pages,
                rendered: Arc::clone(&rendered),
            };
            Self {
                prefetcher: Prefetcher::default(),
                doc: Arc::new(Mutex::new(Box::new(doc))),
                rendered,
            }
        }

        fn request(&self, shown: usize, dir: CycleDir, cached: &[usize]) {
            self.prefetcher.request(Request {
                doc: Arc::clone(&self.doc),
                layout: PageLayout {
                    rect: rect![0, 0, 60, 80],
                    cropping_margins: None,
                    screen_margin_width: 0,
                    zoom_mode: ZoomMode::FitToPage,
                    color_samples: 3,
                },
                shown: (shown, shown),
                dir,
                cached: cached.to_vec(),
            });
        }

        /// Does on this thread what [`Prefetcher::launch`] does on another.
        fn run(&self) {
            let mut state = lock(&self.prefetcher.state);
            let request = state.pending.take().expect("no request");
            let (epoch, ticket) = (state.epoch, state.ticket);
            drop(state);
            prepare(&self.prefetcher.state, &request, epoch, ticket);
        }

        fn rendered(&self) -> Vec<usize> {
            self.rendered.lock().unwrap().clone()
        }
    }

    #[test]
    fn pages_are_prepared_in_reading_order() {
        let forward = Fixture::new(10);
        forward.request(5, CycleDir::Next, &[5]);
        forward.run();
        assert_eq!(forward.rendered(), [6, 4, 7]);

        let backward = Fixture::new(10);
        backward.request(5, CycleDir::Previous, &[5]);
        backward.run();
        assert_eq!(backward.rendered(), [4, 6, 3]);
    }

    #[test]
    fn known_pages_are_not_rendered_again() {
        let fixture = Fixture::new(10);
        fixture.request(5, CycleDir::Next, &[4, 5, 6]);
        fixture.run();
        assert_eq!(fixture.rendered(), [7]);

        fixture.request(5, CycleDir::Next, &[4, 5, 6]);
        fixture.run();
        assert_eq!(fixture.rendered(), [7]);
    }

    #[test]
    fn prepared_pages_match_the_layout() {
        let fixture = Fixture::new(10);
        fixture.request(0, CycleDir::Next, &[0]);
        fixture.run();

        let page = fixture.prefetcher.take(1).expect("page not ready");
        assert_eq!(page.resource.scale, 2.0);
        assert_eq!(page.resource.frame, rect![0, 0, 60, 80]);
        assert!(fixture.prefetcher.take(1).is_none());
    }

    #[test]
    fn neighbors_are_known_at_the_ends() {
        let fixture = Fixture::new(1);
        assert_eq!(fixture.prefetcher.neighbor(0, CycleDir::Next), None);
        fixture.request(0, CycleDir::Next, &[0]);
        fixture.run();
        assert_eq!(fixture.prefetcher.neighbor(0, CycleDir::Next), Some(None));
        assert_eq!(
            fixture.prefetcher.neighbor(0, CycleDir::Previous),
            Some(None)
        );
        assert!(fixture.rendered().is_empty());
    }

    #[test]
    fn invalidating_discards_everything() {
        let fixture = Fixture::new(10);
        fixture.request(5, CycleDir::Next, &[5]);
        fixture.run();
        fixture.prefetcher.invalidate();
        assert!(fixture.prefetcher.take_ready().is_empty());
        assert_eq!(fixture.prefetcher.neighbor(5, CycleDir::Next), None);
    }

    #[test]
    fn outdated_work_stops() {
        let fixture = Fixture::new(10);
        fixture.request(5, CycleDir::Next, &[5]);
        let request = lock(&fixture.prefetcher.state).pending.take().unwrap();
        fixture.prefetcher.invalidate();
        prepare(&fixture.prefetcher.state, &request, 0, 1);
        assert!(fixture.rendered().is_empty());
        assert!(fixture.prefetcher.take_ready().is_empty());
    }

    #[tokio::test]
    async fn launching_prepares_pages_in_the_background() {
        let fixture = Fixture::new(10);
        fixture.request(5, CycleDir::Next, &[5]);
        fixture.prefetcher.launch();
        tokio::time::timeout(Duration::from_secs(10), async {
            while lock(&fixture.prefetcher.state).ready.len() < 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("pages were not prepared");
        assert_eq!(fixture.rendered(), [6, 4, 7]);
    }
}
