//! `rcp2ctl daemon`: owns the board's control session and serves its state.
//!
//! Once subscribed (the handshake), the board queues a notification for every
//! change and waits for them to be read before it can power off (I-016), so
//! this service reads its HID interface for as long as it runs, and only
//! subscribes when asked (D-041, table A of `05-Etats-et-flux`): a board
//! nobody asked to follow still powers off after the computer. Once
//! subscribed, it keeps an up-to-date copy of the board's state tree, which
//! other commands read through a private Unix socket. It writes a setting to
//! the board only when a client asks (`rcp2ctl set`), one at a time, after
//! checking it against the current state, and reads the state back to tell
//! whether the board took it (D-044, table W of `05-Etats-et-flux` § 7 bis).
//! Alongside, it recreates the named outputs when the board's sound card
//! comes back (see [`crate::keeper`]).

use std::fs;
use std::io::{self, BufRead as _, BufReader, Read as _, Write};
use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use rcp2_proto::{
    BoardState, Change, DumpAssembler, Incoming, Message, Node, Var, WriteValue, apply_property,
    classify, encode_message,
};
use serde::{Deserialize, Serialize};

/// Socket file name inside the runtime directory.
const SOCKET_NAME: &str = "board.sock";
/// How often to look for the board while it is absent.
const RECONNECT_EVERY: Duration = Duration::from_secs(2);
/// Largest request accepted from a client.
const MAX_REQUEST: u64 = 256;
/// How long a client may take to send its request.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(2);
/// Version of the socket protocol.
/// 2: channels carry their source code, fader levels may be unreadable.
/// 3: the previous state is kept, marked refreshing, while a new dump is read.
/// 4: a client turned away is told so (`{"error":"busy"}`, no version).
/// 5: `starting`, while the service has not finished its first look at the
///    board.
/// 6: each channel carries its live level; `faders` (whose `faderLevel` is
///    not the fader's position, I-013) becomes `fader_count`.
/// 7: `subscribed`, and the `follow` request: the service subscribes to the
///    board only when asked (D-041).
/// 8: the `set` and `check` requests: write one processing setting, or show
///    what would be written (D-044).
pub(crate) const PROTOCOL_VERSION: u32 = 8;
/// How long the previous state is still served while a new dump is awaited:
/// a dump takes a moment, one that never comes must not leave old values.
const STALE_FOR: Duration = Duration::from_secs(15);
/// Least time between two requests for a new dump.
const RESYNC_EVERY: Duration = Duration::from_secs(5);
/// A dump awaited with no chunk for this long has stopped (or never
/// started): it is asked for again. A dump (90 to 140 KB depending on the
/// firmware) is a few hundred chunks read as they come; this margin is not
/// measured.
const CHUNK_SILENCE: Duration = Duration::from_secs(2);
/// How often the session looks at the time when the board is quiet.
const TICK: Duration = Duration::from_millis(250);
/// Lock file next to the socket: held by the running instance.
const LOCK_NAME: &str = "board.lock";
/// Notifications kept while waiting for a dump; beyond that, a new dump is
/// needed anyway.
const MAX_PENDING: usize = 1024;
/// Clients served at the same time.
const MAX_CLIENTS: usize = 8;
/// How long a client's whole request may take, from sending it to the end
/// of the answer.
pub(crate) const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
/// Largest answer a client accepts.
const MAX_ANSWER: usize = 1 << 20;
/// The line sent to a client turned away because enough are being served.
const BUSY_ANSWER: &str = "{\"error\":\"busy\"}";
/// Pause after a failed `accept`, so a persistent error cannot spin.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(200);
/// How long after a write the state read back may take to come (W9): the
/// board does not echo our writes, so a new dump is asked for, at most
/// [`RESYNC_EVERY`] after the previous one, and takes a second or two.
const VERIFY_WITHIN: Duration = RESYNC_EVERY.saturating_add(CHUNK_SILENCE.saturating_mul(2));
/// How long the client of a write waits for its outcome: the check, the
/// session's next look at the queue, and a margin.
pub(crate) const WRITE_TIMEOUT: Duration = VERIFY_WITHIN.saturating_add(Duration::from_secs(3));

/// Error of the service or of a client of it.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DaemonError {
    #[error("XDG_RUNTIME_DIR is not set or not absolute: cannot place the private socket")]
    NoRuntimeDir,
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("another board service is already running ({0})")]
    AlreadyRunning(PathBuf),
    #[error("the board service is not running (`rcp2ctl hid setup` installs and starts it)")]
    NotRunning,
    #[error("the board service sent an invalid answer: {0}")]
    BadAnswer(String),
    #[error(
        "the board service is older than this rcp2ctl: restart it with this one (`rcp2ctl hid setup` for the systemd service)"
    )]
    ServiceOlder,
    #[error("the board service is newer than this rcp2ctl: use the rcp2ctl it was installed with")]
    ServiceNewer,
    #[error("the board service is busy")]
    Busy,
    #[error("the board service did not answer in time")]
    NoAnswer,
    #[error("the board service closed the connection without answering")]
    Dropped,
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> DaemonError + use<> {
    let path = path.to_owned();
    move |source| DaemonError::Io { path, source }
}

/// `$XDG_RUNTIME_DIR/rodecasterpro2-linux/board.sock`: the runtime directory
/// belongs to the user alone (mode 0700, created by systemd-logind).
pub(crate) fn socket_path() -> Result<PathBuf, DaemonError> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or(DaemonError::NoRuntimeDir)?;
    Ok(runtime.join(rcp2_audio::APP_DIR).join(SOCKET_NAME))
}

/// One channel strip, as sent to clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChannelDto {
    /// Position under the root of the board's state tree.
    pub(crate) index: usize,
    /// Human-readable source.
    pub(crate) source: String,
    /// The board's source code (`channelInputSource`), if readable.
    pub(crate) code: Option<i32>,
    /// Output muted, if reported.
    pub(crate) muted: Option<bool>,
    /// Level set by its fader (0–127), if readable; none for an empty strip.
    pub(crate) level: Option<i32>,
}

/// The board state, as sent to clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent flags of the socket protocol, read by clients one by one"
)]
pub(crate) struct StateDto {
    pub(crate) version: u32,
    /// A session with the board is open.
    pub(crate) connected: bool,
    /// The board's state is known (false while the first dump is read, and
    /// when a new one takes too long).
    pub(crate) state_known: bool,
    /// The state is the previous one: a new dump is being read.
    pub(crate) refreshing: bool,
    /// The service has not finished its first look at the board (searching
    /// it, or reading its first dump); bounded by [`STALE_FOR`].
    pub(crate) starting: bool,
    /// The board is subscribed, or about to be (asked to follow it): it must
    /// then be powered off before the computer (I-016).
    pub(crate) subscribed: bool,
    pub(crate) firmware: Option<String>,
    pub(crate) channels: Vec<ChannelDto>,
    /// Number of physical faders: strip `n` sits on fader `n + 1`.
    pub(crate) fader_count: usize,
    /// Notifications applied since the last full state dump.
    pub(crate) notifications: u64,
}

impl StateDto {
    fn new(shared: &Shared, now: Instant) -> Self {
        let Shared {
            connected,
            subscribed,
            follow_wanted,
            ref tree,
            refreshing_since,
            starting_since,
            notifications,
            ..
        } = *shared;
        let recent = |since: Instant| now.saturating_duration_since(since) < STALE_FOR;
        let tree = tree
            .as_ref()
            .filter(|_| refreshing_since.is_none_or(recent));
        let state = tree.map(BoardState::from_tree).unwrap_or_default();
        Self {
            version: PROTOCOL_VERSION,
            connected,
            state_known: tree.is_some(),
            refreshing: tree.is_some() && refreshing_since.is_some(),
            starting: starting_since.is_some_and(recent),
            subscribed: subscribed || follow_wanted,
            firmware: state.firmware,
            channels: state
                .channels
                .iter()
                .map(|channel| ChannelDto {
                    index: channel.index,
                    source: channel.source.to_string(),
                    code: channel.source.code(),
                    muted: channel.muted,
                    level: channel.level,
                })
                .collect(),
            fader_count: state.fader_count,
            notifications,
        }
    }
}

/// What the session thread shares with the socket server.
#[derive(Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts of the session, each set and read on its own"
)]
struct Shared {
    connected: bool,
    /// The handshake was sent in this session (A2, A3).
    subscribed: bool,
    /// Asked to follow the board (A3): subscribed at the session's next look.
    follow_wanted: bool,
    /// The last complete state, kept while a new dump is read.
    tree: Option<Node>,
    /// Since when the tree is not the board's: a new dump was asked for, or
    /// its shape is unsure. Until a new dump is in.
    refreshing_since: Option<Instant>,
    /// When the service started, until its first look at the board is over
    /// (first dump in, board not found, or session ended).
    starting_since: Option<Instant>,
    notifications: u64,
    /// A write waiting for the session to send it (W6).
    queued: Option<Job>,
    /// A write is queued or being checked: another is refused (W7).
    writing: bool,
}

type SharedState = Arc<Mutex<Shared>>;

