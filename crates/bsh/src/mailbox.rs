//! The addressable agents of one BSH process.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;

/// How many unread envelopes one inbox keeps.
pub(crate) const INBOX_LIMIT: usize = 64;

/// Who one address belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PartyKind {
    /// The session's own turn: the agent the reader talks to.
    Root,
    /// A delegated child run.
    Run,
}

impl PartyKind {
    /// How the roster spells this kind.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Root => "root",
            Self::Run => "run",
        }
    }
}

/// One addressable agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Party {
    /// The address other agents write to.
    pub(crate) address: String,
    /// The conversation whose parties may reach each other.
    pub(crate) session: String,
    /// Whether this is the session's own turn or a delegated run.
    pub(crate) kind: PartyKind,
    /// The title a roster row shows.
    pub(crate) title: String,
    /// The address of whoever spawned this party; empty at the root.
    pub(crate) parent: String,
}

/// One message waiting in an inbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Envelope {
    /// Delivery order within the mailbox, so a drained list is the order it
    /// was sent in even when two messages share a millisecond.
    pub(crate) seq: u64,
    /// The sender's address.
    pub(crate) from: String,
    /// The message.
    pub(crate) text: String,
    /// When it was delivered, in epoch milliseconds.
    pub(crate) at_ms: u64,
}

/// The address table and the inboxes beside it.
#[derive(Default)]
pub(crate) struct Mailbox {
    state: Mutex<State>,
    next: AtomicU64,
}

#[derive(Default)]
struct State {
    parties: BTreeMap<String, Party>,
    inboxes: BTreeMap<String, VecDeque<Envelope>>,
    /// The change signal of each address, so a reader is woken by a delivery
    /// rather than asking again on a timer.
    changed: BTreeMap<String, Arc<Notify>>,
}

