//! Addressable agents of one process, carried on the bus.
//!
//! A send is published on [`MAIL_TOPIC`] and written into the recipient's inbox
//! by this process's own subscription, the same path mail from another process
//! takes. Nothing is injected into a running turn.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bus::{Bus, BusConfig, RecvOutcome, Subscriber};
use rkyv::{Archive, Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::sync::OnceCell;

/// Unread envelopes one inbox keeps; past this the oldest is dropped.
pub(crate) const INBOX_LIMIT: usize = 64;

/// The topic agent mail travels on. Session and address travel in the payload,
/// so no character in an address can make a message unroutable.
pub(crate) const MAIL_TOPIC: &str = "bos/agent/mail";

/// How long a publish may take to come back through the subscription.
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// Undecodable payloads tolerated in a row before the subscription gives up.
const MAX_MALFORMED: usize = 64;

/// Transport failures one mailbox remembers.
const MAX_FAILURES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PartyKind {
    /// The session's own turn: the agent the reader talks to.
    Root,
    /// A delegated child run.
    Run,
}

impl PartyKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Root => "root",
            Self::Run => "run",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Party {
    pub(crate) address: String,
    pub(crate) session: String,
    pub(crate) kind: PartyKind,
    pub(crate) title: String,
    /// The address of whoever spawned this party; empty at the root.
    pub(crate) parent: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Envelope {
    /// The delivering mailbox's counter, so a sender recognises its own message.
    pub(crate) seq: u64,
    pub(crate) from: String,
    pub(crate) text: String,
    /// Epoch milliseconds.
    pub(crate) at_ms: u64,
}

/// One message as it travels on the bus.
#[derive(Clone, Debug, Archive, Serialize, Deserialize)]
pub(crate) struct Wire {
    /// The publishing mailbox, as `pid-n`.
    pub(crate) origin: String,
    pub(crate) seq: u64,
    pub(crate) session: String,
    pub(crate) to: String,
    pub(crate) from: String,
    pub(crate) text: String,
    pub(crate) at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DeliveryError {
    /// No party of this table answers to that address.
    Unknown,
    /// The bus refused the publish, or accepted it without delivering it.
    Transport(String),
}

impl DeliveryError {
    pub(crate) fn message(&self, to: &str) -> String {
        match self {
            Self::Unknown => format!(
                "address {to} closed before the message was written; the messages tool lists the addresses you can reach"
            ),
            Self::Transport(reason) => format!("the message to {to} was not delivered: {reason}"),
        }
    }
}

/// The address table and the inboxes beside it, shared with the subscription
/// that fills them.
#[derive(Default)]
pub(crate) struct Store {
    state: Mutex<State>,
    arrived: AtomicUsize,
    failures: Mutex<Vec<String>>,
}

#[derive(Default)]
struct State {
    parties: BTreeMap<String, Party>,
    inboxes: BTreeMap<String, VecDeque<Envelope>>,
    changed: BTreeMap<String, Arc<Notify>>,
    /// What this subscription wrote per address, drained or not: a sender
    /// confirms arrival here, because a waiting reader can take the envelope
    /// out of the inbox before the sender looks.
    written: BTreeMap<String, VecDeque<(String, u64)>>,
}

impl Store {
    /// Keep whatever is already in the inbox: a message belongs to the address,
    /// not to the build that opens it.
    pub(crate) fn open(&self, party: Party) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.parties.insert(party.address.clone(), party);
    }

    /// Leave an already-published party untouched, so a rebuilt agent keeps the
    /// title and parent its run was created with.
    pub(crate) fn ensure(&self, party: Party) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.parties.entry(party.address.clone()).or_insert(party);
    }

    pub(crate) fn party(&self, address: &str) -> Option<Party> {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.parties.get(address).cloned())
    }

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

    pub(crate) fn drain(&self, address: &str) -> Vec<Envelope> {
        self.state
            .lock()
            .ok()
            .and_then(|mut state| state.inboxes.remove(address))
            .map(|inbox| inbox.into_iter().collect())
            .unwrap_or_default()
    }

    /// Take the oldest envelope from one sender, leaving the rest in place:
    /// waiting for an answer must not cost the agent its other mail.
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

    pub(crate) async fn until<T>(
        &self,
        address: &str,
        deadline: Option<tokio::time::Instant>,
        read: impl FnMut() -> Option<T>,
    ) -> Option<T> {
        let change = self.change(address);
        until_notified(&change, deadline, read).await
    }

    /// The only writer: a publish for an address this table does not hold, or
    /// for another conversation, is dropped here.
    fn write(&self, wire: &Wire) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        match state.parties.get(&wire.to) {
            Some(party) if party.session == wire.session => {}
            _ => return,
        }
        let inbox = state.inboxes.entry(wire.to.clone()).or_default();
        while inbox.len() >= INBOX_LIMIT {
            inbox.pop_front();
        }
        inbox.push_back(Envelope {
            seq: wire.seq,
            from: wire.from.clone(),
            text: wire.text.clone(),
            at_ms: wire.at_ms,
        });
        let written = state.written.entry(wire.to.clone()).or_default();
        written.push_back((wire.origin.clone(), wire.seq));
        while written.len() > INBOX_LIMIT {
            written.pop_front();
        }
        let changed = state.changed.entry(wire.to.clone()).or_default().clone();
        drop(state);
        self.arrived.fetch_add(1, Ordering::Relaxed);
        changed.notify_waiters();
    }

    fn holds(&self, address: &str, origin: &str, seq: u64) -> bool {
        self.state.lock().ok().is_some_and(|state| {
            state.written.get(address).is_some_and(|written| {
                written
                    .iter()
                    .any(|(writer, n)| writer == origin && *n == seq)
            })
        })
    }

    fn unread(&self, address: &str) -> usize {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.inboxes.get(address).map(VecDeque::len))
            .unwrap_or(0)
    }

    #[cfg(test)]
    fn arrived(&self) -> usize {
        self.arrived.load(Ordering::Relaxed)
    }

    fn record_failure(&self, reason: String) {
        let Ok(mut failures) = self.failures.lock() else {
            return;
        };
        if failures.len() < MAX_FAILURES {
            failures.push(reason);
        }
    }

    /// The subscription's last complaint, which explains a delivery that never
    /// arrived better than the fact that it didn't.
    fn last_failure(&self) -> Option<String> {
        match self.failures.lock() {
            Ok(failures) => failures.last().cloned(),
            Err(poisoned) => poisoned.into_inner().last().cloned(),
        }
    }
}

