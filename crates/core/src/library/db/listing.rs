//! SQL for listing the books of a library.
//!
//! `library_books_full_info` joins and groups every book of the library before
//! a filter, sort, or limit applies, which makes showing one page as expensive
//! as reading the whole library. These statements read the underlying tables,
//! pick the wanted books first, and collect authors and categories only for
//! those.
//!
//! Sort columns and column lists cannot be bound as parameters, so the
//! statements are assembled here from fixed parts. Values are always bound.

use crate::metadata::{BookQuery, SortMethod};

/// A part of a book that [`Db::scan_books`](super::Db::scan_books) can load on
/// its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::library) enum Field {
    Title,
    Subtitle,
    Author,
    Year,
    Language,
    Publisher,
    Series,
    Edition,
    Volume,
    Number,
    Path,
    Added,
    /// When the book was opened and whether it is finished.
    ReadingState,
    /// Bookmarks and annotations. Needs [`Field::ReadingState`].
    Marks,
}

impl Field {
    /// The fields that decide whether a book matches `query`.
    pub(in crate::library) fn read_by(query: &BookQuery) -> Vec<Field> {
        let free = query.free.is_some();
        let marks = query.annotations.is_some() || query.bookmarks.is_some();
        let state = marks
            || query.reading.is_some()
            || query.new.is_some()
            || query.finished.is_some()
            || query.opened_after.is_some();
        [
            (Field::Title, free || query.title.is_some()),
            (Field::Subtitle, free || query.subtitle.is_some()),
            (Field::Author, free || query.author.is_some()),
            (Field::Year, query.year.is_some()),
            (Field::Language, query.language.is_some()),
            (Field::Publisher, query.publisher.is_some()),
            (Field::Series, free || query.series.is_some()),
            (Field::Edition, query.edition.is_some()),
            (Field::Volume, query.volume.is_some()),
            (Field::Number, query.number.is_some()),
            (Field::Path, free),
            (Field::Added, query.added_after.is_some()),
            (Field::ReadingState, state),
            (Field::Marks, marks),
        ]
        .into_iter()
        .filter_map(|(field, wanted)| wanted.then_some(field))
        .collect()
    }

    fn columns(self) -> &'static str {
        match self {
            Field::Title => "b.title",
            Field::Subtitle => "b.subtitle",
            Field::Author => AUTHORS,
            Field::Year => "b.year",
            Field::Language => "b.language",
            Field::Publisher => "b.publisher",
            Field::Series => "b.series",
            Field::Edition => "b.edition",
            Field::Volume => "b.volume",
            Field::Number => "b.number",
            Field::Path => "lb.file_path",
            Field::Added => "b.added_at",
            Field::ReadingState => "rs.opened, rs.finished",
            Field::Marks => "rs.bookmarks_json, rs.annotations_json",
        }
    }
}

const BOOKS: &str = "library_books lb \
     INNER JOIN books b ON b.fingerprint = lb.book_fingerprint \
     LEFT JOIN reading_states rs ON rs.fingerprint = lb.book_fingerprint";

/// Binds the library as `?1` and the path prefix, or NULL, as `?2`.
const VISIBLE: &str = "lb.library_id = ?1 \
     AND b.status = 'active' \
     AND lb.file_path != '' \
     AND (?2 IS NULL OR lb.file_path = ?2 OR lb.file_path LIKE (?2 || '/%'))";

const COLUMNS: &str = "b.fingerprint, b.title, b.subtitle, b.year, b.language, b.publisher, \
     b.series, b.edition, b.volume, b.number, b.identifier, lb.file_path, lb.absolute_path, \
     b.file_kind, b.file_size, b.added_at, rs.opened, rs.current_page, rs.pages_count, \
     rs.finished, rs.dithered, rs.zoom_mode, rs.scroll_mode, rs.page_offset_x, \
     rs.page_offset_y, rs.rotation, rs.margin_width, rs.screen_margin_width, rs.font_family, \
     rs.font_size, rs.text_align, rs.line_height, rs.contrast_exponent, rs.contrast_gray, \
     rs.cropping_margins_json, rs.page_names_json, rs.bookmarks_json, rs.annotations_json";

const AUTHORS: &str = "(SELECT GROUP_CONCAT(a.name ORDER BY ba.position) \
      FROM book_authors ba INNER JOIN authors a ON a.id = ba.author_id \
      WHERE ba.book_fingerprint = lb.book_fingerprint) AS authors";

const CATEGORIES: &str = "(SELECT GROUP_CONCAT(c.name) \
      FROM book_categories bc INNER JOIN categories c ON c.id = bc.category_id \
      WHERE bc.book_fingerprint = lb.book_fingerprint) AS categories";