impl Mailbox {
    /// Make one agent addressable, keeping whatever is already in its inbox.
    pub(crate) fn open(&self, party: Party) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.parties.insert(party.address.clone(), party);
    }

    /// Make one agent addressable, leaving a published party untouched.
    pub(crate) fn ensure(&self, party: Party) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.parties.entry(party.address.clone()).or_insert(party);
    }

    /// One party, when the address is open.
    pub(crate) fn party(&self, address: &str) -> Option<Party> {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.parties.get(address).cloned())
    }

    /// Every party of one conversation, in address order.
    pub(crate) fn parties(&self, session: &str) -> Vec<Party> {
        self.state
            .lock()
            .map(|state| {
                state
                    .parties
                    .values()
                    .filter(|party| party.session == session)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Write one message into an address's inbox.
    pub(crate) fn deliver(&self, from: &str, to: &str, text: &str) -> Option<usize> {
        let seq = self.next.fetch_add(1, Ordering::Relaxed);
        let mut state = self.state.lock().ok()?;
        if !state.parties.contains_key(to) {
            return None;
        }
        let inbox = state.inboxes.entry(to.to_string()).or_default();
        while inbox.len() >= INBOX_LIMIT {
            inbox.pop_front();
        }
        inbox.push_back(Envelope {
            seq,
            from: from.to_string(),
            text: text.to_string(),
            at_ms: now_ms(),
        });
        let unread = inbox.len();
        let changed = state.changed.entry(to.to_string()).or_default().clone();
        // Wake after the write and outside the lock: a reader that wakes here
        // must find the mail, not block behind the write that woke it.
        drop(state);
        changed.notify_waiters();
        Some(unread)
    }

    /// The signal that fires when this address's inbox changes.
    pub(crate) fn change(&self, address: &str) -> Arc<Notify> {
        let Ok(mut state) = self.state.lock() else {
            return Arc::new(Notify::new());
        };
        state
            .changed
            .entry(address.to_string())
            .or_default()
            .clone()
    }

    /// Read this address the notification way, waiting for a delivery instead
    /// of asking again on a timer.
    pub(crate) async fn until<T>(
        &self,
        address: &str,
        deadline: Option<tokio::time::Instant>,
        read: impl FnMut() -> Option<T>,
    ) -> Option<T> {
        let change = self.change(address);
        until_notified(&change, deadline, read).await
    }

    /// Take every unread envelope, oldest first.
    pub(crate) fn drain(&self, address: &str) -> Vec<Envelope> {
        self.state
            .lock()
            .ok()
            .and_then(|mut state| state.inboxes.remove(address))
            .map(|inbox| inbox.into_iter().collect())
            .unwrap_or_default()
    }

    /// Take the oldest envelope from one sender, leaving the rest where it was.
    pub(crate) fn take_from(&self, address: &str, from: &str) -> Option<Envelope> {
        let mut state = self.state.lock().ok()?;
        let taken = {
            let inbox = state.inboxes.get_mut(address)?;
            let index = inbox.iter().position(|envelope| envelope.from == from)?;
            inbox.remove(index)
        };
        if state.inboxes.get(address).is_some_and(VecDeque::is_empty) {
            state.inboxes.remove(address);
        }
        taken
    }

    /// How many messages are waiting, without taking them.
    #[cfg(test)]
    pub(crate) fn unread(&self, address: &str) -> usize {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.inboxes.get(address).map(VecDeque::len))
            .unwrap_or(0)
    }
}

/// Wait for the next notification while `read` still has nothing.
pub(crate) async fn until_notified<T>(
    change: &Notify,
    deadline: Option<tokio::time::Instant>,
    mut read: impl FnMut() -> Option<T>,
) -> Option<T> {
    loop {
        let registered = change.notified();
        tokio::pin!(registered);
        registered.as_mut().enable();
        if let Some(value) = read() {
            return Some(value);
        }
        let Some(deadline) = deadline else {
            registered.await;
            continue;
        };
        if tokio::time::Instant::now() >= deadline {
            return read();
        }
        if tokio::time::timeout_at(deadline, registered).await.is_err() {
            // A delivery at the very edge of the deadline still counts.
            return read();
        }
    }
}

/// Epoch milliseconds.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn party(address: &str, kind: PartyKind) -> Party {
        Party {
            address: address.to_string(),
            session: "s".to_string(),
            kind,
            title: address.to_string(),
            parent: String::new(),
        }
    }

    /// A message reaches an open address and waits there: delivering is not
    /// reading, which is the property the whole design rests on.
    #[test]
    fn a_delivered_message_waits_until_it_is_drained() {
        let mailbox = Mailbox::default();
        mailbox.open(party("s", PartyKind::Root));
        mailbox.open(party("sub-1", PartyKind::Run));
        assert_eq!(
            mailbox.deliver("sub-1", "s", "the parser is in src/parse.rs"),
            Some(1)
        );
        assert_eq!(mailbox.unread("s"), 1);
        let drained = mailbox.drain("s");
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].from, "sub-1");
        assert_eq!(drained[0].text, "the parser is in src/parse.rs");
        assert!(
            mailbox.drain("s").is_empty(),
            "a drain empties the inbox, so a second read sees nothing"
        );
    }

    /// An unopened address is refused, not silently swallowed: the sender has
    /// to learn that nothing will ever read what it wrote.
    #[test]
    fn an_unknown_address_refuses_the_message() {
        let mailbox = Mailbox::default();
        mailbox.open(party("s", PartyKind::Root));
        assert_eq!(mailbox.deliver("s", "sub-404", "hello"), None);
        assert_eq!(mailbox.unread("sub-404"), 0);
    }

    /// Opening an address again keeps its mail: a root turn is opened by every
    /// build, and a child is opened again when it is continued.
    #[test]
    fn reopening_an_address_keeps_the_inbox() {
        let mailbox = Mailbox::default();
        mailbox.open(party("s", PartyKind::Root));
        mailbox.deliver("sub-1", "s", "first");
        mailbox.open(party("s", PartyKind::Root));
        assert_eq!(mailbox.unread("s"), 1);
    }

    /// The roster is the conversation's, and it is what makes an address
    /// discoverable instead of guessed.
    #[test]
    fn the_roster_is_one_conversation() {
        let mailbox = Mailbox::default();
        mailbox.open(party("a", PartyKind::Root));
        mailbox.open(party("b", PartyKind::Run));
        let mut other = party("c", PartyKind::Run);
        other.session = "other".to_string();
        mailbox.open(other);
        let roster: Vec<String> = mailbox
            .parties("s")
            .into_iter()
            .map(|party| party.address)
            .collect();
        assert_eq!(roster, ["a", "b"]);
        assert_eq!(
            mailbox.party("c").expect("a party").session,
            "other",
            "an address from another conversation is still known here; the tool refuses it"
        );
    }

    /// Taking one sender's answer leaves other mail in place: waiting for a
    /// reply must not cost the agent the messages it has not read yet.
    #[test]
    fn taking_one_reply_leaves_the_rest_of_the_inbox() {
        let mailbox = Mailbox::default();
        mailbox.open(party("s", PartyKind::Root));
        mailbox.open(party("sub-1", PartyKind::Run));
        mailbox.open(party("sub-2", PartyKind::Run));
        mailbox.deliver("sub-1", "s", "the answer you waited for");
        mailbox.deliver("sub-2", "s", "unrelated news");
        let taken = mailbox.take_from("s", "sub-1").expect("the answer");
        assert_eq!(taken.text, "the answer you waited for");
        assert!(
            mailbox.take_from("s", "sub-1").is_none(),
            "the answer is taken once"
        );
        let rest = mailbox.drain("s");
        assert_eq!(rest.len(), 1, "the other sender's mail survived the wait");
        assert_eq!(rest[0].from, "sub-2");
    }

    /// A reader that is already waiting is woken by the delivery itself, and a
    /// delivery that arrives before the wait starts is still read: the signal is
    /// checked after the registration either way.
    #[tokio::test]
    async fn a_delivery_wakes_a_waiting_reader() {
        let mailbox = Arc::new(Mailbox::default());
        mailbox.open(party("s", PartyKind::Root));
        mailbox.open(party("sub-1", PartyKind::Run));
        let waiter = {
            let mailbox = mailbox.clone();
            tokio::spawn(async move {
                mailbox
                    .until("s", None, || {
                        let drained = mailbox.drain("s");
                        (!drained.is_empty()).then_some(drained)
                    })
                    .await
            })
        };
        // Let the waiter register before anything is written, so this proves the
        // wakeup rather than a read that happened to run afterwards.
        tokio::task::yield_now().await;
        mailbox.deliver("sub-1", "s", "the answer");
        let drained = tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("the reader was woken by the delivery")
            .expect("the reader task did not panic")
            .expect("mail arrived");
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].text, "the answer");
    }

    /// Mail already in the inbox is read without waiting, and a deadline that
    /// has already passed returns what is there instead of sleeping on it.
    #[tokio::test]
    async fn until_reads_what_is_already_there() {
        let mailbox = Mailbox::default();
        mailbox.open(party("s", PartyKind::Root));
        mailbox.deliver("sub-1", "s", "waiting for you");
        let drained = mailbox
            .until("s", None, || {
                let drained = mailbox.drain("s");
                (!drained.is_empty()).then_some(drained)
            })
            .await
            .expect("already-delivered mail");
        assert_eq!(drained.len(), 1);
        let past = Some(tokio::time::Instant::now());
        assert!(
            mailbox.until("s", past, || Some(())).await.is_some(),
            "a value present at the deadline is still returned"
        );
        let empty: Option<Vec<Envelope>> = mailbox
            .until("s", past, || {
                let drained = mailbox.drain("s");
                (!drained.is_empty()).then_some(drained)
            })
            .await;
        assert!(
            empty.is_none(),
            "an emptied inbox times out instead of waiting"
        );
    }

    /// The inbox is bounded, and the bound is the oldest envelope: an agent
    /// that stopped reading cannot grow the process without limit.
    #[test]
    fn an_abandoned_inbox_drops_its_oldest_mail() {
        let mailbox = Mailbox::default();
        mailbox.open(party("s", PartyKind::Root));
        for turn in 0..INBOX_LIMIT + 3 {
            mailbox.deliver("sub-1", "s", &format!("message {turn}"));
        }
        let drained = mailbox.drain("s");
        assert_eq!(drained.len(), INBOX_LIMIT);
        assert_eq!(
            drained[0].text, "message 3",
            "the oldest three made room for the newest"
        );
    }
}