/// The addresses one process answers as, and the bus that reaches them.
pub(crate) struct Mailbox {
    store: Arc<Store>,
    next: AtomicU64,
    /// Who this mailbox is on the wire, as `pid-n`.
    origin: String,
    /// Opened on first send; a process that never mails pays no session.
    transport: OnceCell<Result<Arc<Transport>, String>>,
}

impl Default for Mailbox {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self {
            store: Arc::new(Store::default()),
            next: AtomicU64::new(1),
            origin: format!(
                "{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ),
            transport: OnceCell::new(),
        }
    }
}

impl Mailbox {
    pub(crate) fn open(&self, party: Party) {
        self.store.open(party);
    }

    pub(crate) fn ensure(&self, party: Party) {
        self.store.ensure(party);
    }

    pub(crate) fn party(&self, address: &str) -> Option<Party> {
        self.store.party(address)
    }

    pub(crate) fn parties(&self, session: &str) -> Vec<Party> {
        self.store.parties(session)
    }

    pub(crate) fn drain(&self, address: &str) -> Vec<Envelope> {
        self.store.drain(address)
    }

    pub(crate) fn take_from(&self, address: &str, from: &str) -> Option<Envelope> {
        self.store.take_from(address, from)
    }

    pub(crate) fn change(&self, address: &str) -> Arc<Notify> {
        self.store.change(address)
    }

