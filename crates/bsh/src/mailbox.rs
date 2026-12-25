//! Addressable agents, carried on the bus.
//!
//! A send is published on [`MAIL_TOPIC`] and written into the recipient's inbox
//! by whichever mailbox owns the address; that mailbox confirms the write on
//! [`MAIL_ACK_TOPIC`], so a sender learns of delivery from the recipient rather
//! than from its own copy. Nothing is injected into a running turn.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bus::{Bus, BusConfig, Publisher, RecvOutcome, Subscriber};
use rkyv::{Archive, Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::sync::OnceCell;

/// Unread envelopes one inbox keeps; past this the oldest is dropped.
pub(crate) const INBOX_LIMIT: usize = 64;

/// The topic agent mail travels on. Session and address travel in the payload,
/// so no character in an address can make a message unroutable.
pub(crate) const MAIL_TOPIC: &str = "bos/agent/mail";

/// The topic a mailbox confirms a written envelope on, so the sender learns of
/// delivery from the process that holds the recipient.
pub(crate) const MAIL_ACK_TOPIC: &str = "bos/agent/mail/ack";

/// How long a publish may take to be confirmed written by the recipient's
/// mailbox.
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
    /// `<origin>-<seq>`: the handle a reader quotes when it answers this message.
    pub(crate) id: String,
    pub(crate) from: String,
    /// A one-line summary, when the sender wrote one.
    pub(crate) subject: Option<String>,
    pub(crate) text: String,
    /// The message this one answers, named by its id.
    pub(crate) in_reply_to: Option<String>,
    /// Epoch milliseconds.
    pub(crate) at_ms: u64,
}

/// What a mailbox reports to a sender about one written envelope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Receipt {
    /// The envelope's id: the handle a reply quotes.
    pub(crate) id: String,
    /// Unread mail the recipient holds, when this process holds the recipient.
    pub(crate) unread: Option<usize>,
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
    /// A one-line summary, when the sender wrote one.
    pub(crate) subject: Option<String>,
    pub(crate) text: String,
    /// The id of the message this one answers.
    pub(crate) in_reply_to: Option<String>,
    pub(crate) at_ms: u64,
}