/// The `ORDER BY` terms for `sort_method`.
///
/// Ends with the fingerprint, so books that compare equal keep the same order
/// on every page.
pub(super) fn order(sort_method: SortMethod, reverse: bool) -> String {
    let dir = if reverse { "DESC" } else { "ASC" };
    let terms = match sort_method {
        SortMethod::Title => format!("lb.sort_title {dir}"),
        SortMethod::Author => format!("lb.sort_author {dir}"),
        SortMethod::FilePath => format!("lb.sort_filepath {dir}"),
        SortMethod::FileName => format!("lb.sort_filename {dir}"),
        SortMethod::Series => format!("lb.sort_series {dir}"),
        // Status: Finished(0) < New(1) < Reading(2), tiebreak by most-recently used.
        // The COALESCE falls back to added_at for New books that have no opened timestamp.
        SortMethod::Status => format!(
            "CASE WHEN rs.finished = 1 THEN 0 WHEN rs.finished = 0 THEN 2 ELSE 1 END {dir}, \
             COALESCE(rs.opened, b.added_at) {dir}"
        ),
        // Progress: Finished(0) < New(1) < Reading(progress fraction 0→1).
        SortMethod::Progress => format!(
            "CASE WHEN rs.finished = 1 THEN 0 WHEN rs.finished IS NULL THEN 1 ELSE 2 END {dir}, \
             CASE WHEN rs.finished = 0 \
                  THEN CAST(rs.current_page AS REAL) / CAST(NULLIF(rs.pages_count, 0) AS REAL) \
                  ELSE NULL END {dir}"
        ),
        SortMethod::Opened => format!("rs.opened {dir}"),
        SortMethod::Added => format!("b.added_at {dir}"),
        SortMethod::Year => format!("b.year {dir}"),
        SortMethod::Size => format!("b.file_size {dir}"),
        SortMethod::Kind => format!("b.file_kind {dir}"),
        SortMethod::Pages => format!("rs.pages_count {dir}"),
    };
    format!("{terms}, lb.book_fingerprint")
}

/// Counts the visible books.
pub(super) fn count() -> String {
    format!(
        "SELECT COUNT(*) \
         FROM library_books lb INNER JOIN books b ON b.fingerprint = lb.book_fingerprint \
         WHERE {VISIBLE}"
    )
}

/// Loads one page of the visible books. Binds the limit as `?3` and the offset
/// as `?4`.
pub(super) fn page(order: &str) -> String {
    format!(
        "SELECT {COLUMNS}, {AUTHORS}, {CATEGORIES} \
         FROM (SELECT lb.book_fingerprint AS fingerprint FROM {BOOKS} WHERE {VISIBLE} \
               ORDER BY {order} LIMIT ?3 OFFSET ?4) page \
         CROSS JOIN library_books lb \
               ON lb.library_id = ?1 AND lb.book_fingerprint = page.fingerprint \
         INNER JOIN books b ON b.fingerprint = lb.book_fingerprint \
         LEFT JOIN reading_states rs ON rs.fingerprint = lb.book_fingerprint \
         ORDER BY {order}"
    )
}

/// Loads all visible books.
pub(super) fn all(order: &str) -> String {
    format!(
        "SELECT {COLUMNS}, {AUTHORS}, {CATEGORIES} FROM {BOOKS} WHERE {VISIBLE} ORDER BY {order}"
    )
}

/// Loads the fingerprint and `fields` of all visible books.
pub(super) fn scan(order: &str, fields: &[Field]) -> String {
    let columns: String = fields
        .iter()
        .map(|field| format!(", {}", field.columns()))
        .collect();
    format!("SELECT lb.book_fingerprint{columns} FROM {BOOKS} WHERE {VISIBLE} ORDER BY {order}")
}

/// Loads the books of library `?1` named by the JSON array `?2`, in its order.
pub(super) fn by_fingerprint() -> String {
    format!(
        "SELECT {COLUMNS}, {AUTHORS}, {CATEGORIES} \
         FROM json_each(?2) wanted \
         CROSS JOIN library_books lb \
               ON lb.library_id = ?1 AND lb.book_fingerprint = wanted.value \
         INNER JOIN books b ON b.fingerprint = lb.book_fingerprint \
         LEFT JOIN reading_states rs ON rs.fingerprint = lb.book_fingerprint \
         ORDER BY wanted.key"
    )
}

/// Loads the unfinished book of library `?1` that was opened last.
pub(super) fn last_opened_unfinished() -> String {
    format!(
        "SELECT {COLUMNS}, {AUTHORS}, {CATEGORIES} FROM {BOOKS} \
         WHERE lb.library_id = ?1 AND b.status = 'active' \
           AND rs.finished = 0 AND rs.opened IS NOT NULL \
         ORDER BY rs.opened DESC, lb.book_fingerprint LIMIT 1"
    )
}