    pub(crate) async fn until<T>(
        &self,
        address: &str,
        deadline: Option<tokio::time::Instant>,
        read: impl FnMut() -> Option<T>,
    ) -> Option<T> {
        self.store.until(address, deadline, read).await
    }

    #[cfg(test)]
    pub(crate) fn unread(&self, address: &str) -> usize {
        self.store.unread(address)
    }

    #[cfg(test)]
    pub(crate) fn arrived(&self) -> usize {
        self.store.arrived()
    }

    /// Publish one message and report how much mail the recipient holds.
    ///
    /// Returns only once the publish has come back through the subscription, so
    /// a message that never arrived is an error instead of a claim.
    pub(crate) async fn deliver(
        &self,
        from: &str,
        to: &str,
        text: &str,
    ) -> Result<usize, DeliveryError> {
        let Some(party) = self.store.party(to) else {
            return Err(DeliveryError::Unknown);
        };
        let seq = self.next.fetch_add(1, Ordering::Relaxed);
        let wire = Wire {
            origin: self.origin.clone(),
            seq,
            session: party.session,
            to: to.to_string(),
            from: from.to_string(),
            text: text.to_string(),
            at_ms: now_ms(),
        };

        let transport = match self.transport().await {
            Ok(transport) => transport,
            Err(reason) => return Err(DeliveryError::Transport(reason)),
        };
        transport
            .bus
            .publish(MAIL_TOPIC, &wire)
            .await
            .map_err(|error| DeliveryError::Transport(format!("the bus refused it: {error}")))?;

        let arrived = self
            .store
            .until(
                to,
                Some(tokio::time::Instant::now() + DELIVERY_TIMEOUT),
                || self.store.holds(to, &self.origin, seq).then_some(()),
            )
            .await;
        match arrived {
            Some(()) => Ok(self.store.unread(to)),
            None => {
                let waited = format!(
                    "the bus accepted it but the subscription did not receive it within {}s",
                    DELIVERY_TIMEOUT.as_secs()
                );
                Err(DeliveryError::Transport(match self.store.last_failure() {
                    Some(reason) => format!("{waited}; the subscription reported: {reason}"),
                    None => waited,
                }))
            }
        }
    }

    /// The bus, opened on first use. The outcome is kept, so a broken transport
    /// is reported the same way on every send.
    async fn transport(&self) -> Result<Arc<Transport>, String> {
        let opened = self
            .transport
            .get_or_init(|| async { open_transport(self.store.clone()).await.map(Arc::new) })
            .await;
        match opened {
            Ok(transport) => Ok(transport.clone()),
            Err(reason) => Err(reason.clone()),
        }
    }

    /// Publish as another writer on the bus would. Test-only: it skips the
    /// address check `deliver` performs.
    #[cfg(test)]
    pub(crate) async fn publish_for_test(&self, wire: &Wire) -> Result<(), String> {
        let transport = self.transport().await?;
        transport
            .bus
            .publish(MAIL_TOPIC, wire)
            .await
            .map_err(|error| error.to_string())
    }
}