fn lock(shared: &SharedState) -> std::sync::MutexGuard<'_, Shared> {
    // A panic elsewhere cannot leave this plain data half-updated in a
    // harmful way: keep serving it.
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs the service until killed: binds the socket, then keeps a session
/// with the board, reconnecting after unplugs.
///
/// # Errors
///
/// Returns [`DaemonError`] if the socket cannot be set up or another
/// instance is running.
pub(crate) fn run(log: &mut impl Write) -> Result<(), DaemonError> {
    // Held for as long as the service runs.
    let (_lock, listener) = bind(&socket_path()?)?;
    if let Ok(crate::service::UnitState::Outdated) =
        crate::service::unit_path().and_then(|path| crate::service::unit_state(&path))
    {
        let _ = writeln!(
            log,
            "this unit was written by an older version: run `rcp2ctl hid setup` to update it"
        );
    }
    let shared = SharedState::new(Mutex::new(Shared {
        starting_since: Some(Instant::now()),
        ..Shared::default()
    }));
    let server_state = Arc::clone(&shared);
    thread::spawn(move || serve(&listener, &server_state));
    thread::spawn(|| crate::keeper::run(&mut io::stderr()));
    let sys_class = Path::new(rcp2_hid::SYS_CLASS_HIDRAW);
    loop {
        match rcp2_hid::find_device(sys_class).and_then(|path| {
            let board = rcp2_hid::Board::open(&path)?;
            Ok((path, board))
        }) {
            Ok((path, board)) => {
                let _ = writeln!(
                    log,
                    "board found at {}: reading it (not followed until asked)",
                    path.display()
                );
                let reason = session(board, &shared, log);
                let _ = writeln!(log, "session ended: {reason}");
                session_ended(&shared);
            }
            Err(err) => {
                board_absent(&shared);
                if !matches!(err, rcp2_hid::HidError::NotFound) {
                    let _ = writeln!(log, "{err}");
                }
            }
        }
        thread::sleep(RECONNECT_EVERY);
    }
}

/// S1: no board to read, the first look is over.
fn board_absent(shared: &SharedState) {
    lock(shared).starting_since = None;
}

/// S11, A5: the session is over, and starting with it; a blank state until
/// the board is found again. A subscription, or a wish to follow, is not kept
/// for the next session (A7).
fn session_ended(shared: &SharedState) {
    *lock(shared) = Shared::default();
}

/// A1: the board is found and read, not subscribed (a session starts from
/// the blank state [`session_ended`] leaves): nothing to wait for, the first
/// look is over.
fn session_started(shared: &SharedState) {
    let mut state = lock(shared);
    state.connected = true;
    state.starting_since = None;
}

/// A3, A7: a client asks to follow the board. Refused (`false`) without a
/// board; otherwise its state is read from then on (`starting`), and the
/// session subscribes at its next look.
fn follow(shared: &SharedState, now: Instant) -> bool {
    let mut state = lock(shared);
    if !state.connected {
        return false;
    }
    if !state.subscribed && !state.follow_wanted {
        state.follow_wanted = true;
        state.starting_since = Some(now);
    }
    true
}

/// Whether the session must subscribe now: asked to (A3), or the board sends
/// while nobody subscribed in this session, so an earlier one did (A2).
/// Recorded as done: the caller sends the handshake.
fn take_subscription(shared: &SharedState, report_seen: bool, now: Instant) -> bool {
    let mut state = lock(shared);
    if state.subscribed || !(state.follow_wanted || report_seen) {
        return false;
    }
    state.subscribed = true;
    state.follow_wanted = false;
    state.starting_since.get_or_insert(now);
    true
}

// Table W of `05-Etats-et-flux` § 7 bis: writing one setting (D-044).

/// A value in a write's outcome.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum Value {
    Bool(bool),
    Number(f64),
    /// Any other type, as text (never written by `set`).
    Text(String),
}

impl Value {
    fn of(var: &Var) -> Self {
        match var {
            Var::Bool(value) => Self::Bool(*value),
            Var::Double(value) => Self::Number(*value),
            Var::Int(value) => Self::Number(f64::from(*value)),
            other => Self::Text(format!("{other:?}")),
        }
    }
}

/// What became of a write, as sent to the client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WriteOutcome {
    /// W1 to W4, W7: nothing sent.
    Refused { reason: String },
    /// `check` (`--dry-run`): what would be sent; nothing sent.
    Planned { before: Value, reports: Vec<String> },
    /// W6: sent, and the state read back holds the new value.
    Verified { before: Value, after: Value },
    /// W6: sent, but the state read back holds another value (none: the
    /// property is gone).
    NotTaken { before: Value, after: Option<Value> },
    /// W9: sent (or perhaps sent), but no state read back in time.
    Unverified { before: Value, reason: String },
    /// W8: not sent, or only part of it; the session ended.
    Interrupted { before: Value, reason: String },
}

/// The answer to `set` and `check`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct WriteDto {
    pub(crate) version: u32,
    pub(crate) outcome: WriteOutcome,
}

/// A write a client asks for: the strip by its tree index and the source
/// the client saw feeding it (checked again: the client does not guess),
/// the property, and its raw value.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WriteRequest {
    /// Only show what would be sent (`check`).
    pub(crate) dry_run: bool,
    pub(crate) index: usize,
    pub(crate) source: i32,
    pub(crate) property: String,
    pub(crate) value: WriteValue,
}

impl WriteRequest {
    /// The request line: `set|check <index> <source> <property> <value>`.
    pub(crate) fn line(&self) -> String {
        let verb = if self.dry_run { "check" } else { "set" };
        let value = match &self.value {
            WriteValue::Bool(value) => value.to_string(),
            WriteValue::Double(value) => value.to_string(),
            WriteValue::Int(value) => value.to_string(),
            WriteValue::String(value) => value.clone(),
        };
        format!(
            "{verb} {} {} {} {value}",
            self.index, self.source, self.property
        )
    }

    /// Reads a request line; `None` if it is not a write request. Only
    /// booleans and numbers are taken: `set` writes nothing else.
    fn parse(line: &str) -> Option<Self> {
        let mut words = line.split_ascii_whitespace();
        let dry_run = match words.next()? {
            "set" => false,
            "check" => true,
            _ => return None,
        };
        let index = words.next()?.parse().ok()?;
        let source = words.next()?.parse().ok()?;
        let property = words.next()?.to_owned();
        let value = match words.next()? {
            "true" => WriteValue::Bool(true),
            "false" => WriteValue::Bool(false),
            number => WriteValue::Double(number.parse().ok()?),
        };
        words.next().is_none().then_some(Self {
            dry_run,
            index,
            source,
            property,
            value,
        })
    }
}

/// A write accepted, waiting to be sent and checked by the session.
struct Job {
    request: WriteRequest,
    reply: mpsc::Sender<WriteOutcome>,
}

/// W1: the state a write is checked against, if it is the board's.
fn ready(state: &Shared) -> Result<&Node, String> {
    if !state.connected {
        return Err("the board is not connected".to_owned());
    }
    if !state.subscribed {
        return Err(
            "the board is not followed: run `rcp2ctl board` first, then try again".to_owned(),
        );
    }
    match &state.tree {
        Some(tree) if state.refreshing_since.is_none() && state.starting_since.is_none() => {
            Ok(tree)
        }
        _ => Err("the board's state is being read: try again in a moment".to_owned()),
    }
}

/// Checks a write against the state the session has (W1 to W4).
fn plan(state: &Shared, request: &WriteRequest) -> Result<rcp2_proto::Plan, String> {
    let tree = ready(state)?;
    rcp2_proto::plan(
        tree,
        request.index,
        request.source,
        &request.property,
        request.value.clone(),
    )
    .map_err(|refusal| refusal.to_string())
}

