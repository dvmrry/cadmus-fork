//! Page rendering, and rendering of nearby pages ahead of time.
//!
//! A page turn is only as fast as the slowest thing the main loop has to do for
//! it, so the pages around the current one are rendered on the blocking pool
//! and handed over ready to draw.

use super::{Resource, scaling_factor};
use crate::device::inhibitor::{Inhibitor, Kind, SoftSuspendName};
use crate::document::{BoundedText, Document, Location, TocEntry};
use crate::framebuffer::{Framebuffer as _, Pixmap};
use crate::geom::{Boundary, CycleDir, Rectangle};
use crate::metadata::{CroppingMargins, ZoomMode};
use rustc_hash::FxHashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

pub(super) type SharedDocument = Arc<Mutex<Box<dyn Document>>>;

/// Pause between two pages rendered in a row, so that a main loop waiting for
/// the document gets it. `Mutex` is not fair: without the pause the worker
/// would usually take the lock back first.
const LOCK_HANDOVER: Duration = Duration::from_millis(1);

/// How many pages' links, chapters and neighbors are remembered before those
/// that aren't close to the current one are forgotten.
const MAX_KNOWN_PAGES: usize = 100;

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

/// What showing or tapping a page needs to know besides its picture.
#[derive(Default)]
struct PageDetails {
    links: Vec<BoundedText>,
    /// Only looked up for [`Request::with_images`].
    images: Option<Vec<Boundary>>,
    /// Only looked up for [`Request::chapters`].
    chapter: Option<ChapterPosition>,
}

/// Title of the chapter a page belongs to and how far into it the page is.
///
/// Both are empty for a page outside of any chapter.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct ChapterPosition {
    pub title: String,
    pub progress: f32,
}

impl ChapterPosition {
    pub fn find(doc: &mut dyn Document, location: usize, toc: Option<&[TocEntry]>) -> Self {
        toc.and_then(|toc| doc.chapter(location, toc))
            .map(|(chapter, progress)| ChapterPosition {
                title: chapter.title.clone(),
                progress,
            })
            .unwrap_or_default()
    }
}

/// Where the bottom bar's chapter comes from.
pub(super) enum Chapters {
    /// No bottom bar is shown.
    Unneeded,
    /// The table of contents kept with the book.
    Known(Vec<TocEntry>),
    /// The document has to be asked for its table of contents.
    FromDocument,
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
    /// Images are drawn differently, so the reader needs to know where they are.
    pub with_images: bool,
    pub chapters: Chapters,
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
    details: FxHashMap<usize, PageDetails>,
}

impl State {
    /// Keeps what is known about pages from growing with the length of the
    /// book.
    fn forget_distant_pages(&mut self, request: &Request) {
        if self.details.len() <= MAX_KNOWN_PAGES && self.neighbors.len() <= 2 * MAX_KNOWN_PAGES {
            return;
        }
        let State {
            ready,
            neighbors,
            details,
            ..
        } = self;
        let is_near = |location: &usize| {
            *location == request.shown.0
                || *location == request.shown.1
                || request.cached.contains(location)
                || ready.contains_key(location)
        };
        neighbors.retain(|(location, _), _| is_near(location));
        details.retain(|location, _| is_near(location));
    }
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
    /// Asks the current work to stop after the page it is on.
    ///
    /// To be called before waiting for the document. Pages that are ready stay
    /// available.
    pub fn supersede(&self) {
        lock(&self.state).ticket += 1;
    }

    /// Replaces the pages to prepare.
    pub fn request(&self, request: Request) {
        let mut state = lock(&self.state);
        state.ticket += 1;
        state.forget_distant_pages(&request);
        state.pending = Some(request);
    }