struct Transport {
    bus: Bus,
    delivery: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Transport {
    fn drop(&mut self) {
        // The subscriber owns a session of its own, so dropping the bus alone
        // would leave a task running that nothing can reach.
        if let Some(handle) = self.delivery.take() {
            handle.abort();
        }
    }
}

/// Open the mail bus and declare the subscription.
///
/// Declared here, not inside the spawned task: a subscription still being
/// spawned can miss the publish that follows it.
async fn open_transport(store: Arc<Store>) -> Result<Transport, String> {
    let bus = Bus::try_from(local_bus_config()).await?;
    let mut subscriber = Subscriber::<Wire>::new(MAIL_TOPIC)
        .with_session(bus.session())
        .await
        .map_err(|error| format!("the mail subscription on {MAIL_TOPIC} was refused: {error}"))?;

    let delivery = tokio::spawn(async move {
        let mut malformed = 0usize;
        loop {
            match subscriber.recv_outcome().await {
                RecvOutcome::Payload(wire) => {
                    malformed = 0;
                    store.write(&wire);
                }
                RecvOutcome::Malformed(error) => {
                    malformed += 1;
                    store.record_failure(format!("{MAIL_TOPIC}: skipped a payload: {error}"));
                    if malformed >= MAX_MALFORMED {
                        store.record_failure(format!(
                            "{MAIL_TOPIC}: gave up after {malformed} undecodable payloads in a row"
                        ));
                        break;
                    }
                }
                RecvOutcome::Closed => {
                    if let Some(error) = subscriber.last_error() {
                        store.record_failure(format!("{MAIL_TOPIC}: {error}"));
                    }
                    break;
                }
            }
        }
    });

    Ok(Transport {
        bus,
        delivery: Some(delivery),
    })
}

/// The session a mailbox opens: this machine only.
///
/// Peer mode with scouting off and no endpoints, so nothing announces agent
/// mail on the LAN. A node that must reach another machine configures
/// endpoints; the delivery path does not change.
fn local_bus_config() -> BusConfig {
    BusConfig {
        scouting: false,
        ..BusConfig::default()
    }
}

/// Wait for the next notification while `read` still has nothing.
///
/// Registered before every read: a waiter that reads first and registers after
/// loses exactly the delivery it was waiting for.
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

    #[test]
    fn the_mail_bus_is_local_only() {
        let config = local_bus_config();
        assert!(!config.scouting);
        assert!(config.listen.is_none());
        assert!(config.connect.is_none());
    }