/// The reports of a message as hex, for `check`: report ID, then the bytes
/// that carry the message (the zero padding left out).
fn reports_hex(message: &Message) -> Result<Vec<String>, String> {
    let body = encode_message(message).map_err(|err| err.to_string())?;
    let len = u32::try_from(body.len()).map_err(|err| err.to_string())?;
    let mut stream = len.to_le_bytes().to_vec();
    stream.extend(body);
    Ok(stream
        .chunks(rcp2_proto::PROPERTY_REPORT_DATA_LEN)
        .map(|chunk| {
            std::iter::once(rcp2_proto::PROPERTY_OUT_REPORT_ID)
                .chain(chunk.iter().copied())
                .map(|byte| format!("{byte:02x}"))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect())
}

/// A write request from a client: refused, shown (`check`), or queued for
/// the session (W7: one at a time), whose outcome then comes on the
/// returned channel. The value shown as before is the one checked now.
fn admit(
    shared: &SharedState,
    request: WriteRequest,
) -> Result<(Value, mpsc::Receiver<WriteOutcome>), WriteOutcome> {
    let refused = |reason: String| WriteOutcome::Refused { reason };
    let mut state = lock(shared);
    let planned = plan(&state, &request).map_err(refused)?;
    let before = Value::of(&planned.before);
    if request.dry_run {
        let reports = reports_hex(&planned.message).map_err(refused)?;
        return Err(WriteOutcome::Planned { before, reports });
    }
    if state.writing {
        return Err(refused(
            "another write is in progress: try again in a moment".to_owned(),
        ));
    }
    let (reply, outcome) = mpsc::channel();
    state.queued = Some(Job { request, reply });
    state.writing = true;
    Ok((before, outcome))
}

/// What the client is told once its write is queued: the session's
/// outcome, or, if the session ended or took too long, what is known.
fn await_outcome(before: Value, outcome: &mpsc::Receiver<WriteOutcome>) -> WriteOutcome {
    match outcome.recv_timeout(VERIFY_WITHIN.saturating_add(TICK.saturating_mul(4))) {
        Ok(outcome) => outcome,
        // Dropped unsent with the session (W8).
        Err(RecvTimeoutError::Disconnected) => WriteOutcome::Interrupted {
            before,
            reason: "the board's session ended before the write was sent".to_owned(),
        },
        Err(RecvTimeoutError::Timeout) => WriteOutcome::Unverified {
            before,
            reason: "the board service did not report on the write in time".to_owned(),
        },
    }
}

/// The write being sent and checked, kept by the session thread.
#[derive(Default)]
struct Writes {
    check: Option<Check>,
}

/// A write sent, waiting for the state read back.
struct Check {
    job: Job,
    before: Value,
    sent_at: Instant,
    /// A dump was asked for since it was sent: the next one in holds it
    /// (one asked for earlier may not).
    asked: bool,
}

impl Writes {
    /// Takes the queued write, if no other is being checked, checks it
    /// again against the state of now (D-017), and sends it with `send`
    /// (W6): `true` if sent, and a new dump must be asked for. `Err` if
    /// sending failed: the session must end (W8).
    fn start(
        &mut self,
        shared: &SharedState,
        now: Instant,
        send: impl FnOnce(&Message) -> Result<(), rcp2_hid::HidError>,
    ) -> Result<bool, rcp2_hid::HidError> {
        if self.check.is_some() {
            return Ok(false);
        }
        let mut state = lock(shared);
        let Some(job) = state.queued.take() else {
            return Ok(false);
        };
        let planned = match plan(&state, &job.request) {
            Ok(planned) => planned,
            Err(reason) => {
                state.writing = false;
                drop(state);
                let _ = job.reply.send(WriteOutcome::Refused { reason });
                return Ok(false);
            }
        };
        drop(state);
        let before = Value::of(&planned.before);
        match send(&planned.message) {
            Ok(()) => {
                self.check = Some(Check {
                    job,
                    before,
                    sent_at: now,
                    asked: false,
                });
                Ok(true)
            }
            Err(err) => {
                finish(
                    shared,
                    job,
                    WriteOutcome::Interrupted {
                        before,
                        reason: err.to_string(),
                    },
                );
                Err(err)
            }
        }
    }

    /// A dump was asked for: the next one in is read for the check.
    fn asked(&mut self) {
        if let Some(check) = &mut self.check {
            check.asked = true;
        }
    }

    /// A dump is in: if asked for after the write, it tells whether the
    /// board took it (W6).
    fn dump_in(&mut self, shared: &SharedState) {
        if !self.check.as_ref().is_some_and(|check| check.asked) {
            return;
        }
        let Some(Check { job, before, .. }) = self.check.take() else {
            return;
        };
        let read = lock(shared).tree.as_ref().and_then(|tree| {
            tree.children
                .get(job.request.index)?
                .property(&job.request.property)
                .cloned()
        });
        let outcome = match read {
            Some(read) if rcp2_proto::same_value(&job.request.value, &read) => {
                WriteOutcome::Verified {
                    before,
                    after: Value::of(&read),
                }
            }
            read => WriteOutcome::NotTaken {
                before,
                after: read.as_ref().map(Value::of),
            },
        };
        finish(shared, job, outcome);
    }

    /// W9: no state read back in time.
    fn expire(&mut self, shared: &SharedState, now: Instant) {
        if self
            .check
            .as_ref()
            .is_some_and(|check| now.saturating_duration_since(check.sent_at) >= VERIFY_WITHIN)
        {
            self.unverified(shared, "the board's state was not read back in time");
        }
    }

    /// W8, W9: the session ends with a write sent but not checked.
    fn session_ended(&mut self, shared: &SharedState) {
        self.unverified(
            shared,
            "the board's session ended before the state was read back",
        );
    }

    fn unverified(&mut self, shared: &SharedState, reason: &str) {
        if let Some(Check { job, before, .. }) = self.check.take() {
            let reason = reason.to_owned();
            finish(shared, job, WriteOutcome::Unverified { before, reason });
        }
    }
}

/// Tells the client, and lets the next write in (W7).
fn finish(shared: &SharedState, job: Job, outcome: WriteOutcome) {
    let Job { reply, .. } = job;
    lock(shared).writing = false;
    // The client may have given up: nothing to tell then.
    let _ = reply.send(outcome);
}

/// Takes the instance lock, then binds the socket in a private directory,
/// replacing one left by a killed instance. The lock (released by the
/// kernel when the process ends, however it ends) is what tells a running
/// instance, frozen or not, from a leftover socket; a socket someone listens
/// on is kept too, for an instance older than the lock.
fn bind(path: &Path) -> Result<(fs::File, UnixListener), DaemonError> {
    let dir = path.parent().ok_or_else(|| {
        io_err(path)(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no directory to place the socket in",
        ))
    })?;
    fs::create_dir_all(dir).map_err(io_err(dir))?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(io_err(dir))?;
    let lock_path = dir.join(LOCK_NAME);
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(io_err(&lock_path))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            return Err(DaemonError::AlreadyRunning(path.to_owned()));
        }
        Err(fs::TryLockError::Error(err)) => return Err(io_err(&lock_path)(err)),
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        // Not ours to remove.
        if !meta.file_type().is_socket() {
            return Err(DaemonError::AlreadyRunning(path.to_owned()));
        }
        // Listened on (a full backlog says so too): an instance without the
        // lock.
        match connect_now(path) {
            Err(err) if err.kind() != io::ErrorKind::WouldBlock => {}
            _ => return Err(DaemonError::AlreadyRunning(path.to_owned())),
        }
        match fs::remove_file(path) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(io_err(path)(err)),
            _ => {}
        }
    }
    let listener = UnixListener::bind(path).map_err(io_err(path))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(io_err(path))?;
    Ok((lock, listener))
}

/// One session with the board, until it is unplugged or a read fails: read
/// all along, subscribed only when table A says so; a write sent and not yet
/// checked is reported unverified when it ends (W8, W9).
fn session(board: rcp2_hid::Board, shared: &SharedState, log: &mut impl Write) -> String {
    let mut writes = Writes::default();
    let reason = read_board(board, shared, log, &mut writes);
    writes.session_ended(shared);
    reason
}

fn read_board(
    mut board: rcp2_hid::Board,
    shared: &SharedState,
    log: &mut impl Write,
    writes: &mut Writes,
) -> String {
    let reports = match board.reports(Instant::now()) {
        Ok(reports) => reports,
        Err(err) => return err.to_string(),
    };
    session_started(shared);
    let mut sync = Tracker::default();
    loop {
        let report = match reports.recv_timeout(TICK) {
            Ok(Ok(report)) => Some(report),
            Ok(Err(err)) => return format!("read error: {err}"),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return "reader stopped".to_owned(),
        };
        let now = Instant::now();
        if take_subscription(shared, report.is_some(), now) {
            let why = if report.is_some() {
                "the board sends without a handshake (subscribed earlier)"
            } else {
                "asked to follow the board"
            };
            let _ = writeln!(log, "{why}: subscribing, power the board off before the PC");
            // The report that told is not read: the dump replaces it.
            sync.start_request(shared, now);
            if let Err(err) = board.handshake() {
                return err.to_string();
            }
            continue;
        }
        let step = look(
            &mut sync,
            writes,
            shared,
            now,
            report.as_ref().map(|report| report.bytes.as_slice()),
            |message| board.send(message),
        );
        match step {
            Ok(Look { wrote, ask_dump }) => {
                if wrote {
                    let _ = writeln!(log, "setting written: reading the board's state back");
                }
                if ask_dump {
                    let _ = writeln!(
                        log,
                        "state copy out of date: asking the board for a new dump"
                    );
                    if let Err(err) = board.handshake() {
                        return err.to_string();
                    }
                }
            }
            Err(err) => return format!("write failed: {err}"),
        }
    }
}

/// What one look of the session did.
#[derive(Debug, PartialEq, Eq)]
struct Look {
    /// A write was sent.
    wrote: bool,
    /// A new dump is asked for: the caller sends the handshake.
    ask_dump: bool,
}

/// One look of a subscribed session: the report received (if any) is read,
/// the write being checked is told its outcome or expires (W6, W9), a queued
/// write is sent with `send` (the board does not echo it, so the copy is
/// then out of date and read again), and a new dump is asked for when due.
fn look(
    sync: &mut Tracker,
    writes: &mut Writes,
    shared: &SharedState,
    now: Instant,
    report: Option<&[u8]>,
    send: impl FnOnce(&Message) -> Result<(), rcp2_hid::HidError>,
) -> Result<Look, rcp2_hid::HidError> {
    if let Some(report) = report
        && sync.handle(report, shared, now)
    {
        writes.dump_in(shared);
    }
    writes.expire(shared, now);
    let wrote = writes.start(shared, now, send)?;
    if wrote {
        sync.need(shared, now);
    }
    let ask_dump = sync.due(now);
    if ask_dump {
        sync.start_request(shared, now);
        writes.asked();
    }
    Ok(Look { wrote, ask_dump })
}

/// Keeps the copy of the board state in step with the board. Told the time
/// rather than reading it, so its rules are tested without a board.
#[derive(Default)]
struct Tracker {
    assembler: DumpAssembler,
    /// Property changes received while the tree is not the board's, for the
    /// new one.
    pending: Vec<Change>,
    last_request: Option<Instant>,
    /// A new dump is needed: asked for as soon as the rate limit allows,
    /// and once the dump being read is in.
    wanted: bool,
    /// While a dump is awaited: when it last showed progress (asked for, or
    /// a chunk received).
    progress: Option<Instant>,
}

impl Tracker {
    /// Records that a full dump (the handshake) is being asked for,
    /// forgetting partial data; the current tree is still served, as
    /// refreshing, until the dump is in.
    fn start_request(&mut self, shared: &SharedState, now: Instant) {
        self.assembler = DumpAssembler::default();
        self.pending.clear();
        self.last_request = Some(now);
        self.progress = Some(now);
        self.wanted = false;
        lock(shared).refreshing_since.get_or_insert(now);
    }

    /// Whether to ask for a new dump now: one is needed, or the awaited one
    /// has gone silent; never while one is arriving, and at most one request
    /// every [`RESYNC_EVERY`].
    fn due(&self, now: Instant) -> bool {
        let arriving = self
            .progress
            .is_some_and(|at| now.saturating_duration_since(at) < CHUNK_SILENCE);
        let silent = self.progress.is_some() && !arriving;
        let allowed = self
            .last_request
            .is_none_or(|last| now.saturating_duration_since(last) >= RESYNC_EVERY);
        !arriving && (self.wanted || silent) && allowed
    }

    /// The copy is out of date: its shape is unsure, so nothing more is
    /// applied to it (changes wait for a new dump) and it is served as
    /// refreshing until one is in.
    fn need(&mut self, shared: &SharedState, now: Instant) {
        self.wanted = true;
        lock(shared).refreshing_since.get_or_insert(now);
    }

    /// Handles one report: `true` if it completed a dump, now served.
    fn handle(&mut self, report: &[u8], shared: &SharedState, now: Instant) -> bool {
        match classify(report) {
            Incoming::DumpChunk(chunk) => return self.chunk(chunk, shared, now),
            Incoming::Change(change) => self.change(change, shared, now),
            Incoming::Ack | Incoming::Unknown => {}
        }
        false
    }

