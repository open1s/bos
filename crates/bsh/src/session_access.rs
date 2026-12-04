//! Shared storage access for the window and the terminal's Host.
//!
//! Both interfaces read and write one Store; this is the one place that names
//! the calls, so paging (the Store's own page) and saving cannot drift apart.

use crate::history::ToolRow;
use crate::store::Store;

/// The event log both interfaces draw their trajectory from.
pub(crate) fn trajectory_events(
    session: &crate::model::Session,
    streaming: bool,
    lang: crate::i18n::Lang,
) -> Vec<crate::session_view::Event> {
    crate::session_view::events_for(session, streaming, lang)
}

/// One interface over the Store's read/save paths.
pub(crate) struct SessionRead<'a> {
    store: &'a Store,
}

impl<'a> SessionRead<'a> {
    pub(crate) fn new(store: &'a Store) -> Self {
        Self { store }
    }

    pub(crate) fn save(&self, session: &crate::model::Session) -> anyhow::Result<()> {
        self.store.save(session)
    }

    /// Write a running turn's rows into the transcript itself.
    ///
    /// The log's tail is replaced in place, so a turn of any length stays
    /// cheap to flush; a flush that cannot land journals the same rows.
    pub(crate) fn flush_turn(&self, session: &crate::model::Session, base: usize) -> bool {
        self.store.flush_turn(session, base)
    }

    /// The store's rows, borrowed from the store itself so a temporary
    /// facade does not shorten the reference.
    pub(crate) fn list(&self) -> &'a [crate::model::Session] {
        self.store.list()
    }

    pub(crate) fn session(&self, id: &str) -> Option<&'a crate::model::Session> {
        self.store.session(id)
    }
}

pub(crate) struct SessionAccess<'a> {
    store: &'a mut Store,
}

impl<'a> SessionAccess<'a> {
    pub(crate) fn new(store: &'a mut Store) -> Self {
        Self { store }
    }

    /// One older page, in the Store's own page unit.
    pub(crate) fn older(&mut self, id: &str, len: usize) -> usize {
        self.store.load_older(id, len)
    }

    pub(crate) fn trajectory_page(&self, id: &str, page: usize) -> (Vec<ToolRow>, usize) {
        self.store.trajectory_page(id, page)
    }

    /// One page read off the thread that will draw it.
    pub(crate) fn older_read(&self, id: &str, len: usize) -> Option<crate::store::OlderRead> {
        self.store.older_read(id, len)
    }

    /// Land a page produced by older_read.
    pub(crate) fn apply_older(&mut self, page: crate::store::OlderPage) -> usize {
        self.store.apply_older(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ChatMessage, Session};

    /// The split page the window reads and the whole page the Host reads are
    /// the same Store primitives, so they land the same rows.
    #[test]
    fn the_split_page_and_the_whole_page_land_the_same_rows() {
        let dir = std::env::temp_dir().join(format!("bsh-paging-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let id = {
            let store = Store::open_at(dir.clone());
            let mut session = Session::new("ws", "paging");
            for index in 0..300 {
                session
                    .messages
                    .push(ChatMessage::user(format!("m{index}")));
            }
            store.save(&session).expect("the log");
            session.id
        };
        let mut split_store = Store::open_at(dir.clone());
        split_store.rehydrate(&id);
        let read = SessionAccess::new(&mut split_store)
            .older_read(&id, crate::store::WINDOW)
            .expect("an older page");
        let page = read.read();
        let added = SessionAccess::new(&mut split_store).apply_older(page);
        assert!(added > 0, "the split page landed rows");
        let split = split_store.session(&id).expect("loaded").clone();

        let mut whole_store = Store::open_at(dir.clone());
        whole_store.rehydrate(&id);
        let whole_added = whole_store.load_older(&id, crate::store::WINDOW);
        assert_eq!(whole_added, added, "the whole page adds the same rows");
        let whole = whole_store.session(&id).expect("loaded").clone();
        assert_eq!(whole.loaded_from, split.loaded_from);
        assert_eq!(whole.messages.len(), split.messages.len());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