/// One confirmation: the mailbox that wrote an envelope names the send it wrote.
#[derive(Clone, Archive, Serialize, Deserialize)]
pub(crate) struct Ack {
    /// The publishing mailbox named by the envelope.
    origin: String,
    seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DeliveryError {
    /// The address is this process's, but in another conversation.
    Unknown,
    /// The bus refused the publish, or accepted it without a mailbox writing it.
    Transport(String),
}

impl DeliveryError {
    pub(crate) fn message(&self, to: &str) -> String {
        match self {
            Self::Unknown => format!(
                "address {to} belongs to another conversation; the poll_inbox tool lists the addresses you can reach"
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
    /// Sends a mailbox confirmed writing, per publishing mailbox: the
    /// confirmation comes from whichever process holds the recipient.
    acked: BTreeMap<String, VecDeque<u64>>,
    /// Fires when a confirmation is recorded, so a waiting sender rechecks.
    ack_waiters: BTreeMap<String, Arc<Notify>>,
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

    /// Take the answer to `in_reply_to` from one sender. A sender that answers
    /// without quoting its mail still counts, so a wait never hangs on a missing
    /// id; mail from anyone else stays in the inbox.
    pub(crate) fn take_answer(
        &self,
        address: &str,
        from: &str,
        in_reply_to: &str,
    ) -> Option<Envelope> {
        let mut state = self.state.lock().ok()?;
        let inbox = state.inboxes.get_mut(address)?;
        let quoted = |envelope: &Envelope| {
            envelope.from == from && envelope.in_reply_to.as_deref() == Some(in_reply_to)
        };
        let same_sender = |envelope: &Envelope| envelope.from == from;
        let index = inbox
            .iter()
            .position(quoted)
            .or_else(|| inbox.iter().position(same_sender))?;
        let taken = inbox.remove(index)?;
        if inbox.is_empty() {
            state.inboxes.remove(address);
        }
        Some(taken)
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
    /// for another conversation, is dropped here. `None` says the envelope was
    /// dropped; `Some` is the recipient's unread mail, which the receipt quotes.
    fn write(&self, wire: &Wire) -> Option<usize> {
        let Ok(mut state) = self.state.lock() else {
            return None;
        };
        match state.parties.get(&wire.to) {
            Some(party) if party.session == wire.session => {}
            _ => return None,
        };
        let inbox = state.inboxes.entry(wire.to.clone()).or_default();
        while inbox.len() >= INBOX_LIMIT {
            inbox.pop_front();
        }
        inbox.push_back(Envelope {
            id: format!("{}-{}", wire.origin, wire.seq),
            from: wire.from.clone(),
            subject: wire.subject.clone(),
            text: wire.text.clone(),
            in_reply_to: wire.in_reply_to.clone(),
            at_ms: wire.at_ms,
        });
        let unread = inbox.len();
        let changed = state.changed.entry(wire.to.clone()).or_default().clone();
        drop(state);
        self.arrived.fetch_add(1, Ordering::Relaxed);
        changed.notify_waiters();
        Some(unread)
    }

    /// Record that a mailbox wrote one of this process's sends.
    fn acknowledge(&self, ack: &Ack) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let acked = state.acked.entry(ack.origin.clone()).or_default();
        acked.push_back(ack.seq);
        while acked.len() > INBOX_LIMIT {
            acked.pop_front();
        }
        let waiter = state
            .ack_waiters
            .entry(ack.origin.clone())
            .or_default()
            .clone();
        drop(state);
        waiter.notify_waiters();
    }

    fn confirmed(&self, origin: &str, seq: u64) -> bool {
        self.state.lock().ok().is_some_and(|state| {
            state
                .acked
                .get(origin)
                .is_some_and(|acked| acked.contains(&seq))
        })
    }

    /// Wait for a mailbox to confirm writing this send, whichever process it is.
    async fn until_confirmed(
        &self,
        origin: &str,
        seq: u64,
        deadline: tokio::time::Instant,
    ) -> bool {
        let waiter = {
            let Ok(mut state) = self.state.lock() else {
                return false;
            };
            state
                .ack_waiters
                .entry(origin.to_string())
                .or_default()
                .clone()
        };
        until_notified(&waiter, Some(deadline), || {
            self.confirmed(origin, seq).then_some(())
        })
        .await
        .is_some()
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

    pub(crate) fn take_answer(
        &self,
        address: &str,
        from: &str,
        in_reply_to: &str,
    ) -> Option<Envelope> {
        self.store.take_answer(address, from, in_reply_to)
    }

    pub(crate) fn change(&self, address: &str) -> Arc<Notify> {
        self.store.change(address)
    }

    /// Wake a reader waiting on this address without delivering to it: a run
    /// that settles without mailing is still an answer the reader has to go
    /// and read off the run row.
    pub(crate) fn wake(&self, address: &str) {
        self.store.change(address).notify_waiters();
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

    /// Publish one message and hand the sender its receipt.
    ///
    /// Returns only once the mailbox that holds the address confirms the write,
    /// so a message another process wrote is a delivery, and a message no
    /// mailbox wrote is an error instead of a claim.
    pub(crate) async fn deliver(
        &self,
        session: &str,
        from: &str,
        to: &str,
        subject: Option<&str>,
        text: &str,
        in_reply_to: Option<&str>,
    ) -> Result<Receipt, DeliveryError> {
        // A local address in another conversation is refused the way an unknown
        // one is: an address never reaches across conversations.
        let local = self.store.party(to);
        if local.as_ref().is_some_and(|party| party.session != session) {
            return Err(DeliveryError::Unknown);
        }
        let seq = self.next.fetch_add(1, Ordering::Relaxed);
        let wire = Wire {
            origin: self.origin.clone(),
            seq,
            session: session.to_string(),
            to: to.to_string(),
            from: from.to_string(),
            subject: subject.map(str::to_string),
            text: text.to_string(),
            in_reply_to: in_reply_to.map(str::to_string),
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

        let deadline = tokio::time::Instant::now() + DELIVERY_TIMEOUT;
        if !self
            .store
            .until_confirmed(&self.origin, seq, deadline)
            .await
        {
            let waited = format!(
                "the bus accepted it but no mailbox confirmed writing it within {}s",
                DELIVERY_TIMEOUT.as_secs()
            );
            return Err(DeliveryError::Transport(match self.store.last_failure() {
                Some(reason) => format!("{waited}; the subscription reported: {reason}"),
                None => waited,
            }));
        }
        Ok(Receipt {
            id: format!("{}-{seq}", self.origin),
            unread: local.map(|_| self.store.unread(to)),
        })
    }

    /// The bus, opened on first use. The outcome is kept, so a broken transport
    /// is reported the same way on every send.
    async fn transport(&self) -> Result<Arc<Transport>, String> {
        let opened = self
            .transport
            .get_or_init(|| async {
                open_transport(self.store.clone(), self.origin.clone())
                    .await
                    .map(Arc::new)
            })
            .await;
        match opened {
            Ok(transport) => Ok(transport.clone()),
            Err(reason) => Err(reason.clone()),
        }
    }

    /// Publish as another writer on the bus would. Test-only: it skips the
    /// conversation check `deliver` performs.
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
    subscribers: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Transport {
    fn drop(&mut self) {
        // The subscribers own a session of their own, so dropping the bus alone
        // would leave tasks running that nothing can reach.
        for handle in self.subscribers.drain(..) {
            handle.abort();
        }
    }
}

/// Open the mail bus and declare both subscriptions.
///
/// Declared here, not inside the spawned task: a subscription still being
/// spawned can miss the publish that follows it.
///
/// The mail subscription writes and confirms; the confirmation subscription
/// records what other mailboxes wrote for this one. A sender's `deliver` waits
/// on the second, so the process that holds the recipient is the one that
/// decides a send arrived.
async fn open_transport(store: Arc<Store>, origin: String) -> Result<Transport, String> {
    let bus = open_mail_session().await?;
    let session = bus.session();
    let confirms = Publisher::new(MAIL_ACK_TOPIC)
        .with_session(session.clone())
        .map_err(|error| {
            format!("the confirmation publisher on {MAIL_ACK_TOPIC} was refused: {error}")
        })?;
    let mut mail = Subscriber::<Wire>::new(MAIL_TOPIC)
        .with_session(session.clone())
        .await
        .map_err(|error| format!("the mail subscription on {MAIL_TOPIC} was refused: {error}"))?;
    let mut ack = Subscriber::<Ack>::new(MAIL_ACK_TOPIC)
        .with_session(session)
        .await
        .map_err(|error| {
            format!("the confirmation subscription on {MAIL_ACK_TOPIC} was refused: {error}")
        })?;

    let delivery = {
        let store = store.clone();
        tokio::spawn(async move {
            let mut malformed = 0usize;
            loop {
                match mail.recv_outcome().await {
                    RecvOutcome::Payload(wire) => {
                        malformed = 0;
                        if store.write(&wire).is_none() {
                            continue;
                        }
                        let ack = Ack {
                            origin: wire.origin.clone(),
                            seq: wire.seq,
                        };
                        if let Err(error) = confirms.publish(&ack).await {
                            store.record_failure(format!("{MAIL_ACK_TOPIC}: {error}"));
                        }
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
                        if let Some(error) = mail.last_error() {
                            store.record_failure(format!("{MAIL_TOPIC}: {error}"));
                        }
                        break;
                    }
                }
            }
        })
    };

    let confirmed = tokio::spawn(async move {
        let mut malformed = 0usize;
        loop {
            match ack.recv_outcome().await {
                RecvOutcome::Payload(ack) => {
                    malformed = 0;
                    if ack.origin == origin {
                        store.acknowledge(&ack);
                    }
                }
                RecvOutcome::Malformed(error) => {
                    malformed += 1;
                    store.record_failure(format!("{MAIL_ACK_TOPIC}: skipped a payload: {error}"));
                    if malformed >= MAX_MALFORMED {
                        break;
                    }
                }
                RecvOutcome::Closed => {
                    if let Some(error) = ack.last_error() {
                        store.record_failure(format!("{MAIL_ACK_TOPIC}: {error}"));
                    }
                    break;
                }
            }
        }
    });

    Ok(Transport {
        bus,
        subscribers: vec![delivery, confirmed],
    })
}

/// The loopback port every mailbox on this machine shares.
const MAIL_PORT: u16 = 47_913;

/// Where this machine serves agent mail.
fn mail_endpoint() -> String {
    let port = std::env::var("BOS_MAIL_PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(MAIL_PORT);
    format!("tcp/127.0.0.1:{port}")
}

/// The endpoint this process serves, kept for the life of the process: a
/// mailbox that finishes must not take the endpoint down for the mailboxes that
/// are still sending through it.
static MAIL_ROUTER: OnceCell<Bus> = OnceCell::const_new();

/// The session a mailbox opens: one loopback endpoint, scouting off.
///
/// The first mailbox on the machine serves the endpoint as a router and every
/// later one joins it as a client, so a send from another process is written by
/// the mailbox that holds the address. Two peers joined to a third peer cannot
/// reach each other, so the serving side must route. Scouting stays off: agent
/// mail is never offered to the LAN. `BOS_MAIL_PORT` keeps two installations on
/// one machine apart.
async fn open_mail_session() -> Result<Bus, String> {
    let endpoint = mail_endpoint();
    if !MAIL_ROUTER.initialized() && !is_served(&endpoint) {
        let config = BusConfig {
            mode: "router".to_string(),
            listen: Some(vec![endpoint.clone()]),
            scouting: false,
            ..BusConfig::default()
        };
        // A router another process bound first is not an error: this one joins
        // it below like any other client.
        if let Ok(bus) = Bus::try_from(config).await {
            let _ = MAIL_ROUTER.set(bus);
        }
    }

    let config = BusConfig {
        mode: "client".to_string(),
        connect: Some(vec![endpoint]),
        scouting: false,
        ..BusConfig::default()
    };
    let mut last = String::new();
    // The endpoint can be a moment away from accepting a link: a router being
    // started by another process, or the one this process just started.
    for attempt in 0..10 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        match Bus::try_from(config.clone()).await {
            Ok(bus) => {
                await_link(&bus).await;
                return Ok(bus);
            }
            Err(error) => last = error,
        }
    }
    Err(last)
}

/// Wait until a joining mailbox holds the link it opened to the serving one.
///
/// A publish made before the link exists is dropped, and the send would report
/// a transport failure for mail that did arrive later. The wait is bounded: a
/// serving mailbox that never appears is reported by the send, not by opening.
async fn await_link(bus: &Bus) {
    let deadline = tokio::time::Instant::now() + DELIVERY_TIMEOUT;
    loop {
        let mut routers = bus.session().info().routers_zid().await;
        if routers.next().is_some() || tokio::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Whether a mailbox already serves the endpoint on this machine.
fn is_served(endpoint: &str) -> bool {
    let Some(addr) = endpoint.strip_prefix("tcp/") else {
        return false;
    };
    let Ok(addr) = addr.parse::<std::net::SocketAddr>() else {
        return false;
    };
    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok()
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

    /// The bus is machine-wide, so tests sharing a conversation would read each
    /// other's mail; a session id gives production the same isolation.
    fn conversation() -> String {
        uuid::Uuid::new_v4().to_string()
    }

    fn party(session: &str, address: &str, kind: PartyKind) -> Party {
        Party {
            address: address.to_string(),
            session: session.to_string(),
            kind,
            title: address.to_string(),
            parent: String::new(),
        }
    }

    #[test]
    fn agent_mail_shares_one_loopback_endpoint() {
        let endpoint = mail_endpoint();
        assert!(
            endpoint.starts_with("tcp/127.0.0.1:"),
            "every mailbox of this machine meets on one loopback endpoint: {endpoint}"
        );
    }

    /// Delivering is not reading: the envelope waits in the inbox.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_delivered_message_waits_until_it_is_drained() {
        let mailbox = Mailbox::default();
        let s = conversation();
        mailbox.open(party(&s, "root", PartyKind::Root));
        mailbox.open(party(&s, "sub-1", PartyKind::Run));
        let receipt = mailbox
            .deliver(
                &s,
                "sub-1",
                "root",
                Some("where the parser lives"),
                "the parser is in src/parse.rs",
                None,
            )
            .await
            .expect("delivered");
        assert_eq!(receipt.unread, Some(1));
        assert_eq!(mailbox.unread("root"), 1);
        assert_eq!(mailbox.arrived(), 1, "the envelope came through the bus");
        let drained = mailbox.drain("root");
        assert_eq!(drained.len(), 1, "one envelope for one receipt");
        assert_eq!(drained[0].id, receipt.id, "the receipt names the envelope");
        assert_eq!(drained[0].from, "sub-1");
        assert_eq!(
            drained[0].subject.as_deref(),
            Some("where the parser lives")
        );
        assert_eq!(drained[0].text, "the parser is in src/parse.rs");
        assert!(mailbox.drain("root").is_empty());
    }

    /// An address of another conversation is refused, not silently swallowed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn another_conversations_address_refuses_the_message() {
        let mailbox = Mailbox::default();
        let s = conversation();
        mailbox.open(party(&s, "root", PartyKind::Root));
        let mut other = party(&s, "sub-9", PartyKind::Run);
        other.session = format!("{s}-other");
        mailbox.open(other);
        assert_eq!(
            mailbox
                .deliver(&s, "root", "sub-9", None, "hello", None)
                .await,
            Err(DeliveryError::Unknown)
        );
        assert_eq!(mailbox.unread("sub-9"), 0);
        assert_eq!(mailbox.arrived(), 0, "nothing was published");
    }

    /// A recipient in another mailbox is confirmed by THAT mailbox: the sender
    /// holds no address and no inbox for it, and still learns the send arrived.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn another_mailbox_confirms_the_write() {
        let s = conversation();
        let sender = Mailbox::default();
        sender.open(party(&s, "root-a", PartyKind::Root));
        let receiver = Mailbox::default();
        receiver.open(party(&s, "root-b", PartyKind::Root));
        receiver.open(party(&s, "run-b", PartyKind::Run));
        // Warm the receiver's subscriptions the way its first send would.
        receiver
            .deliver(&s, "root-b", "run-b", None, "a local send", None)
            .await
            .expect("delivered");
        assert_eq!(receiver.drain("run-b").len(), 1);

        let outcome = sender
            .deliver(&s, "root-a", "run-b", None, "from the other mailbox", None)
            .await
            .expect("delivered");
        assert_eq!(
            outcome.unread, None,
            "the sender holds no inbox for run-b, so it reports no unread count"
        );
        let arrived = receiver
            .until(
                "run-b",
                Some(tokio::time::Instant::now() + Duration::from_secs(10)),
                || receiver.take_answer("run-b", "root-a", ""),
            )
            .await
            .expect("the other mailbox wrote the message");
        assert_eq!(arrived.text, "from the other mailbox");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reopening_an_address_keeps_the_inbox() {
        let mailbox = Mailbox::default();
        let s = conversation();
        mailbox.open(party(&s, "root", PartyKind::Root));
        mailbox
            .deliver(&s, "sub-1", "root", None, "first", None)
            .await
            .expect("delivered");
        mailbox.open(party(&s, "root", PartyKind::Root));
        assert_eq!(mailbox.unread("root"), 1);
    }

    #[test]
    fn the_roster_is_one_conversation() {
        let mailbox = Mailbox::default();
        let s = conversation();
        mailbox.open(party(&s, "a", PartyKind::Root));
        mailbox.open(party(&s, "b", PartyKind::Run));
        let mut other = party(&s, "c", PartyKind::Run);
        other.session = format!("{s}-other");
        mailbox.open(other);
        let roster: Vec<String> = mailbox
            .parties(&s)
            .into_iter()
            .map(|party| party.address)
            .collect();
        assert_eq!(roster, ["a", "b"]);
        assert_eq!(
            mailbox.party("c").expect("a party").session,
            format!("{s}-other")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn taking_one_reply_leaves_the_rest_of_the_inbox() {
        let mailbox = Mailbox::default();
        let s = conversation();
        mailbox.open(party(&s, "root", PartyKind::Root));
        mailbox.open(party(&s, "sub-1", PartyKind::Run));
        mailbox.open(party(&s, "sub-2", PartyKind::Run));
        mailbox
            .deliver(
                &s,
                "sub-1",
                "root",
                None,
                "the answer you waited for",
                Some("root-1"),
            )
            .await
            .expect("delivered");
        mailbox
            .deliver(&s, "sub-2", "root", None, "unrelated news", None)
            .await
            .expect("delivered");
        let taken = mailbox
            .take_answer("root", "sub-1", "root-1")
            .expect("the answer");
        assert_eq!(taken.text, "the answer you waited for");
        assert!(mailbox.take_answer("root", "sub-1", "root-1").is_none());
        let rest = mailbox.drain("root");
        assert_eq!(rest.len(), 1, "the other sender's mail survived the wait");
        assert_eq!(rest[0].from, "sub-2");
    }

    /// The delivery itself wakes a waiting reader.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_delivery_wakes_a_waiting_reader() {
        let mailbox = Arc::new(Mailbox::default());
        let s = conversation();
        mailbox.open(party(&s, "root", PartyKind::Root));
        mailbox.open(party(&s, "sub-1", PartyKind::Run));
        let waiter = {
            let mailbox = mailbox.clone();
            tokio::spawn(async move {
                mailbox
                    .until("root", None, || {
                        let drained = mailbox.drain("root");
                        (!drained.is_empty()).then_some(drained)
                    })
                    .await
            })
        };
        // Let the waiter register first, so this proves the wakeup.
        tokio::task::yield_now().await;
        mailbox
            .deliver(&s, "sub-1", "root", None, "the answer", None)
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
        let s = conversation();
        mailbox.open(party(&s, "root", PartyKind::Root));
        mailbox
            .deliver(&s, "sub-1", "root", None, "waiting for you", None)
            .await
            .expect("delivered");
        let drained = mailbox
            .until("root", None, || {
                let drained = mailbox.drain("root");
                (!drained.is_empty()).then_some(drained)
            })
            .await
            .expect("already-delivered mail");
        assert_eq!(drained.len(), 1);
        let past = Some(tokio::time::Instant::now());
        assert!(mailbox.until("root", past, || Some(())).await.is_some());
        let empty: Option<Vec<Envelope>> = mailbox
            .until("root", past, || {
                let drained = mailbox.drain("root");
                (!drained.is_empty()).then_some(drained)
            })
            .await;
        assert!(empty.is_none());
    }

    /// The inbox is bounded, and the bound is the oldest envelope.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_abandoned_inbox_drops_its_oldest_mail() {
        let mailbox = Mailbox::default();
        let s = conversation();
        mailbox.open(party(&s, "root", PartyKind::Root));
        for turn in 0..INBOX_LIMIT + 3 {
            mailbox
                .deliver(&s, "sub-1", "root", None, &format!("message {turn}"), None)
                .await
                .expect("delivered");
        }
        let drained = mailbox.drain("root");
        assert_eq!(drained.len(), INBOX_LIMIT);
        assert_eq!(drained[0].text, "message 3");
    }

    /// A publish from anything else on the topic arrives the way a local send
    /// does, which is what makes another process reachable.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_publish_from_another_writer_reaches_the_inbox() {
        let mailbox = Mailbox::default();
        let s = conversation();
        mailbox.open(party(&s, "root", PartyKind::Root));
        mailbox
            .publish_for_test(&Wire {
                origin: "elsewhere".to_string(),
                seq: 7,
                session: s.clone(),
                to: "root".to_string(),
                from: "sub-9".to_string(),
                subject: Some("from elsewhere".to_string()),
                text: "from another process".to_string(),
                in_reply_to: None,
                at_ms: now_ms(),
            })
            .await
            .expect("the bus accepts the publish");

        let waited = mailbox
            .until(
                "root",
                Some(tokio::time::Instant::now() + Duration::from_secs(10)),
                || mailbox.take_answer("root", "sub-9", ""),
            )
            .await
            .expect("the published message reached the inbox");
        assert_eq!(waited.text, "from another process");
        assert_eq!(waited.id, "elsewhere-7");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_publish_for_another_conversation_is_dropped() {
        let mailbox = Mailbox::default();
        let s = conversation();
        mailbox.open(party(&s, "root", PartyKind::Root));
        mailbox
            .publish_for_test(&Wire {
                origin: "elsewhere".to_string(),
                seq: 8,
                session: "another conversation".to_string(),
                to: "root".to_string(),
                from: "sub-9".to_string(),
                subject: None,
                text: "not for this conversation".to_string(),
                in_reply_to: None,
                at_ms: now_ms(),
            })
            .await
            .expect("the bus accepts the publish");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(mailbox.drain("root").is_empty());
        assert_eq!(mailbox.arrived(), 0);
    }
}