    fn chunk(&mut self, chunk: &[u8], shared: &SharedState, now: Instant) -> bool {
        match self.assembler.push(chunk) {
            Ok(Some(mut tree)) => {
                let mut applied = 0;
                let mut fits = true;
                for change in self.pending.drain(..) {
                    // Once one does not fit, the shape is unsure: stop.
                    if fits && apply(&mut tree, change) {
                        applied += 1;
                    } else {
                        fits = false;
                    }
                }
                self.progress = None;
                let mut state = lock(shared);
                state.tree = Some(tree);
                state.refreshing_since = None;
                state.starting_since = None;
                state.notifications = applied;
                drop(state);
                // Changes lost (queue full) are not in it either.
                if !fits || self.wanted {
                    self.need(shared, now);
                }
                true
            }
            // A dump arriving, asked for or not (S13): the tree it replaces
            // is out of date.
            Ok(None) => {
                self.progress = Some(now);
                lock(shared).refreshing_since.get_or_insert(now);
                false
            }
            // A chunk that belongs to no dump: our view of the stream is off.
            // The board is still sending (S14): asked again once it is
            // quiet.
            Err(_) => {
                self.assembler = DumpAssembler::default();
                self.progress = Some(now);
                self.need(shared, now);
                false
            }
        }
    }

    fn change(&mut self, change: Change, shared: &SharedState, now: Instant) {
        let mut state = lock(shared);
        let sure = state.refreshing_since.is_none() && self.assembler.missing().is_none();
        match state.tree.as_mut() {
            Some(tree) if sure => {
                if apply(tree, change) {
                    state.notifications += 1;
                } else {
                    drop(state);
                    self.need(shared, now);
                }
            }
            // The tree being replaced is out of date: keep the change for
            // the new one.
            _ => {
                drop(state);
                if self.pending.len() >= MAX_PENDING {
                    // Lost changes: the dump being read will not be enough.
                    self.pending.clear();
                    self.need(shared, now);
                } else {
                    self.pending.push(change);
                }
            }
        }
    }
}

/// Applies a change; `false` if the copy is out of date and needs a new dump
/// (changes to the tree's shape are not applied, they always need one).
fn apply(tree: &mut Node, change: Change) -> bool {
    match change {
        Change::PropertyChanged { path, name, value } => {
            apply_property(tree, &path, &name, value).is_ok()
        }
        Change::FullSync(new_tree) => {
            *tree = new_tree;
            true
        }
        Change::Structural { .. } => false,
    }
}

/// Answers clients, one request per connection, each on its own thread (up
/// to [`MAX_CLIENTS`] at once), so a slow client cannot block the others.
fn serve(listener: &UnixListener, shared: &SharedState) {
    let active = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            thread::sleep(ACCEPT_BACKOFF);
            continue;
        };
        if active.fetch_add(1, Ordering::SeqCst) >= MAX_CLIENTS {
            active.fetch_sub(1, Ordering::SeqCst);
            turn_away(stream);
            continue;
        }
        let shared = Arc::clone(shared);
        let slot = Slot(Arc::clone(&active));
        thread::spawn(move || {
            // Released even if answering panics.
            let _slot = slot;
            // A misbehaving client only affects its own connection.
            let _ = answer(stream, &shared);
        });
    }
}

/// Tells a client it is turned away rather than hanging up on it, so it
/// knows to ask again; a fresh socket takes one short line without blocking.
fn turn_away(mut stream: UnixStream) {
    let _ = stream
        .set_nonblocking(true)
        .and_then(|()| writeln!(stream, "{BUSY_ANSWER}"));
}

/// One client being served: frees its place when dropped.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn answer(stream: UnixStream, shared: &SharedState) -> io::Result<()> {
    stream.set_read_timeout(Some(CLIENT_TIMEOUT))?;
    stream.set_write_timeout(Some(CLIENT_TIMEOUT))?;
    let mut request = String::new();
    if BufReader::new((&stream).take(MAX_REQUEST)).read_line(&mut request)? == 0 {
        // Nothing asked: a client that gave up before it was let in.
        return Ok(());
    }
    let mut stream = stream;
    match request.trim() {
        // A6: never subscribes.
        "state" => {}
        // A3, A7: the answer tells whether it was taken (`connected`).
        "follow" => {
            follow(shared, Instant::now());
        }
        line => {
            let Some(write) = WriteRequest::parse(line) else {
                return writeln!(stream, "{{\"error\":\"unknown request\"}}");
            };
            let outcome = match admit(shared, write) {
                Ok((before, outcome)) => await_outcome(before, &outcome),
                Err(outcome) => outcome,
            };
            let answer = WriteDto {
                version: PROTOCOL_VERSION,
                outcome,
            };
            let json = serde_json::to_string(&answer).map_err(io::Error::other)?;
            return writeln!(stream, "{json}");
        }
    }
    // Built under the lock, so every field is of the same moment: it reads
    // a few nodes, cheaper than copying the tree out. The lock is released
    // before the answer is serialized and written.
    let answer = StateDto::new(&lock(shared), Instant::now());
    let json = serde_json::to_string(&answer).map_err(io::Error::other)?;
    writeln!(stream, "{json}")
}

/// Accepts only the protocol version this build speaks.
fn check_version(version: u32) -> Result<(), DaemonError> {
    match version.cmp(&PROTOCOL_VERSION) {
        std::cmp::Ordering::Less => Err(DaemonError::ServiceOlder),
        std::cmp::Ordering::Equal => Ok(()),
        std::cmp::Ordering::Greater => Err(DaemonError::ServiceNewer),
    }
}

/// Asks the running service for the board state (`state`), or to follow the
/// board first (`follow`: the answer says `connected = false` if refused).
///
/// # Errors
///
/// Returns [`DaemonError::NotRunning`] if no service answers,
/// [`DaemonError::Busy`] or [`DaemonError::NoAnswer`] if it cannot answer
/// now (within [`QUERY_TIMEOUT`]), [`DaemonError::BadAnswer`] if the answer
/// cannot be read, and [`DaemonError::ServiceOlder`] or
/// [`DaemonError::ServiceNewer`] if it speaks another protocol version.
pub(crate) fn query(request: Request) -> Result<StateDto, DaemonError> {
    let path = socket_path()?;
    let deadline = Instant::now() + QUERY_TIMEOUT;
    let mut stream = connect(&path)?;
    let line =
        exchange(&mut stream, request.line(), deadline).map_err(|err| answer_err(&path, err))?;
    parse_answer(&line)
}

/// Asks the running service to write one setting, or to show what it would
/// write (`dry_run`); waits for the outcome, the state read back included
/// ([`WRITE_TIMEOUT`]).
///
/// # Errors
///
/// As [`query`].
pub(crate) fn write(request: &WriteRequest) -> Result<WriteOutcome, DaemonError> {
    let path = socket_path()?;
    let deadline = Instant::now() + WRITE_TIMEOUT;
    let mut stream = connect(&path)?;
    let line =
        exchange(&mut stream, &request.line(), deadline).map_err(|err| answer_err(&path, err))?;
    parse_versioned::<WriteDto>(&line).map(|answer| answer.outcome)
}

/// What a client asks the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Request {
    /// The board state; never subscribes (A6).
    State,
    /// Follow the board (subscribe), then the state (A3).
    Follow,
}

impl Request {
    const fn line(self) -> &'static str {
        match self {
            Self::State => "state",
            Self::Follow => "follow",
        }
    }
}

/// Sends the request and reads the answer line, all by `deadline`.
fn exchange(stream: &mut UnixStream, request: &str, deadline: Instant) -> io::Result<String> {
    stream.set_write_timeout(Some(time_left(deadline)?))?;
    // A busy service answers and hangs up without reading: the request may
    // then fail to go out, but its answer is there to read.
    if let Err(err) = writeln!(stream, "{request}")
        && !matches!(
            err.kind(),
            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
        )
    {
        return Err(err);
    }
    read_answer(stream, deadline)
}

/// Time left before `deadline`; none is a timeout.
fn time_left(deadline: Instant) -> io::Result<Duration> {
    Some(deadline.saturating_duration_since(Instant::now()))
        .filter(|left| !left.is_zero())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

/// Connects without waiting: a service that no longer accepts (frozen, its
/// backlog full) would make a blocking `connect` wait without limit.
fn connect(path: &Path) -> Result<UnixStream, DaemonError> {
    match connect_now(path) {
        Ok(stream) => Ok(stream),
        // No socket, or nobody listening on it.
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Err(DaemonError::NotRunning)
        }
        // Someone listens but does not take connections now.
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => Err(DaemonError::NoAnswer),
        Err(err) => Err(io_err(path)(err)),
    }
}

/// A Unix socket `connect` that fails with `WouldBlock` rather than waits
/// when the listener's backlog is full; the stream is blocking again after.
fn connect_now(path: &Path) -> io::Result<UnixStream> {
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    socket.connect(&socket2::SockAddr::unix(path)?)?;
    socket.set_nonblocking(false)?;
    Ok(UnixStream::from(std::os::fd::OwnedFd::from(socket)))
}

/// A failed exchange: a timeout means the service could not answer now
/// (it says so itself when busy); anything else is a broken answer or
/// reported as is.
fn answer_err(path: &Path, err: io::Error) -> DaemonError {
    match err.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => DaemonError::NoAnswer,
        io::ErrorKind::ConnectionReset
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::UnexpectedEof => DaemonError::Dropped,
        io::ErrorKind::InvalidData => DaemonError::BadAnswer(err.to_string()),
        _ => io_err(path)(err),
    }
}