    /// Delivering is not reading: the envelope waits in the inbox.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_delivered_message_waits_until_it_is_drained() {
        let mailbox = Mailbox::default();
        mailbox.open(party("s", PartyKind::Root));
        mailbox.open(party("sub-1", PartyKind::Run));
        assert_eq!(
            mailbox
                .deliver("sub-1", "s", "the parser is in src/parse.rs")
                .await,
            Ok(1)
        );
        assert_eq!(mailbox.unread("s"), 1);
        assert_eq!(mailbox.arrived(), 1, "the envelope came through the bus");
        let drained = mailbox.drain("s");
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].from, "sub-1");
        assert_eq!(drained[0].text, "the parser is in src/parse.rs");
        assert!(mailbox.drain("s").is_empty());
    }

    /// An unknown address is refused, not silently swallowed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unknown_address_refuses_the_message() {
        let mailbox = Mailbox::default();
        mailbox.open(party("s", PartyKind::Root));
        assert_eq!(
            mailbox.deliver("s", "sub-404", "hello").await,
            Err(DeliveryError::Unknown)
        );
        assert_eq!(mailbox.unread("sub-404"), 0);
        assert_eq!(mailbox.arrived(), 0, "nothing was published");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reopening_an_address_keeps_the_inbox() {
        let mailbox = Mailbox::default();
        mailbox.open(party("s", PartyKind::Root));
        mailbox
            .deliver("sub-1", "s", "first")
            .await
            .expect("delivered");
        mailbox.open(party("s", PartyKind::Root));
        assert_eq!(mailbox.unread("s"), 1);
    }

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
        assert_eq!(mailbox.party("c").expect("a party").session, "other");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn taking_one_reply_leaves_the_rest_of_the_inbox() {
        let mailbox = Mailbox::default();
        mailbox.open(party("s", PartyKind::Root));
        mailbox.open(party("sub-1", PartyKind::Run));
        mailbox.open(party("sub-2", PartyKind::Run));
        mailbox
            .deliver("sub-1", "s", "the answer you waited for")
            .await
            .expect("delivered");
        mailbox
            .deliver("sub-2", "s", "unrelated news")
            .await
            .expect("delivered");
        let taken = mailbox.take_from("s", "sub-1").expect("the answer");
        assert_eq!(taken.text, "the answer you waited for");
        assert!(mailbox.take_from("s", "sub-1").is_none());
        let rest = mailbox.drain("s");
        assert_eq!(rest.len(), 1, "the other sender's mail survived the wait");
        assert_eq!(rest[0].from, "sub-2");
    }

    /// The delivery itself wakes a waiting reader.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
        // Let the waiter register first, so this proves the wakeup.
        tokio::task::yield_now().await;
        mailbox
            .deliver("sub-1", "s", "the answer")
            .await
            .expect("delivered");
        let drained = tokio::time::timeout(Duration::from_secs(10), waiter)
            .await
            .expect("the reader was woken by the delivery")
            .expect("the reader task did not panic")
            .expect("mail arrived");
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].text, "the answer");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn until_reads_what_is_already_there() {
        let mailbox = Mailbox::default();
        mailbox.open(party("s", PartyKind::Root));
        mailbox
            .deliver("sub-1", "s", "waiting for you")
            .await
            .expect("delivered");
        let drained = mailbox
            .until("s", None, || {
                let drained = mailbox.drain("s");
                (!drained.is_empty()).then_some(drained)
            })
            .await
            .expect("already-delivered mail");
        assert_eq!(drained.len(), 1);
        let past = Some(tokio::time::Instant::now());
        assert!(mailbox.until("s", past, || Some(())).await.is_some());
        let empty: Option<Vec<Envelope>> = mailbox
            .until("s", past, || {
                let drained = mailbox.drain("s");
                (!drained.is_empty()).then_some(drained)
            })
            .await;
        assert!(empty.is_none());
    }

    /// The inbox is bounded, and the bound is the oldest envelope.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_abandoned_inbox_drops_its_oldest_mail() {
        let mailbox = Mailbox::default();
        mailbox.open(party("s", PartyKind::Root));
        for turn in 0..INBOX_LIMIT + 3 {
            mailbox
                .deliver("sub-1", "s", &format!("message {turn}"))
                .await
                .expect("delivered");
        }
        let drained = mailbox.drain("s");
        assert_eq!(drained.len(), INBOX_LIMIT);
        assert_eq!(drained[0].text, "message 3");
    }

    /// A publish from anything else on the topic arrives the way a local send
    /// does, which is what makes another process reachable.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_publish_from_another_writer_reaches_the_inbox() {
        let mailbox = Mailbox::default();
        mailbox.open(party("s", PartyKind::Root));
        mailbox
            .publish_for_test(&Wire {
                origin: "elsewhere".to_string(),
                seq: 7,
                session: "s".to_string(),
                to: "s".to_string(),
                from: "sub-9".to_string(),
                text: "from another process".to_string(),
                at_ms: now_ms(),
            })
            .await
            .expect("the bus accepts the publish");

        let waited = mailbox
            .until(
                "s",
                Some(tokio::time::Instant::now() + Duration::from_secs(10)),
                || mailbox.take_from("s", "sub-9"),
            )
            .await
            .expect("the published message reached the inbox");
        assert_eq!(waited.text, "from another process");
        assert_eq!(waited.seq, 7);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_publish_for_another_conversation_is_dropped() {
        let mailbox = Mailbox::default();
        mailbox.open(party("s", PartyKind::Root));
        mailbox
            .publish_for_test(&Wire {
                origin: "elsewhere".to_string(),
                seq: 8,
                session: "other".to_string(),
                to: "s".to_string(),
                from: "sub-9".to_string(),
                text: "not for this conversation".to_string(),
                at_ms: now_ms(),
            })
            .await
            .expect("the bus accepts the publish");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(mailbox.drain("s").is_empty());
        assert_eq!(mailbox.arrived(), 0);
    }
}