    /// Starts preparing the last requested pages, if that hasn't begun yet.
    ///
    /// A lease keeps the kernel from sleeping on its own meanwhile. Putting the
    /// device to sleep deliberately doesn't wait for this; the work goes on
    /// after waking up.
    pub fn launch(&self, inhibitor: &Arc<Inhibitor>) {
        let mut state = lock(&self.state);
        let Some(request) = state.pending.take() else {
            return;
        };
        let (epoch, ticket) = (state.epoch, state.ticket);
        drop(state);
        let state = Arc::clone(&self.state);
        let inhibitor = Arc::clone(inhibitor);
        crate::runtime::spawn(async move {
            let _lease = inhibitor
                .acquire(Kind::SoftSuspend, SoftSuspendName::Reader)
                .await
                .inspect_err(|e| tracing::warn!(error = %e, "preparing pages without a lease"));
            crate::runtime::spawn_blocking(move || prepare(&state, request, epoch, ticket))
                .await
                .ok();
        });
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

    /// Returns the links on the page at `location` if they are known.
    pub fn links(&self, location: usize) -> Option<Vec<BoundedText>> {
        let state = lock(&self.state);
        Some(state.details.get(&location)?.links.clone())
    }

    /// Returns where the images of the page at `location` are, if known.
    pub fn images(&self, location: usize) -> Option<Vec<Boundary>> {
        lock(&self.state).details.get(&location)?.images.clone()
    }

    /// Returns the chapter of the page at `location` if it is known.
    pub fn chapter(&self, location: usize) -> Option<ChapterPosition> {
        lock(&self.state).details.get(&location)?.chapter.clone()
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
        state.details.clear();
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

fn opposite(dir: CycleDir) -> CycleDir {
    match dir {
        CycleDir::Next => CycleDir::Previous,
        CycleDir::Previous => CycleDir::Next,
    }
}

fn resolve_neighbor(doc: &mut dyn Document, from: usize, dir: CycleDir) -> Option<usize> {
    doc.resolve_location(match dir {
        CycleDir::Next => Location::Next(from),
        CycleDir::Previous => Location::Previous(from),
    })
}

/// Renders the page ahead, the page behind, then the second page ahead.
fn prepare(state: &Mutex<State>, mut request: Request, epoch: u64, ticket: u64) {
    let (first, last) = request.shown;
    let (ahead_from, behind_from) = match request.dir {
        CycleDir::Next => (last, first),
        CycleDir::Previous => (first, last),
    };
    let dir = request.dir;

    prepare_shown(state, &mut request, epoch, ticket);
    let ahead = prepare_neighbor(state, &mut request, epoch, ticket, ahead_from, dir);
    prepare_neighbor(
        state,
        &mut request,
        epoch,
        ticket,
        behind_from,
        opposite(dir),
    );
    if let Some(ahead) = ahead {
        prepare_neighbor(state, &mut request, epoch, ticket, ahead, dir);
    }
}

/// Looks up the details of the pages on screen, so that tapping them doesn't
/// have to wait for the document.
fn prepare_shown(state: &Mutex<State>, request: &mut Request, epoch: u64, ticket: u64) {
    let (first, last) = request.shown;
    let shared = Arc::clone(&request.doc);
    for location in [Some(first), (last != first).then_some(last)]
        .into_iter()
        .flatten()
    {
        let Ok(mut doc) = shared.lock() else {
            return;
        };
        if !is_current(state, epoch, ticket) {
            return;
        }
        look_up_details(state, request, epoch, doc.as_mut(), location);
    }
}

/// Finds what is missing of the details of the page at `location`.
fn look_up_details(
    state: &Mutex<State>,
    request: &mut Request,
    epoch: u64,
    doc: &mut dyn Document,
    location: usize,
) {
    let (is_known, needs_images, needs_chapter) = {
        let state = lock(state);
        let known = state.details.get(&location);
        (
            known.is_some(),
            request.with_images && known.is_none_or(|details| details.images.is_none()),
            !matches!(request.chapters, Chapters::Unneeded)
                && known.is_none_or(|details| details.chapter.is_none()),
        )
    };

    let exact = Location::Exact(location);
    let links = (!is_known).then(|| doc.links(exact.clone()).map_or_else(Vec::new, |(l, _)| l));
    let images = needs_images.then(|| doc.images(exact).map_or_else(Vec::new, |(i, _)| i));
    let chapter = needs_chapter.then(|| {
        if matches!(request.chapters, Chapters::FromDocument) {
            request.chapters = Chapters::Known(doc.toc().unwrap_or_default());
        }
        let toc = match &request.chapters {
            Chapters::Known(toc) => Some(toc.as_slice()),
            Chapters::Unneeded | Chapters::FromDocument => None,
        };
        ChapterPosition::find(doc, location, toc)
    });

    let mut state = lock(state);
    if state.epoch != epoch {
        return;
    }
    let details = state.details.entry(location).or_default();
    if let Some(links) = links {
        details.links = links;
    }
    details.images = images.or(details.images.take());
    details.chapter = chapter.or(details.chapter.take());
}

fn prepare_neighbor(
    state: &Mutex<State>,
    request: &mut Request,
    epoch: u64,
    ticket: u64,
    from: usize,
    dir: CycleDir,
) -> Option<usize> {
    std::thread::sleep(LOCK_HANDOVER);
    let shared = Arc::clone(&request.doc);
    let mut doc = shared.lock().ok()?;
    if !is_current(state, epoch, ticket) {
        return None;
    }

    let location = resolve_neighbor(doc.as_mut(), from, dir);
    let way_back = location.map(|location| {
        let back = opposite(dir);
        (
            (location, back == CycleDir::Next),
            resolve_neighbor(doc.as_mut(), location, back),
        )
    });
    let is_ready = {
        let mut state = lock(state);
        if state.epoch != epoch {
            return None;
        }
        state
            .neighbors
            .insert((from, dir == CycleDir::Next), location);
        state.neighbors.extend(way_back);
        location.is_some_and(|location| {
            request.cached.contains(&location) || state.ready.contains_key(&location)
        })
    };

    let location = location?;
    look_up_details(state, request, epoch, doc.as_mut(), location);
    if is_ready {
        return Some(location);
    }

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
    use crate::context::test_helpers::create_test_context;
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
            Some(vec![TocEntry {
                title: "Only chapter".to_string(),
                location: Location::Exact(0),
                index: 0,
                children: Vec::new(),
            }])
        }

        fn chapter<'a>(
            &mut self,
            offset: usize,
            toc: &'a [TocEntry],
        ) -> Option<(&'a TocEntry, f32)> {
            Some((toc.first()?, offset as f32 / self.pages as f32))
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
            Some((vec![rect![1, 2, 3, 4].to_boundary()], 0))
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
                with_images: false,
                chapters: Chapters::FromDocument,
            });
        }

        /// Does on this thread what [`Prefetcher::launch`] does on another.
        fn run(&self) {
            let mut state = lock(&self.prefetcher.state);
            let request = state.pending.take().expect("no request");
            let (epoch, ticket) = (state.epoch, state.ticket);
            drop(state);
            prepare(&self.prefetcher.state, request, epoch, ticket);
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
    fn distant_pages_are_forgotten() {
        let pages = 3 * MAX_KNOWN_PAGES;
        let fixture = Fixture::new(pages);
        for shown in 0..pages {
            fixture.request(shown, CycleDir::Next, &[shown]);
            fixture.run();
            fixture.prefetcher.take_ready();
            assert!(fixture.prefetcher.links(shown).is_some());
        }
        let state = lock(&fixture.prefetcher.state);
        assert!(state.details.len() <= MAX_KNOWN_PAGES + 4);
        assert!(state.neighbors.len() <= 2 * MAX_KNOWN_PAGES + 8);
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
        assert!(fixture.prefetcher.links(6).is_none());
    }

    #[test]
    fn a_prepared_page_comes_with_all_a_turn_to_it_needs() {
        let fixture = Fixture::new(10);
        fixture.request(5, CycleDir::Next, &[5]);
        fixture.run();

        let prefetcher = &fixture.prefetcher;
        assert_eq!(prefetcher.neighbor(6, CycleDir::Next), Some(Some(7)));
        assert_eq!(prefetcher.neighbor(6, CycleDir::Previous), Some(Some(5)));
        for location in 4..=7 {
            assert!(prefetcher.links(location).is_some(), "{location}");
            let chapter = prefetcher.chapter(location).expect("chapter is known");
            assert_eq!(chapter.title, "Only chapter");
            assert_eq!(chapter.progress, location as f32 / 10.0);
        }
        assert!(prefetcher.links(8).is_none());
        assert!(prefetcher.images(6).is_none(), "nobody asked for them");
    }

    #[test]
    fn details_wanted_later_are_added_to_known_pages() {
        let fixture = Fixture::new(10);
        fixture.request(5, CycleDir::Next, &[5]);
        fixture.run();
        fixture.request(5, CycleDir::Next, &[4, 5, 6, 7]);
        if let Some(request) = lock(&fixture.prefetcher.state).pending.as_mut() {
            request.with_images = true;
        }
        fixture.run();

        assert!(fixture.prefetcher.images(6).is_some());
        assert!(fixture.prefetcher.chapter(6).is_some());
        assert_eq!(fixture.rendered(), [6, 4, 7]);
    }

    #[test]
    fn superseded_work_keeps_what_is_ready() {
        let fixture = Fixture::new(10);
        fixture.request(5, CycleDir::Next, &[5]);
        fixture.run();
        fixture.request(6, CycleDir::Next, &[5, 6]);
        let request = lock(&fixture.prefetcher.state).pending.take().unwrap();
        fixture.prefetcher.supersede();
        prepare(&fixture.prefetcher.state, request, 0, 2);
        assert_eq!(fixture.rendered(), [6, 4, 7]);
        assert_eq!(fixture.prefetcher.take_ready().len(), 3);
    }

    #[test]
    fn outdated_work_stops() {
        let fixture = Fixture::new(10);
        fixture.request(5, CycleDir::Next, &[5]);
        let request = lock(&fixture.prefetcher.state).pending.take().unwrap();
        fixture.prefetcher.invalidate();
        prepare(&fixture.prefetcher.state, request, 0, 1);
        assert!(fixture.rendered().is_empty());
        assert!(fixture.prefetcher.take_ready().is_empty());
    }

    #[tokio::test]
    async fn launching_prepares_pages_in_the_background() {
        let context = create_test_context().await;
        let fixture = Fixture::new(10);
        fixture.request(5, CycleDir::Next, &[5]);
        fixture.prefetcher.launch(&context.inhibitor);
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