/// Reads one answer line, all of it by `deadline` (a per-read timeout
/// alone lets a service that trickles bytes take forever).
fn read_answer(stream: &mut UnixStream, deadline: Instant) -> io::Result<String> {
    let mut answer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let mut complete = false;
    while !complete {
        stream.set_read_timeout(Some(time_left(deadline)?))?;
        match stream.read(&mut chunk) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => {
                let new = chunk.get(..read).unwrap_or_default();
                // One line: whatever follows it is not part of the answer.
                let line = new
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .map_or(new, |end| new.get(..=end).unwrap_or(new));
                complete = line.ends_with(b"\n");
                answer.extend_from_slice(line);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
        if answer.len() > MAX_ANSWER {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "answer too long",
            ));
        }
    }
    String::from_utf8(answer).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "not UTF-8"))
}

/// Reads a state answer.
fn parse_answer(line: &str) -> Result<StateDto, DaemonError> {
    parse_versioned(line)
}

/// Reads the version alone first: another version may have another shape.
fn parse_versioned<T: serde::de::DeserializeOwned>(line: &str) -> Result<T, DaemonError> {
    #[derive(Deserialize)]
    struct Versioned {
        version: u32,
    }
    #[derive(Deserialize)]
    struct Refused {
        error: String,
    }
    let bad = |err: serde_json::Error| DaemonError::BadAnswer(err.to_string());
    match serde_json::from_str::<Versioned>(line) {
        Ok(Versioned { version }) => {
            check_version(version)?;
            serde_json::from_str(line).map_err(bad)
        }
        // No version: a refusal, which has no state to give.
        Err(err) => match serde_json::from_str::<Refused>(line) {
            Ok(Refused { error }) if error == "busy" => Err(DaemonError::Busy),
            Ok(Refused { error }) => Err(DaemonError::BadAnswer(error)),
            Err(_) => Err(bad(err)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BUSY_ANSWER, CHUNK_SILENCE, DaemonError, MAX_PENDING, PROTOCOL_VERSION, QUERY_TIMEOUT,
        RESYNC_EVERY, Request, STALE_FOR, Shared, SharedState, StateDto, Tracker, VERIFY_WITHIN,
        Value, WriteDto, WriteOutcome, WriteRequest, Writes, admit, answer, answer_err, apply,
        await_outcome, bind, board_absent, check_version, connect, exchange, follow, lock, look,
        parse_answer, parse_versioned, read_answer, session_ended, session_started,
        take_subscription, turn_away,
    };
    use rcp2_proto::{Change, Node, Var};
    use rcp2_proto::{Message, WriteValue};
    use std::io::Write as _;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::time::{Duration, Instant};

    #[test]
    fn shape_changes_always_need_a_new_dump() {
        let mut tree = Node::default();
        let change = Change::Structural {
            kind: 3,
            path: vec![],
        };
        assert!(!apply(&mut tree, change));
    }

    #[test]
    fn a_change_outside_the_tree_marks_the_copy_out_of_date() {
        let mut tree = Node::default();
        let change = Change::PropertyChanged {
            path: vec![3],
            name: "x".to_owned(),
            value: Var::Int(1),
        };
        assert!(!apply(&mut tree, change));
    }

    /// N2: a moved fader is served without a new dump.
    #[test]
    fn a_moved_fader_is_served_at_once() {
        let node = |name: &str, property: &str, value: Var| Node {
            name: name.to_owned(),
            properties: vec![(property.to_owned(), value)],
            children: vec![],
        };
        let mut tree = Node::default();
        tree.children
            .push(node("CHANNEL", "channelInputSource", Var::Int(0)));
        for _ in 0..13 {
            let level = Var::String("0|0".to_owned());
            tree.children.push(node("MIX", "mixLevelWithAnchor", level));
        }
        let change = Change::PropertyChanged {
            path: vec![1],
            name: "mixLevelWithAnchor".to_owned(),
            value: Var::String("0.2|0.456693".to_owned()),
        };
        assert!(apply(&mut tree, change));
        let shared = Shared {
            connected: true,
            tree: Some(tree),
            ..Shared::default()
        };
        let state = StateDto::new(&shared, Instant::now());
        assert_eq!(state.channels[0].level, Some(58));
    }

    #[test]
    fn a_session_without_a_tree_is_connected_but_unknown() {
        let state = StateDto::new(
            &Shared {
                connected: true,
                ..Shared::default()
            },
            Instant::now(),
        );
        assert!(state.connected);
        assert!(!state.refreshing);
        assert!(!state.state_known);
        assert!(state.channels.is_empty());
        let json = serde_json::to_string(&state).unwrap();
        assert_eq!(serde_json::from_str::<StateDto>(&json).unwrap(), state);
    }

    #[test]
    fn another_protocol_version_says_which_side_is_behind() {
        assert!(check_version(PROTOCOL_VERSION).is_ok());
        assert!(matches!(
            check_version(PROTOCOL_VERSION - 1),
            Err(DaemonError::ServiceOlder)
        ));
        assert!(matches!(
            check_version(PROTOCOL_VERSION + 1),
            Err(DaemonError::ServiceNewer)
        ));
    }

    #[test]
    fn a_newer_answer_of_another_shape_still_says_newer() {
        let line = format!(
            "{{\"version\":{},\"channels\":\"renamed\"}}",
            PROTOCOL_VERSION + 1
        );
        assert!(matches!(
            parse_answer(&line),
            Err(DaemonError::ServiceNewer)
        ));
        assert!(matches!(
            parse_answer("not json"),
            Err(DaemonError::BadAnswer(_))
        ));
    }

    #[test]
    fn the_previous_state_is_served_while_a_new_dump_is_read() {
        let asked = Instant::now();
        let shared = Shared {
            connected: true,
            subscribed: true,
            follow_wanted: false,
            tree: Some(Node::default()),
            refreshing_since: Some(asked),
            starting_since: None,
            notifications: 0,
            queued: None,
            writing: false,
        };
        let soon = StateDto::new(&shared, asked + Duration::from_secs(1));
        assert!(soon.state_known);
        assert!(soon.refreshing);
        // A dump that never comes: the old state is no longer served.
        let late = StateDto::new(&shared, asked + STALE_FOR);
        assert!(!late.state_known);
        assert!(!late.refreshing);
        let done = StateDto::new(
            &Shared {
                refreshing_since: None,
                ..shared
            },
            asked + STALE_FOR,
        );
        assert!(done.state_known);
        assert!(!done.refreshing);
    }

    #[test]
    fn a_turned_away_client_is_told_to_ask_again() {
        assert!(matches!(parse_answer(BUSY_ANSWER), Err(DaemonError::Busy)));
        // A state answer with an `error` field is still read by its version.
        let newer = format!(
            "{{\"version\":{},\"error\":\"busy\"}}",
            PROTOCOL_VERSION + 1
        );
        assert!(matches!(
            parse_answer(&newer),
            Err(DaemonError::ServiceNewer)
        ));
        assert!(matches!(
            parse_answer("{\"error\":\"unknown request\"}"),
            Err(DaemonError::BadAnswer(_))
        ));
    }

    /// Reads from one end of a socket pair, the other end fed by `feed`.
    fn read_from(feed: impl FnOnce(UnixStream), within: Duration) -> Result<String, DaemonError> {
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        feed(theirs);
        read_answer(&mut ours, Instant::now() + within)
            .map_err(|err| answer_err(Path::new("test.sock"), err))
    }

    #[test]
    fn the_whole_answer_must_come_in_time() {
        let started = Instant::now();
        // Part of a line, then nothing: the deadline ends the wait.
        let kept_open = std::sync::Mutex::new(None);
        let slow = read_from(
            |mut theirs| {
                theirs.write_all(b"{\"version\"").unwrap();
                *kept_open.lock().unwrap() = Some(theirs);
            },
            Duration::from_millis(200),
        );
        assert!(matches!(slow, Err(DaemonError::NoAnswer)), "{slow:?}");
        assert!(started.elapsed() < Duration::from_secs(1));
        // Hung up without a word (a busy service says so): most often a
        // service restarting.
        let dropped = read_from(drop, Duration::from_secs(1));
        assert!(matches!(dropped, Err(DaemonError::Dropped)), "{dropped:?}");
        let garbled = read_from(
            |mut theirs| theirs.write_all(b"\xff\n").unwrap(),
            Duration::from_secs(1),
        );
        assert!(
            matches!(garbled, Err(DaemonError::BadAnswer(_))),
            "{garbled:?}"
        );
        let whole = read_from(
            |mut theirs| theirs.write_all(b"{}\nmore\n").unwrap(),
            Duration::from_secs(1),
        );
        assert_eq!(whole.unwrap(), "{}\n");
    }

    #[test]
    fn a_turned_away_client_reads_busy_even_if_its_request_fails() {
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        // The service answers busy and hangs up before the request is sent.
        turn_away(theirs);
        let answer = exchange(
            &mut ours,
            Request::State.line(),
            Instant::now() + Duration::from_secs(1),
        )
        .map_err(|err| answer_err(Path::new("test.sock"), err))
        .and_then(|line| parse_answer(&line));
        assert!(matches!(answer, Err(DaemonError::Busy)), "{answer:?}");
    }

    /// A directory of its own for a test, removed even if the test fails.
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("rcp2ctl-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn connecting_never_waits_for_a_service_that_does_not_accept() {
        let scratch = Scratch::new("connect");
        let path = scratch.0.join("board.sock");
        assert!(matches!(connect(&path), Err(DaemonError::NotRunning)));
        // A frozen service: it listens but never accepts, so its backlog
        // (one connection here) fills; then an attempt fails at once.
        let listener =
            socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).unwrap();
        listener
            .bind(&socket2::SockAddr::unix(&path).unwrap())
            .unwrap();
        listener.listen(1).unwrap();
        let started = Instant::now();
        let mut held = Vec::new();
        let full = loop {
            match connect(&path) {
                Ok(stream) => held.push(stream),
                Err(err) => break err,
            }
            assert!(held.len() < 16, "the backlog never filled");
        };
        assert!(matches!(full, DaemonError::NoAnswer), "{full:?}");
        // A blocking connect would wait without limit: any bound shows it
        // did not, and a loose one keeps a loaded test machine from failing.
        assert!(started.elapsed() < QUERY_TIMEOUT);
        // Left behind by a killed service: nobody listens on it.
        drop(listener);
        assert!(matches!(connect(&path), Err(DaemonError::NotRunning)));
    }

    // Table S of `05-Etats-et-flux`: the service's rules, with the time given.

    fn secs(value: f64) -> Duration {
        Duration::from_secs_f64(value)
    }

    fn just_before(limit: Duration) -> Duration {
        limit.saturating_sub(secs(0.1))
    }

    /// A tree whose dump takes several reports, with one channel-like child.
    fn board_tree() -> Node {
        Node {
            name: "ROOT".to_owned(),
            properties: vec![("blob".to_owned(), Var::String("x".repeat(600)))],
            children: vec![Node {
                name: "CHANNEL".to_owned(),
                properties: vec![("level".to_owned(), Var::Int(1))],
                children: vec![],
            }],
        }
    }

    /// The reports of a dump, as the board sends them.
    fn dump_reports(root: &Node) -> Vec<Vec<u8>> {
        let mut message = vec![2];
        message.extend(rcp2_proto::encode_tree(root));
        let mut stream = u32::try_from(message.len()).unwrap().to_le_bytes().to_vec();
        stream.extend(message);
        stream
            .chunks(255)
            .map(|chunk| {
                let mut report = vec![rcp2_proto::PROPERTY_IN_REPORT_ID];
                report.extend_from_slice(chunk);
                report.resize(256, 0);
                report
            })
            .collect()
    }

    fn level(value: i32) -> Change {
        Change::PropertyChanged {
            path: vec![0],
            name: "level".to_owned(),
            value: Var::Int(value),
        }
    }

    fn served_level(shared: &SharedState) -> Option<Var> {
        let state = lock(shared);
        let tree = state.tree.as_ref()?;
        tree.children
            .first()?
            .properties
            .iter()
            .find(|(name, _)| name == "level")
            .map(|(_, value)| value.clone())
    }

    fn refreshing(shared: &SharedState, now: Instant) -> bool {
        StateDto::new(&lock(shared), now).refreshing
    }

    /// A session whose first dump was asked for at `t0` and is fully in at
    /// `t0` + 1 s.
    fn synced(t0: Instant) -> (Tracker, SharedState) {
        let shared = SharedState::new(std::sync::Mutex::new(Shared {
            connected: true,
            starting_since: Some(t0),
            ..Shared::default()
        }));
        let mut sync = Tracker::default();
        sync.start_request(&shared, t0);
        for report in dump_reports(&board_tree()) {
            sync.handle(&report, &shared, t0 + secs(1.0));
        }
        (sync, shared)
    }

    #[test]
    fn s2_s3_the_first_dump_ends_starting_and_is_served() {
        let t0 = Instant::now();
        let shared = SharedState::new(std::sync::Mutex::new(Shared {
            connected: true,
            starting_since: Some(t0),
            ..Shared::default()
        }));
        let mut sync = Tracker::default();
        sync.start_request(&shared, t0);
        let reading = StateDto::new(&lock(&shared), t0);
        assert!(reading.starting && !reading.state_known);
        for report in dump_reports(&board_tree()) {
            sync.handle(&report, &shared, t0 + secs(0.5));
        }
        let read = StateDto::new(&lock(&shared), t0 + secs(0.5));
        assert!(read.state_known && !read.refreshing && !read.starting);
        assert!(!sync.due(t0 + secs(30.0)));
    }

    #[test]
    fn s4_a_change_that_fits_is_applied() {
        let t0 = Instant::now();
        let (mut sync, shared) = synced(t0);
        sync.change(level(7), &shared, t0 + secs(2.0));
        assert_eq!(served_level(&shared), Some(Var::Int(7)));
        assert!(!refreshing(&shared, t0 + secs(2.0)));
        assert!(!sync.due(t0 + secs(30.0)));
    }

    #[test]
    fn s5_a_change_that_does_not_fit_makes_the_shape_unsure() {
        let t0 = Instant::now();
        let unfit = [
            Change::Structural {
                kind: 3,
                path: vec![],
            },
            Change::PropertyChanged {
                path: vec![5],
                name: "level".to_owned(),
                value: Var::Int(3),
            },
        ];
        for change in unfit {
            let (mut sync, shared) = synced(t0);
            sync.change(change, &shared, t0 + secs(6.0));
            assert!(refreshing(&shared, t0 + secs(6.0)));
            // Nothing more is applied to a tree of unsure shape.
            sync.change(level(9), &shared, t0 + secs(6.0));
            assert_eq!(served_level(&shared), Some(Var::Int(1)));
            assert!(sync.due(t0 + secs(6.0)));
        }
        // A chunk that belongs to no dump: asked again once the board is
        // quiet (S14).
        let (mut sync, shared) = synced(t0);
        sync.handle(&stray(), &shared, t0 + secs(6.0));
        assert!(refreshing(&shared, t0 + secs(6.0)));
        assert!(sync.due(t0 + secs(6.0) + CHUNK_SILENCE));
    }

    /// A chunk that belongs to no dump.
    fn stray() -> Vec<u8> {
        let mut report = vec![rcp2_proto::PROPERTY_IN_REPORT_ID];
        report.extend([0xFF; 255]);
        report
    }

    #[test]
    fn s6_a_request_held_by_the_rate_limit_is_kept() {
        let t0 = Instant::now();
        let (mut sync, shared) = synced(t0);
        let unfit = Change::Structural {
            kind: 3,
            path: vec![],
        };
        sync.change(unfit, &shared, t0 + secs(2.0));
        assert!(!sync.due(t0 + secs(2.0)));
        assert!(!sync.due(t0 + just_before(RESYNC_EVERY)));
        // Not forgotten: asked for once the limit allows.
        assert!(sync.due(t0 + RESYNC_EVERY));
    }

    #[test]
    fn s7_never_asked_again_while_chunks_arrive() {
        let t0 = Instant::now();
        let shared = SharedState::default();
        let mut sync = Tracker::default();
        sync.start_request(&shared, t0);
        let reports = dump_reports(&board_tree());
        assert!(reports.len() >= 3);
        // Slow but steady: each chunk well within the silence limit, the
        // whole dump past the rate limit.
        let step = CHUNK_SILENCE.mul_f64(0.9);
        let mut now = t0;
        for (position, report) in reports.iter().enumerate() {
            now += step;
            if position == 1 {
                // Changes lost mid-transfer: another dump is needed, but
                // only once this one is in.
                for value in 0..=i32::try_from(MAX_PENDING).unwrap() {
                    sync.change(level(value), &shared, now);
                }
            }
            assert!(!sync.due(now), "asked again mid-transfer");
            sync.handle(report, &shared, now);
        }
        assert!(now > t0 + RESYNC_EVERY);
        assert!(StateDto::new(&lock(&shared), now).state_known);
        assert!(sync.due(now));
    }

    #[test]
    fn s8_a_silent_dump_is_asked_again() {
        let t0 = Instant::now();
        let shared = SharedState::default();
        let mut sync = Tracker::default();
        sync.start_request(&shared, t0);
        // Nothing at all: asked again, within the rate limit.
        assert!(!sync.due(t0 + just_before(CHUNK_SILENCE)));
        assert!(!sync.due(t0 + just_before(RESYNC_EVERY)));
        assert!(sync.due(t0 + RESYNC_EVERY));
        // Chunks that stop.
        let reports = dump_reports(&board_tree());
        let first = reports.first().unwrap();
        let last_chunk = t0 + secs(4.5);
        sync.handle(first, &shared, last_chunk);
        assert!(!sync.due(last_chunk + just_before(CHUNK_SILENCE)));
        assert!(sync.due(last_chunk + CHUNK_SILENCE));
    }

    #[test]
    fn s9_changes_during_a_dump_go_to_the_new_tree() {
        let t0 = Instant::now();
        let (mut sync, shared) = synced(t0);
        sync.start_request(&shared, t0 + secs(10.0));
        sync.change(level(4), &shared, t0 + secs(10.0));
        // Not applied to the tree being replaced.
        assert_eq!(served_level(&shared), Some(Var::Int(1)));
        for report in dump_reports(&board_tree()) {
            sync.handle(&report, &shared, t0 + secs(11.0));
        }
        assert_eq!(served_level(&shared), Some(Var::Int(4)));
        assert!(!refreshing(&shared, t0 + secs(11.0)));
        // One that does not fit the new tree: S5 on it.
        sync.start_request(&shared, t0 + secs(20.0));
        let unfit = Change::Structural {
            kind: 4,
            path: vec![],
        };
        sync.change(unfit, &shared, t0 + secs(20.0));
        sync.change(level(8), &shared, t0 + secs(20.0));
        for report in dump_reports(&board_tree()) {
            sync.handle(&report, &shared, t0 + secs(21.0));
        }
        assert!(refreshing(&shared, t0 + secs(21.0)));
        // Past the one that did not fit, the shape is unsure: none applied.
        assert_eq!(served_level(&shared), Some(Var::Int(1)));
        assert!(sync.due(t0 + secs(25.0)));
    }

    #[test]
    fn s5_s9_changes_lost_while_a_dump_arrives_need_another() {
        let t0 = Instant::now();
        let (mut sync, shared) = synced(t0);
        sync.start_request(&shared, t0 + secs(10.0));
        for value in 0..=i32::try_from(MAX_PENDING).unwrap() {
            sync.change(level(value), &shared, t0 + secs(10.0));
        }
        for report in dump_reports(&board_tree()) {
            sync.handle(&report, &shared, t0 + secs(11.0));
        }
        assert!(refreshing(&shared, t0 + secs(11.0)));
        assert!(sync.due(t0 + secs(15.0)));
    }

    #[test]
    fn s1_starting_is_over_once_the_board_is_not_found() {
        let t0 = Instant::now();
        let shared = SharedState::new(std::sync::Mutex::new(Shared {
            starting_since: Some(t0),
            ..Shared::default()
        }));
        board_absent(&shared);
        let state = StateDto::new(&lock(&shared), t0);
        assert!(!state.connected && !state.starting);
    }

    #[test]
    fn s11_an_ended_session_serves_a_blank_state() {
        let t0 = Instant::now();
        let (_sync, shared) = synced(t0);
        lock(&shared).starting_since = Some(t0);
        session_ended(&shared);
        let state = StateDto::new(&lock(&shared), t0 + secs(1.0));
        assert!(!state.connected && !state.starting && !state.state_known);
    }

    #[test]
    fn s13_a_dump_not_asked_for_is_read_as_one_asked_for() {
        let t0 = Instant::now();
        let (mut sync, shared) = synced(t0);
        let reports = dump_reports(&board_tree());
        let first = t0 + secs(10.0);
        sync.handle(reports.first().unwrap(), &shared, first);
        assert!(refreshing(&shared, first));
        // S8: it stops, it is asked for.
        assert!(!sync.due(first + just_before(CHUNK_SILENCE)));
        assert!(sync.due(first + CHUNK_SILENCE));
        // S7: changes lost while it arrives; asked again only once it is in.
        let (mut sync, shared) = synced(t0);
        let step = CHUNK_SILENCE.mul_f64(0.9);
        let mut now = first;
        for (position, report) in reports.iter().enumerate() {
            if position == 1 {
                for value in 0..=i32::try_from(MAX_PENDING).unwrap() {
                    sync.change(level(value), &shared, now);
                }
            }
            sync.handle(report, &shared, now);
            now += step;
            if position + 1 < reports.len() {
                assert!(!sync.due(now), "asked again mid-transfer");
            }
        }
        assert!(sync.due(now));
    }

    #[test]
    fn s14_stray_chunks_mean_the_board_is_still_sending() {
        let t0 = Instant::now();
        let (mut sync, shared) = synced(t0);
        let first = t0 + secs(10.0);
        let step = CHUNK_SILENCE.mul_f64(0.9);
        let mut now = first;
        for _ in 0..3 {
            sync.handle(&stray(), &shared, now);
            assert!(refreshing(&shared, now));
            assert!(!sync.due(now + just_before(CHUNK_SILENCE)));
            now += step;
        }
        now -= step;
        assert!(sync.due(now + CHUNK_SILENCE));
    }

    #[test]
    fn s10_s11_starting_and_refreshing_are_bounded() {
        let t0 = Instant::now();
        let shared = Shared {
            starting_since: Some(t0),
            ..Shared::default()
        };
        assert!(StateDto::new(&shared, t0 + secs(1.0)).starting);
        assert!(!StateDto::new(&shared, t0 + STALE_FOR).starting);
        // A session ended: the service starts again from a blank state.
        let ended = StateDto::new(&Shared::default(), t0);
        assert!(!ended.connected && !ended.starting && !ended.state_known);
    }

    // Table A of `05-Etats-et-flux`: when the service subscribes.

    fn served(shared: &SharedState, now: Instant) -> StateDto {
        StateDto::new(&lock(shared), now)
    }

    /// A service that has just found the board.
    fn found(t0: Instant) -> SharedState {
        let shared = SharedState::new(std::sync::Mutex::new(Shared {
            starting_since: Some(t0),
            ..Shared::default()
        }));
        session_started(&shared);
        shared
    }

    /// Sends `request` to [`answer`] as a client would; the state served.
    fn ask(shared: &SharedState, request: &str) -> StateDto {
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        writeln!(ours, "{request}").unwrap();
        answer(theirs, shared).unwrap();
        let line = read_answer(&mut ours, Instant::now() + Duration::from_secs(1)).unwrap();
        parse_answer(&line).unwrap()
    }

    #[test]
    fn a1_a_found_board_is_read_not_subscribed() {
        let t0 = Instant::now();
        let shared = found(t0);
        let state = served(&shared, t0);
        assert!(state.connected && !state.subscribed);
        // Nothing to wait for: the first look is over.
        assert!(!state.starting && !state.state_known);
        // Quiet, not asked: never subscribed.
        assert!(!take_subscription(&shared, false, t0 + secs(60.0)));
    }

    #[test]
    fn a2_a_board_that_sends_unasked_was_subscribed_earlier() {
        let t0 = Instant::now();
        let shared = found(t0);
        assert!(take_subscription(&shared, true, t0 + secs(1.0)));
        let state = served(&shared, t0 + secs(1.0));
        assert!(state.subscribed && state.starting);
    }

    #[test]
    fn a3_asked_to_follow_it_subscribes_once() {
        let t0 = Instant::now();
        let shared = found(t0);
        // Said at once: the client does not guess.
        let state = ask(&shared, "follow");
        assert!(state.connected && state.subscribed && state.starting);
        assert!(take_subscription(&shared, false, t0 + secs(1.0)));
        // A4: done once; reports or a second request do not subscribe again.
        assert!(!take_subscription(&shared, true, t0 + secs(2.0)));
        assert!(ask(&shared, "follow").subscribed);
        assert!(!take_subscription(&shared, false, t0 + secs(3.0)));
    }

    #[test]
    fn a5_an_unplugged_board_is_no_longer_subscribed() {
        let t0 = Instant::now();
        let shared = found(t0);
        assert!(follow(&shared, t0));
        assert!(take_subscription(&shared, false, t0));
        session_ended(&shared);
        assert!(!served(&shared, t0).subscribed);
        // Plugged in again: read, not subscribed.
        session_started(&shared);
        assert!(!served(&shared, t0).subscribed);
        assert!(!take_subscription(&shared, false, t0 + secs(1.0)));
        // A wish to follow not yet acted on goes with the session too.
        assert!(follow(&shared, t0 + secs(2.0)));
        session_ended(&shared);
        session_started(&shared);
        assert!(!take_subscription(&shared, false, t0 + secs(3.0)));
    }

    #[test]
    fn a6_asking_for_the_state_never_subscribes() {
        let t0 = Instant::now();
        let shared = found(t0);
        let state = ask(&shared, "state");
        assert!(state.connected && !state.subscribed);
        assert!(!take_subscription(&shared, false, t0 + secs(1.0)));
    }

    #[test]
    fn a7_following_an_absent_board_is_refused_and_forgotten() {
        let t0 = Instant::now();
        let shared = SharedState::default();
        let state = ask(&shared, "follow");
        assert!(!state.connected && !state.subscribed);
        // Found later: not subscribed for that earlier request.
        session_started(&shared);
        assert!(!take_subscription(&shared, false, t0 + secs(1.0)));
        assert!(!served(&shared, t0).subscribed);
    }

    // Table W of `05-Etats-et-flux` § 7 bis: writing one setting.

    const MIC_1: usize = 1;

    fn mic_1(gain: f64) -> Node {
        Node {
            name: "CHANNEL".to_owned(),
            properties: vec![
                ("channelInputSource".to_owned(), Var::Int(0)),
                ("eqHighGain".to_owned(), Var::Double(gain)),
            ],
            children: vec![],
        }
    }

    fn board_with(gain: f64) -> Node {
        Node {
            name: "ROOT".to_owned(),
            properties: vec![],
            children: vec![Node::default(), mic_1(gain)],
        }
    }

    /// A followed board whose state is read: writes may go.
    fn writable() -> SharedState {
        SharedState::new(std::sync::Mutex::new(Shared {
            connected: true,
            subscribed: true,
            tree: Some(board_with(0.79)),
            ..Shared::default()
        }))
    }

    fn gain(raw: f64, dry_run: bool) -> WriteRequest {
        WriteRequest {
            dry_run,
            index: MIC_1,
            source: 0,
            property: "eqHighGain".to_owned(),
            value: WriteValue::Double(raw),
        }
    }

    fn refusal(
        outcome: Result<(Value, std::sync::mpsc::Receiver<WriteOutcome>), WriteOutcome>,
    ) -> String {
        match outcome {
            Err(WriteOutcome::Refused { reason }) => reason,
            Err(other) => panic!("not refused: {other:?}"),
            Ok(_) => panic!("not refused: queued"),
        }
    }

    /// Sends the queued write; the messages sent.
    fn send_queued(writes: &mut Writes, shared: &SharedState, now: Instant) -> Vec<Message> {
        let mut sent = Vec::new();
        let started = writes.start(shared, now, |message| {
            sent.push(message.clone());
            Ok(())
        });
        assert_eq!(started.unwrap(), !sent.is_empty());
        sent
    }

    #[test]
    fn w_requests_go_over_the_socket_as_one_line() {
        for request in [
            gain(0.779_999_971_389_770_5, false),
            gain(1.0, true),
            WriteRequest {
                value: WriteValue::Bool(false),
                property: "hpfOn".to_owned(),
                ..gain(0.0, false)
            },
        ] {
            assert_eq!(WriteRequest::parse(&request.line()), Some(request));
        }
        for junk in [
            "set 1 0 eqHighGain",
            "set x 0 eqHighGain 1",
            "set 1 0 a 1 2",
            "put 1 0 a 1",
        ] {
            assert_eq!(WriteRequest::parse(junk), None, "{junk}");
        }
    }

    #[test]
    fn w1_nothing_is_written_unless_the_board_is_followed_and_read() {
        let t0 = Instant::now();
        let cases: [(&str, Shared); 5] = [
            ("not connected", Shared::default()),
            (
                "not followed",
                Shared {
                    connected: true,
                    tree: Some(board_with(0.79)),
                    ..Shared::default()
                },
            ),
            (
                "being read",
                Shared {
                    connected: true,
                    subscribed: true,
                    ..Shared::default()
                },
            ),
            (
                "being read",
                Shared {
                    connected: true,
                    subscribed: true,
                    tree: Some(board_with(0.79)),
                    refreshing_since: Some(t0),
                    ..Shared::default()
                },
            ),
            (
                "being read",
                Shared {
                    connected: true,
                    subscribed: true,
                    tree: Some(board_with(0.79)),
                    starting_since: Some(t0),
                    ..Shared::default()
                },
            ),
        ];
        for (why, state) in cases {
            let shared = SharedState::new(std::sync::Mutex::new(state));
            for dry_run in [false, true] {
                let reason = refusal(admit(&shared, gain(0.78, dry_run)));
                assert!(reason.contains(why), "{reason}");
            }
            assert!(lock(&shared).queued.is_none() && !lock(&shared).writing);
        }
    }

    #[test]
    fn w2_w4_the_service_checks_the_write_against_its_state() {
        let shared = writable();
        let refused = [
            WriteRequest {
                source: 7,
                ..gain(0.78, false)
            },
            WriteRequest {
                index: 0,
                ..gain(0.78, false)
            },
            WriteRequest {
                property: "inputMicrophoneGain".to_owned(),
                ..gain(0.78, false)
            },
            gain(1.5, false),
            WriteRequest {
                value: WriteValue::Bool(true),
                ..gain(0.0, false)
            },
        ];
        for request in refused {
            refusal(admit(&shared, request));
        }
        assert!(lock(&shared).queued.is_none() && !lock(&shared).writing);
    }

    #[test]
    fn a_dry_run_shows_the_report_and_queues_nothing() {
        let shared = writable();
        match admit(&shared, gain(0.78, true)) {
            Err(WriteOutcome::Planned { before, reports }) => {
                assert_eq!(before, Value::Number(0.79));
                assert_eq!(reports.len(), 1);
                assert!(reports[0].starts_with("03 1b 00 00 00 01 01 01 01 01 65 71"));
            }
            other => panic!("{other:?}"),
        }
        assert!(lock(&shared).queued.is_none() && !lock(&shared).writing);
    }

    #[test]
    fn w6_one_message_then_a_dump_asked_for_after_it_tells_the_outcome() {
        let t0 = Instant::now();
        let shared = writable();
        let (before, outcome) = admit(&shared, gain(0.78, false)).unwrap();
        assert_eq!(before, Value::Number(0.79));
        let mut writes = Writes::default();
        let sent = send_queued(&mut writes, &shared, t0);
        assert_eq!(
            sent,
            vec![Message::SetProperty {
                path: vec![MIC_1],
                name: "eqHighGain".to_owned(),
                value: WriteValue::Double(0.78),
            }]
        );
        // A dump asked for before the write may not hold it: not read.
        writes.dump_in(&shared);
        assert!(outcome.try_recv().is_err());
        writes.asked();
        lock(&shared).tree = Some(board_with(0.780_001));
        writes.dump_in(&shared);
        assert_eq!(
            outcome.try_recv().unwrap(),
            WriteOutcome::Verified {
                before: Value::Number(0.79),
                after: Value::Number(0.780_001),
            }
        );
        assert!(!lock(&shared).writing);
        // The next write may go.
        assert!(admit(&shared, gain(0.79, false)).is_ok());
    }

    #[test]
    fn w6_a_value_the_board_did_not_take_is_said() {
        let t0 = Instant::now();
        let shared = writable();
        let (_, outcome) = admit(&shared, gain(0.78, false)).unwrap();
        let mut writes = Writes::default();
        send_queued(&mut writes, &shared, t0);
        writes.asked();
        writes.dump_in(&shared);
        assert_eq!(
            outcome.try_recv().unwrap(),
            WriteOutcome::NotTaken {
                before: Value::Number(0.79),
                after: Some(Value::Number(0.79)),
            }
        );
        assert!(!lock(&shared).writing);
    }

    #[test]
    fn w6_the_write_is_checked_again_when_it_is_sent() {
        let t0 = Instant::now();
        let shared = writable();
        let (_, outcome) = admit(&shared, gain(0.78, false)).unwrap();
        // The board's state changed shape in between.
        lock(&shared).refreshing_since = Some(t0);
        let mut writes = Writes::default();
        assert!(send_queued(&mut writes, &shared, t0).is_empty());
        assert!(matches!(
            outcome.try_recv().unwrap(),
            WriteOutcome::Refused { .. }
        ));
        assert!(!lock(&shared).writing);
    }

    #[test]
    fn w7_one_write_at_a_time() {
        let t0 = Instant::now();
        let shared = writable();
        let (_, outcome) = admit(&shared, gain(0.78, false)).unwrap();
        let reason = refusal(admit(&shared, gain(0.77, false)));
        assert!(reason.contains("another write"), "{reason}");
        // Still while it is checked.
        let mut writes = Writes::default();
        send_queued(&mut writes, &shared, t0);
        refusal(admit(&shared, gain(0.77, false)));
        // Should one be queued anyway, the session does not send it while
        // another is checked.
        lock(&shared).writing = false;
        let (_, second) = admit(&shared, gain(0.77, false)).unwrap();
        assert!(send_queued(&mut writes, &shared, t0).is_empty());
        assert!(second.try_recv().is_err() && outcome.try_recv().is_err());
    }

    #[test]
    fn w8_a_failed_write_ends_the_session_and_says_so() {
        let t0 = Instant::now();
        let shared = writable();
        let (_, outcome) = admit(&shared, gain(0.78, false)).unwrap();
        let mut writes = Writes::default();
        let failed = writes.start(&shared, t0, |_| Err(rcp2_hid::HidError::NotFound));
        assert!(failed.is_err());
        assert!(matches!(
            outcome.try_recv().unwrap(),
            WriteOutcome::Interrupted { before: Value::Number(raw), .. } if (raw - 0.79).abs() < 1e-9
        ));
        assert!(!lock(&shared).writing);
        // A write still queued when the session ends was never sent.
        let (before, outcome) = admit(&shared, gain(0.78, false)).unwrap();
        session_ended(&shared);
        assert!(matches!(
            await_outcome(before, &outcome),
            WriteOutcome::Interrupted { .. }
        ));
    }

    #[test]
    fn w9_sent_but_not_read_back_is_never_called_done() {
        let t0 = Instant::now();
        let shared = writable();
        let (_, outcome) = admit(&shared, gain(0.78, false)).unwrap();
        let mut writes = Writes::default();
        send_queued(&mut writes, &shared, t0);
        writes.expire(&shared, t0 + just_before(VERIFY_WITHIN));
        assert!(outcome.try_recv().is_err());
        writes.expire(&shared, t0 + VERIFY_WITHIN);
        assert!(matches!(
            outcome.try_recv().unwrap(),
            WriteOutcome::Unverified { .. }
        ));
        assert!(!lock(&shared).writing);
        // The session ends before the dump.
        let (_, outcome) = admit(&shared, gain(0.78, false)).unwrap();
        send_queued(&mut writes, &shared, t0);
        writes.session_ended(&shared);
        assert!(matches!(
            outcome.try_recv().unwrap(),
            WriteOutcome::Unverified { .. }
        ));
    }

    #[test]
    fn w6_the_session_reads_the_board_back_after_a_write() {
        let t0 = Instant::now();
        let shared = writable();
        let mut sync = Tracker::default();
        let mut writes = Writes::default();
        // The last dump was asked for just now: the next one waits.
        sync.start_request(&shared, t0);
        for report in dump_reports(&board_with(0.79)) {
            look(&mut sync, &mut writes, &shared, t0, Some(&report), |_| {
                Ok(())
            })
            .unwrap();
        }
        let (_, outcome) = admit(&shared, gain(0.78, false)).unwrap();
        let first = look(&mut sync, &mut writes, &shared, t0, None, |_| Ok(())).unwrap();
        assert_eq!(
            first,
            super::Look {
                wrote: true,
                ask_dump: false
            }
        );
        // The copy no longer matches the board: served as refreshing.
        assert!(refreshing(&shared, t0));
        let later = t0 + RESYNC_EVERY;
        let asked = look(&mut sync, &mut writes, &shared, later, None, |_| Ok(())).unwrap();
        assert!(asked.ask_dump && !asked.wrote);
        for report in dump_reports(&board_with(0.78)) {
            look(
                &mut sync,
                &mut writes,
                &shared,
                later,
                Some(&report),
                |_| panic!("nothing more to send"),
            )
            .unwrap();
        }
        assert!(matches!(
            outcome.try_recv().unwrap(),
            WriteOutcome::Verified { .. }
        ));
        assert!(!refreshing(&shared, later));
    }

    #[test]
    fn a_write_request_is_answered_over_the_socket() {
        let shared = writable();
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        writeln!(ours, "{}", gain(0.78, true).line()).unwrap();
        answer(theirs, &shared).unwrap();
        let line = read_answer(&mut ours, Instant::now() + Duration::from_secs(1)).unwrap();
        let answer: WriteDto = parse_versioned(&line).unwrap();
        assert!(matches!(answer.outcome, WriteOutcome::Planned { .. }));
    }

    #[test]
    fn s12_a_second_instance_refuses_to_start() {
        let scratch = Scratch::new("bind");
        let path = scratch.0.join("board.sock");
        let first = bind(&path).unwrap();
        assert!(matches!(bind(&path), Err(DaemonError::AlreadyRunning(_))));
        // The first one is untouched.
        assert!(connect(&path).is_ok());
        // Killed: its socket stays, its lock goes; the next one starts.
        drop(first);
        assert!(path.exists());
        let _again = bind(&path).unwrap();
        // An instance older than the lock: it holds none, but listens.
        let old = scratch.0.join("old").join("board.sock");
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        let _old_instance = std::os::unix::net::UnixListener::bind(&old).unwrap();
        assert!(matches!(bind(&old), Err(DaemonError::AlreadyRunning(_))));
        assert!(connect(&old).is_ok());
        // No directory to place it in: refused, nothing made at the root.
        assert!(matches!(
            bind(Path::new("/")),
            Err(DaemonError::Io { ref source, .. }) if source.kind() == std::io::ErrorKind::InvalidInput
        ));
        // A file that is not a socket is not ours to remove.
        let other = scratch.0.join("other").join("board.sock");
        std::fs::create_dir_all(other.parent().unwrap()).unwrap();
        std::fs::write(&other, "x").unwrap();
        assert!(matches!(bind(&other), Err(DaemonError::AlreadyRunning(_))));
    }
}
