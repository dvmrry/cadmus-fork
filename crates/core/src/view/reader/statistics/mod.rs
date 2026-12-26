pub mod db;
pub mod models;

use crate::db::Database;
use crate::device::inhibitor::{Inhibitor, Kind, SoftSuspendName};
use crate::helpers::Fp;

use self::db::StatisticsDb;
use self::models::ReadingEventType;
use std::sync::Arc;
use tokio::task::JoinHandle;

pub(crate) fn should_record_page_turn(current_page: usize, target_page: usize) -> bool {
    current_page != target_page
}

pub struct Statistics {
    db: StatisticsDb,
    /// Last queued write. Each write waits for the one before it.
    queued: Option<JoinHandle<()>>,
}

impl Statistics {
    pub fn new(database: &Database) -> Self {
        Self {
            db: StatisticsDb::new(database.pool().clone()),
            queued: None,
        }
    }

    /// Records a reading event, logging failures instead of propagating them.
    ///
    /// This records discrete events (BookOpened, BookClosed, PageTurn) to the library database.
    /// Queued events are written first.
    pub(crate) async fn record_event(&mut self, fp: Fp, event_type: ReadingEventType) {
        if let Some(queued) = self.queued.take() {
            queued.await.ok();
        }
        write_event(&self.db, fp, event_type).await;
    }

    /// Records a reading event in the background, in order, so that the caller
    /// can get on with drawing. A lease keeps the device awake until then.
    pub(crate) fn queue_event(
        &mut self,
        inhibitor: &Arc<Inhibitor>,
        fp: Fp,
        event_type: ReadingEventType,
    ) {
        let db = self.db.clone();
        let inhibitor = Arc::clone(inhibitor);
        let previous = self.queued.take();
        self.queued = Some(crate::runtime::spawn(async move {
            let _lease = inhibitor
                .acquire(Kind::SoftSuspend, SoftSuspendName::Reader)
                .await
                .inspect_err(|e| tracing::warn!(error = %e, "writing event without a lease"));
            if let Some(previous) = previous {
                previous.await.ok();
            }
            write_event(&db, fp, event_type).await;
        }));
    }
}

async fn write_event(db: &StatisticsDb, fp: Fp, event_type: ReadingEventType) {
    if let Err(e) = db.record_event(fp, event_type).await {
        tracing::error!(
            error = %e,
            fp = %fp,
            event = %event_type,
            "failed to log reading event"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::test_helpers::create_test_context;
    use crate::db::types::UnixTimestamp;
    use crate::helpers::Fp;

    /// Helper to insert a minimal test book into the database.
    /// Inserts into `books`; the `book_keys` trigger supplies the integer key for events.
    async fn insert_test_book(pool: &sqlx::sqlite::SqlitePool, fp: Fp) {
        let now = UnixTimestamp::now();
        let fp_str = fp.to_string();

        sqlx::query!(
            r#"
            INSERT INTO books (fingerprint, file_kind, file_size, added_at)
            VALUES (?, ?, ?, ?)
            "#,
            fp_str,
            "pdf",
            1024i64,
            now,
        )
        .execute(pool)
        .await
        .expect("failed to insert test book");
    }

    #[test]
    fn should_record_page_turn_only_when_page_changes() {
        assert!(should_record_page_turn(0, 1));
        assert!(should_record_page_turn(4, 2));
        assert!(!should_record_page_turn(3, 3));
    }

    #[tokio::test]
    async fn test_record_event_delegates() {
        let context = create_test_context().await;
        let mut stats = Statistics::new(&context.database);
        let fp = Fp::from_u64(11);

        insert_test_book(context.database.pool(), fp).await;
        stats.record_event(fp, ReadingEventType::BookOpened).await;
        stats.record_event(fp, ReadingEventType::PageTurn).await;

        let events = stats.db.list_events(fp).await.unwrap();
        assert_eq!(events.len(), 2);
    }

    #[tokio::test]
    async fn test_typical_reader_session() {
        let context = create_test_context().await;
        let mut stats = Statistics::new(&context.database);
        let fp = Fp::from_u64(12);

        insert_test_book(context.database.pool(), fp).await;
        stats.record_event(fp, ReadingEventType::BookOpened).await;
        for _ in 0..10 {
            stats.queue_event(&context.inhibitor, fp, ReadingEventType::PageTurn);
        }
        stats.record_event(fp, ReadingEventType::BookClosed).await;

        let events = stats.db.list_events(fp).await.unwrap();
        assert_eq!(events.len(), 12);
        assert_eq!(events[0].event_type, ReadingEventType::BookOpened);
        assert_eq!(events[11].event_type, ReadingEventType::BookClosed);
    }
}
