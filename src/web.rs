//! The web GUI's server: one page, a PIN, and a WebSocket with live state.
//!
//! It runs on its own thread with a small tokio runtime of its own, reads
//! what the engine publishes and sends commands the way the screen does.
//! Nothing here can hold up a take: the engine never waits for this thread,
//! and a page that cannot keep up is dropped. See docs/webui/DESIGN.md.

mod wire;

use std::collections::VecDeque;
use std::future::{Future, IntoFuture};
use std::io;
use std::net::{SocketAddr, TcpListener};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path as UrlPath, State};
use axum::http::StatusCode;
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use tokio::sync::oneshot;
use tokio::time::MissedTickBehavior;

use crate::engine::Remote;
use crate::state::{Command, Level, Reply};
use wire::Out;

const PAGE: &str = include_str!("web/page.html");
const LOGIN: &str = include_str!("web/login.html");

pub const DEFAULT_ADDR: &str = "0.0.0.0:8080";
const COOKIE: &str = "wt";
/// Pages open at the same time. One more is turned away.
const MAX_CLIENTS: usize = 8;
/// Browsers that entered the PIN since the start; the oldest is forgotten.
const MAX_SESSIONS: usize = 64;
/// Meters go out this often, and state when it changed.
const PERIOD: Duration = Duration::from_millis(50);
/// State goes out at least this often.
const HEARTBEAT: Duration = Duration::from_secs(1);
/// A page that cannot take a message for this long is dropped.
const SEND_WITHIN: Duration = Duration::from_secs(5);
/// How long a command waits for the recorder's answer.
const ANSWER_WITHIN: Duration = Duration::from_secs(2);
const MAX_MESSAGE: usize = 4096;
const MAX_LOGIN_BODY: usize = 256;
const LONGEST_WAIT: u64 = 60;

/// For every answer. The page gets its own, with scripts allowed.
const POLICY: &str =
    "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";
/// The page is one file and loads nothing; `connect-src` stays last, the
/// WebSocket's address is added to it.
const PAGE_POLICY: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
     form-action 'self'; frame-ancestors 'none'; base-uri 'none'; connect-src 'self'";

/// The running server. Dropping it closes every page's connection.
pub struct Web {
    addr: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Web {
    /// Opens the port (an error shows here, not later) and starts serving.
    pub fn start(addr: SocketAddr, pin: String, remote: Remote) -> io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let app = Arc::new(App {
            remote,
            pin,
            epoch: Instant::now(),
            boot: hex(&random::<4>()?),
            sessions: Mutex::default(),
            pin_guard: Mutex::default(),
            clients: AtomicUsize::new(0),
        });
        let (stop, stopped) = oneshot::channel::<()>();
        let thread = std::thread::Builder::new().name("web".into()).spawn(move || {
            lower_priority();
            let failed = runtime.block_on(async {
                let listener = match tokio::net::TcpListener::from_std(listener) {
                    Ok(listener) => listener,
                    Err(e) => return Some(e.to_string()),
                };
                let service = router(app.clone()).into_make_service_with_connect_info::<SocketAddr>();
                tokio::select! {
                    served = axum::serve(listener, service).into_future() => {
                        Some(served.err().map_or("the server ended".into(), |e| e.to_string()))
                    }
                    _ = stopped => None,
                }
            });
            if let Some(why) = failed {
                app.remote.note(Level::Error, format!("Web GUI stopped: {why}"));
            }
        })?;
        Ok(Self { addr, stop: Some(stop), thread: Some(thread) })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for Web {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A PIN for this run.
pub fn random_pin() -> io::Result<String> {
    Ok(format!("{:06}", u32::from_le_bytes(random::<4>()?) % 1_000_000))
}

/// Checks a PIN given on the command line.
pub fn parse_pin(s: &str) -> Result<String, String> {
    match (4..=12).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()) {
        true => Ok(s.to_string()),
        false => Err("a PIN is 4 to 12 digits".into()),
    }
}

fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(format!("no random numbers: {e}")))?;
    Ok(bytes)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// For the screens' threads: they are the least urgent thing in the program.
pub fn lower_priority() {
    // SAFETY: plain system call without pointers. On Linux "process 0" is
    // the calling thread, so only this thread becomes nicer.
    #[cfg(target_os = "linux")]
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
}

struct App {
    remote: Remote,
    pin: String,
    /// Zero of the clock the page is told about.
    epoch: Instant,
    boot: String,
    sessions: Mutex<VecDeque<String>>,
    pin_guard: Mutex<PinGuard>,
    clients: AtomicUsize,
}

impl App {
    fn signed_in(&self, headers: &HeaderMap) -> bool {
        let Some(token) = cookie(headers) else { return false };
        let sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        sessions.iter().any(|s| same(s.as_bytes(), token.as_bytes()))
    }

    fn new_session(&self) -> io::Result<String> {
        let token = hex(&random::<16>()?);
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        if sessions.len() == MAX_SESSIONS {
            sessions.pop_front();
        }
        sessions.push_back(token.clone());
        Ok(token)
    }
}

/// Slows down guessing: after every wrong PIN nobody may try for a while,
/// twice as long each time, up to a minute.
#[derive(Default)]
struct PinGuard {
    wrong: u32,
    closed_until: Option<Instant>,
}

#[derive(Debug, PartialEq)]
enum Denied {
    Wrong,
    /// Not looked at; try again in this many seconds.
    Wait(u64),
}

impl PinGuard {
    fn check(&mut self, pin: &str, given: &str, now: Instant) -> Result<(), Denied> {
        if let Some(until) = self.closed_until.filter(|&until| now < until) {
            return Err(Denied::Wait((until.duration_since(now).as_secs_f64().ceil() as u64).max(1)));
        }
        if same(pin.as_bytes(), given.as_bytes()) {
            *self = Self::default();
            return Ok(());
        }
        self.wrong += 1;
        let wait = (1u64 << (self.wrong - 1).min(6)).min(LONGEST_WAIT);
        self.closed_until = Some(now + Duration::from_secs(wait));
        Err(Denied::Wrong)
    }
}

/// Compares without stopping at the first difference.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

fn cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(COOKIE)?.strip_prefix('='))
}

/// The `Host` header, when it is an address and nothing else.
fn host(headers: &HeaderMap) -> Option<&str> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    let plain = |b: u8| b.is_ascii_alphanumeric() || b".-:[]".contains(&b);
    (!host.is_empty() && host.len() <= 255 && host.bytes().all(plain)).then_some(host)
}

/// Whether the request comes from our own page. A page from elsewhere, open
/// in a browser that holds our cookie, must not be able to press STOP.
/// Programs that are not browsers send no `Origin`; for them the cookie decides.
fn same_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else { return true };
    let (Ok(origin), Some(host)) = (origin.to_str(), host(headers)) else { return false };
    origin.split_once("://").is_some_and(|(_, from)| from.eq_ignore_ascii_case(host))
}

fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(page))
        .route("/login", post(login))
        .route("/session", get(session))
        .route("/ws", get(socket))
        .route("/files", get(file_list))
        .route("/files/{dest}/{day}/{name}", get(download).delete(remove))
        .route("/zip/{dest}/{day}", get(download_day))
        .layer(DefaultBodyLimit::max(MAX_LOGIN_BODY))
        .layer(axum::middleware::map_response(harden))
        .with_state(app)
}

async fn harden(mut response: Response) -> Response {
    let fixed = [
        (header::CACHE_CONTROL, "no-store"),
        (header::CONTENT_SECURITY_POLICY, POLICY),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
        // Not "no-referrer": with that a browser sends `Origin: null` along
        // with our own PIN form, and the form would be refused as foreign.
        (header::REFERRER_POLICY, "same-origin"),
    ];
    for (name, value) in fixed {
        response.headers_mut().entry(name).or_insert(HeaderValue::from_static(value));
    }
    response
}

async fn page(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if !app.signed_in(&headers) {
        return login_page(StatusCode::OK, "");
    }
    let mut response = Html(PAGE).into_response();
    // Not every browser counts a WebSocket to the same address as 'self'.
    let policy = match host(&headers) {
        Some(host) => format!("{PAGE_POLICY} ws://{host}"),
        None => PAGE_POLICY.to_string(),
    };
    if let Ok(policy) = HeaderValue::from_str(&policy) {
        response.headers_mut().insert(header::CONTENT_SECURITY_POLICY, policy);
    }
    response
}

fn login_page(status: StatusCode, message: &str) -> Response {
    (status, Html(LOGIN.replace("{{message}}", message))).into_response()
}

async fn login(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    if !same_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    // The form sends `pin=123456`; a PIN is digits, so nothing needs decoding.
    let given = std::str::from_utf8(&body).ok().and_then(|form| form.split('&').find_map(|f| f.strip_prefix("pin=")));
    let checked = {
        let mut guard = app.pin_guard.lock().unwrap_or_else(PoisonError::into_inner);
        guard.check(&app.pin, given.unwrap_or(""), Instant::now())
    };
    match checked {
        Err(Denied::Wrong) => login_page(StatusCode::UNAUTHORIZED, "Wrong PIN."),
        Err(Denied::Wait(secs)) => {
            let text = format!("Too many wrong PINs. Wait {secs} s, then try again.");
            let mut response = login_page(StatusCode::TOO_MANY_REQUESTS, &text);
            response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(secs));
            response
        }
        Ok(()) => match app.new_session() {
            // Plain HTTP on the recorder's own wifi (see DESIGN.md), so no `Secure`.
            Ok(token) => {
                let cookie = format!("{COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age=2592000");
                (StatusCode::SEE_OTHER, [(header::LOCATION, "/".to_string()), (header::SET_COOKIE, cookie)])
                    .into_response()
            }
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        },
    }
}

/// Lets the page find out why its WebSocket was refused: 401 means the PIN
/// is wanted again (the recorder restarted), and the page reloads.
/// How long a drive may take to answer a file request: a hung card must
/// not hold up the page for good.
const FILES_WITHIN: Duration = Duration::from_secs(10);
/// Read in pieces this large for a download.
const CHUNK: usize = 256 * 1024;

/// Runs file system work off the page's thread, with a time limit.
async fn on_drive<T: Send + 'static>(work: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    match tokio::time::timeout(FILES_WITHIN, tokio::task::spawn_blocking(work)).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err("failed".into()),
        Err(_) => Err("the drive does not answer".into()),
    }
}

fn refused(status: StatusCode, text: impl Into<String>) -> Response {
    (status, [(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text.into()).into_response()
}

/// The recording folders, and whether a take runs. Reading a card while a
/// take is written to it could hold up the writer: files wait for STOP.
fn file_state(app: &App) -> (Vec<std::path::PathBuf>, bool) {
    let (_, _, snap) = app.remote.latest();
    let dirs = snap.settings.as_ref().map(|s| s.rec_dirs.clone()).unwrap_or_default();
    (dirs, snap.recording.is_some() || snap.rec_waiting)
}

/// The takes on every destination, as JSON.
async fn file_list(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if !app.signed_in(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let (dirs, recording) = file_state(&app);
    if recording {
        return refused(StatusCode::CONFLICT, "Files can be looked at after STOP.");
    }
    match on_drive(move || Ok(crate::files::list(&dirs))).await {
        Ok(dests) => {
            let body = serde_json::json!({ "dests": dests }).to_string();
            ([(header::CONTENT_TYPE, "application/json")], body).into_response()
        }
        Err(e) => refused(StatusCode::SERVICE_UNAVAILABLE, e),
    }
}

/// One take, as a download.
async fn download(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    UrlPath((dest, day, name)): UrlPath<(usize, String, String)>,
) -> Response {
    if !app.signed_in(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let (dirs, recording) = file_state(&app);
    if recording {
        return refused(StatusCode::CONFLICT, "Downloads wait until the take is stopped.");
    }
    let Some(dir) = dirs.get(dest).cloned() else { return StatusCode::NOT_FOUND.into_response() };
    let file_name = name.clone();
    let opened = on_drive(move || {
        let path = crate::files::resolve(&dir, &day, &name)?;
        let file = std::fs::File::open(&path).map_err(|e| format!("{name}: {}", e.kind()))?;
        let len = file.metadata().map_err(|e| format!("{name}: {}", e.kind()))?.len();
        Ok((file, len))
    })
    .await;
    let (mut file, len) = match opened {
        Ok(f) => f,
        Err(e) => return refused(StatusCode::NOT_FOUND, e),
    };
    let (tx, rx) = tokio::sync::mpsc::channel::<io::Result<Bytes>>(4);
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut buf = vec![0; CHUNK];
        loop {
            let piece = match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => Ok(Bytes::copy_from_slice(&buf[..n])),
                Err(e) => Err(e),
            };
            let failed = piece.is_err();
            // The page went away: stop reading.
            if tx.blocking_send(piece).is_err() || failed {
                break;
            }
        }
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|piece| (piece, rx)) });
    let disposition = format!("attachment; filename=\"{file_name}\"");
    (
        [
            (header::CONTENT_TYPE, "audio/wav".to_string()),
            (header::CONTENT_LENGTH, len.to_string()),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        Body::from_stream(stream),
    )
        .into_response()
}

/// Hands what is written to it to the page in pieces of [`CHUNK`].
struct ToPage {
    tx: tokio::sync::mpsc::Sender<io::Result<Bytes>>,
    buf: Vec<u8>,
}

impl io::Write for ToPage {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= CHUNK {
            self.flush()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let piece = Bytes::from(std::mem::replace(&mut self.buf, Vec::with_capacity(CHUNK)));
        // The page went away: stop.
        self.tx.blocking_send(Ok(piece)).map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
    }
}

/// All takes of one day, as one zip archive made while it goes out.
async fn download_day(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    UrlPath((dest, day)): UrlPath<(usize, String)>,
) -> Response {
    if !app.signed_in(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let (dirs, recording) = file_state(&app);
    if recording {
        return refused(StatusCode::CONFLICT, "Downloads wait until the take is stopped.");
    }
    let Some(dir) = dirs.get(dest).cloned() else { return StatusCode::NOT_FOUND.into_response() };
    let file_name = format!("wildtrack-{day}.zip");
    let entries = match on_drive(move || crate::files::day_entries(&dir, &day)).await {
        Ok(entries) => entries,
        Err(e) => return refused(StatusCode::NOT_FOUND, e),
    };
    let len = crate::zip::length(&entries);
    let (tx, rx) = tokio::sync::mpsc::channel::<io::Result<Bytes>>(4);
    tokio::task::spawn_blocking(move || {
        let mut out = ToPage { tx: tx.clone(), buf: Vec::with_capacity(CHUNK) };
        if let Err(e) = crate::zip::write(&entries, &mut out)
            && e.kind() != io::ErrorKind::BrokenPipe
        {
            // Ends the download as failed rather than short and "complete".
            let _ = tx.blocking_send(Err(e));
        }
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|piece| (piece, rx)) });
    (
        [
            (header::CONTENT_TYPE, "application/zip".to_string()),
            (header::CONTENT_LENGTH, len.to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{file_name}\"")),
        ],
        Body::from_stream(stream),
    )
        .into_response()
}

/// Deletes one take.
async fn remove(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    UrlPath((dest, day, name)): UrlPath<(usize, String, String)>,
) -> Response {
    if !same_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !app.signed_in(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let (dirs, recording) = file_state(&app);
    if recording {
        return refused(StatusCode::CONFLICT, "Stop recording first.");
    }
    let Some(dir) = dirs.get(dest).cloned() else { return StatusCode::NOT_FOUND.into_response() };
    let shown = format!("{}/{day}/{name}", dir.display());
    match on_drive(move || crate::files::delete(&dir, &day, &name)).await {
        Ok(()) => {
            app.remote.note(Level::Info, format!("Deleted {shown} (web {})", peer.ip()));
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => refused(StatusCode::NOT_FOUND, e),
    }
}

async fn session(State(app): State<Arc<App>>, headers: HeaderMap) -> StatusCode {
    match app.signed_in(&headers) {
        true => StatusCode::NO_CONTENT,
        false => StatusCode::UNAUTHORIZED,
    }
}

async fn socket(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if !same_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !app.signed_in(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(seat) = Seat::take(&app) else {
        return (StatusCode::SERVICE_UNAVAILABLE, "Too many pages are open.").into_response();
    };
    let from = format!("web {}", peer.ip());
    upgrade.max_message_size(MAX_MESSAGE).on_upgrade(move |socket| async move {
        serve_page(socket, &seat.0, &from).await;
    })
}

/// One of the places for an open page; free again when dropped.
struct Seat(Arc<App>);

impl Seat {
    fn take(app: &Arc<App>) -> Option<Self> {
        let mut seated = app.clients.load(Ordering::SeqCst);
        while seated < MAX_CLIENTS {
            match app.clients.compare_exchange(seated, seated + 1, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return Some(Self(app.clone())),
                Err(now) => seated = now,
            }
        }
        None
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        self.0.clients.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A command the recorder has not answered yet.
struct Waiting {
    id: u64,
    answer: Pin<Box<dyn Future<Output = Reply> + Send>>,
}

async fn serve_page(mut socket: WebSocket, app: &App, from: &str) {
    let mut feed = Feed::default();
    if !send(&mut socket, feed.hello(app, Instant::now())).await {
        return;
    }
    // A page that was slow gets the newest state next, not the ones it missed.
    let mut ticks = tokio::time::interval(PERIOD);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut waiting: Option<Waiting> = None;
    loop {
        tokio::select! {
            _ = ticks.tick() => {
                for text in feed.due(app, Instant::now()) {
                    if !send(&mut socket, text).await {
                        return;
                    }
                }
            }
            message = socket.recv() => {
                let text = match message {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                    Some(Ok(_)) => continue,
                };
                let Ok(asked) = serde_json::from_str::<wire::In>(text.as_str()) else { continue };
                let now = match (asked.cmd.as_str(), command(&asked)) {
                    ("ping", _) => Some(Out::Pong { id: asked.id, t: wire::ms(app.epoch, Instant::now()) }),
                    (_, None) => Some(ack(asked.id, Err("This page asked for something the recorder does not know.".into()))),
                    // The page sends one command at a time; a second one is not queued.
                    (_, Some(_)) if waiting.is_some() => Some(ack(asked.id, Err("Still busy with the previous command.".into()))),
                    (_, Some(cmd)) => {
                        waiting = Some(Waiting { id: asked.id, answer: Box::pin(answer(app.remote.ask(cmd, from))) });
                        None
                    }
                };
                if let Some(now) = now && !send(&mut socket, now.json()).await {
                    return;
                }
            }
            reply = async { waiting.as_mut().expect("guarded").answer.as_mut().await }, if waiting.is_some() => {
                let id = waiting.take().map_or(0, |w| w.id);
                if !send(&mut socket, ack(id, reply).json()).await {
                    return;
                }
            }
        }
    }
}

fn command(asked: &wire::In) -> Option<Command> {
    match (asked.cmd.as_str(), asked.take) {
        ("mark", _) => Some(Command::Mark),
        ("start_record", _) => Some(Command::StartRecord),
        ("stop_record", Some(take)) => Some(Command::StopRecord { take }),
        ("configure", _) => asked.settings.clone().map(Command::Configure),
        ("use_ltc_fps", _) => Some(Command::UseLtcFps),
        ("list_devices", _) => Some(Command::ListDevices),
        ("set_dji", _) => {
            Some(Command::SetDji { setting: asked.setting.clone()?, value: asked.value.clone()?, tx: asked.tx })
        }
        ("set_slate", take) => Some(Command::SetSlate { scene: asked.scene.clone(), take }),
        _ => None,
    }
}

async fn answer(reply: oneshot::Receiver<Reply>) -> Reply {
    match tokio::time::timeout(ANSWER_WITHIN, reply).await {
        Ok(Ok(reply)) => reply,
        Ok(Err(_)) => Err("The recorder has stopped.".into()),
        Err(_) => Err("No answer from the recorder. Check the state before you try again.".into()),
    }
}

fn ack(id: u64, reply: Reply) -> Out<'static> {
    match reply {
        Ok(at) => Out::Ack { id, ok: true, error: None, at },
        Err(why) => Out::Ack { id, ok: false, error: Some(why), at: None },
    }
}

async fn send(socket: &mut WebSocket, text: String) -> bool {
    matches!(tokio::time::timeout(SEND_WITHIN, socket.send(Message::Text(text.into()))).await, Ok(Ok(())))
}

/// What one page has been sent so far.
#[derive(Default)]
struct Feed {
    /// The id of the last event sent.
    events: u64,
    key: String,
    state_at: Option<Instant>,
    anchors: [Option<wire::Anchor>; 2],
}

impl Feed {
    /// The first message: everything.
    fn hello(&mut self, app: &App, now: Instant) -> String {
        let (_, at, snap) = app.remote.latest();
        let stalled = Remote::is_stalled(at);
        self.sent_state(app, &snap, stalled, now);
        self.events = snap.events_total;
        let state = wire::state(&snap, app.epoch, now, stalled);
        Out::Hello { proto: wire::PROTO, boot: &app.boot, events: wire::events(&snap, 0), state }.json()
    }

    /// The messages for this moment: new events, the state when it changed
    /// or a second has passed, and the levels.
    fn due(&mut self, app: &App, now: Instant) -> Vec<String> {
        let (_, at, snap) = app.remote.latest();
        let stalled = Remote::is_stalled(at);
        let mut out: Vec<String> = wire::events(&snap, self.events).into_iter().map(|e| Out::Event(e).json()).collect();
        self.events = snap.events_total;

        let anchors = [(&snap.ltc, self.anchors[0]), (&snap.ble, self.anchors[1])];
        let jumped = anchors.into_iter().any(|(source, sent)| match (sent, wire::anchor(source, app.epoch)) {
            (Some(sent), Some(new)) => sent.misses(&new, source.rate.fps()),
            _ => false,
        });
        let late = self.state_at.is_none_or(|sent| now.duration_since(sent) >= HEARTBEAT);
        if late || jumped || wire::change_key(&snap, stalled) != self.key {
            self.sent_state(app, &snap, stalled, now);
            out.push(Out::State(wire::state(&snap, app.epoch, now, stalled)).json());
        }
        out.push(wire::meters(&snap, wire::ms(app.epoch, now)).json());
        out
    }

    fn sent_state(&mut self, app: &App, snap: &crate::state::Snapshot, stalled: bool, now: Instant) {
        self.key = wire::change_key(snap, stalled);
        self.state_at = Some(now);
        self.anchors = [wire::anchor(&snap.ltc, app.epoch), wire::anchor(&snap.ble, app.epoch)];
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    use serde_json::{Value, json};
    use tungstenite::client::IntoClientRequest;

    use super::*;
    use crate::demo::Demo;
    use crate::engine::Engine;
    use crate::state::Source;

    const PIN: &str = "246810";

    /// The demo recorder with a web server on a free local port.
    struct Rig {
        _web: Web,
        _engine: Engine,
    }

    fn rig() -> (Rig, SocketAddr) {
        let engine = Engine::spawn(Demo::new, Demo::new().snapshot().clone(), None).unwrap();
        let web = Web::start("127.0.0.1:0".parse().unwrap(), PIN.into(), engine.remote()).unwrap();
        let addr = web.addr();
        (Rig { _web: web, _engine: engine }, addr)
    }

    struct Answer {
        status: u16,
        head: String,
        body: String,
    }

    impl Answer {
        fn header(&self, name: &str) -> Option<&str> {
            let line =
                self.head.lines().find(|l| l.len() > name.len() && l[..name.len()].eq_ignore_ascii_case(name))?;
            line[name.len()..].strip_prefix(": ")
        }
    }

    fn http(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Answer {
        let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
        for (name, value) in headers {
            request += &format!("{name}: {value}\r\n");
        }
        request += &format!("Content-Length: {}\r\n\r\n{body}", body.len());
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        Answer { status, head: head.to_string(), body: body.to_string() }
    }

    fn get(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> Answer {
        http(addr, "GET", path, headers, "")
    }

    /// Enters the PIN; returns the cookie to send along.
    fn sign_in(addr: SocketAddr) -> String {
        let answer = http(addr, "POST", "/login", &[], &format!("pin={PIN}"));
        assert_eq!(answer.status, 303, "{}", answer.head);
        answer.header("set-cookie").unwrap().split(';').next().unwrap().to_string()
    }

    type Page = tungstenite::WebSocket<TcpStream>;

    /// Opens the WebSocket, or returns the status it was refused with.
    fn open(addr: SocketAddr, cookie: Option<&str>, origin: Option<&str>) -> Result<Page, u16> {
        let mut request = format!("ws://{addr}/ws").into_client_request().unwrap();
        for (name, value) in [("cookie", cookie), ("origin", origin)] {
            if let Some(value) = value {
                request.headers_mut().insert(name, value.parse().unwrap());
            }
        }
        let stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        match tungstenite::client(request, stream) {
            Ok((page, _)) => Ok(page),
            Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(answer))) => {
                Err(answer.status().as_u16())
            }
            Err(e) => panic!("{e}"),
        }
    }

    fn next(page: &mut Page) -> Value {
        loop {
            if let tungstenite::Message::Text(text) = page.read().unwrap() {
                return serde_json::from_str(text.as_str()).unwrap();
            }
        }
    }

    /// Reads on until a message fits.
    fn until(page: &mut Page, what: impl Fn(&Value) -> bool) -> Value {
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            let message = next(page);
            if what(&message) {
                return message;
            }
        }
        panic!("the message never came");
    }

    fn say(page: &mut Page, message: Value) {
        page.send(tungstenite::Message::Text(message.to_string().into())).unwrap();
    }

    /// Sends a command and returns its answer.
    fn ask(page: &mut Page, id: u64, mut command: Value) -> Value {
        command["id"] = json!(id);
        say(page, command);
        until(page, |m| m["type"] == "ack" && m["id"] == id)
    }

    #[test]
    fn the_page_asks_for_the_pin_first() {
        let (_rig, addr) = rig();
        let first = get(addr, "/", &[]);
        assert_eq!(first.status, 200);
        assert!(first.body.contains(r#"name="pin""#) && !first.body.contains("WebSocket"));
        assert_eq!(first.header("cache-control"), Some("no-store"));
        assert_eq!(first.header("content-security-policy"), Some(POLICY));
        assert_eq!(first.header("x-frame-options"), Some("DENY"));
        assert_eq!(get(addr, "/session", &[]).status, 401);
        assert_eq!(get(addr, "/session", &[("Cookie", "wt=00000000000000000000000000000000")]).status, 401);

        // A wrong PIN, and the next try has to wait, even with the right one.
        let wrong = http(addr, "POST", "/login", &[], "pin=000000");
        assert_eq!(wrong.status, 401);
        assert!(wrong.body.contains("Wrong PIN.") && wrong.header("set-cookie").is_none());
        let early = http(addr, "POST", "/login", &[], &format!("pin={PIN}"));
        assert_eq!((early.status, early.header("retry-after")), (429, Some("1")));
        assert!(early.header("set-cookie").is_none());
        std::thread::sleep(Duration::from_millis(1050));

        let right = http(addr, "POST", "/login", &[], &format!("pin={PIN}"));
        assert_eq!((right.status, right.header("location")), (303, Some("/")));
        let cookie = right.header("set-cookie").unwrap();
        assert!(cookie.contains("; HttpOnly") && cookie.contains("; SameSite=Strict"), "{cookie}");
        let cookie = cookie.split(';').next().unwrap();

        let page = get(addr, "/", &[("Cookie", cookie)]);
        assert_eq!(page.status, 200);
        assert!(page.body.contains("new WebSocket") && page.body.ends_with("</html>\n"));
        let policy = page.header("content-security-policy").unwrap();
        assert!(policy.contains("script-src 'unsafe-inline'") && policy.ends_with(&format!("ws://{addr}")), "{policy}");
        assert_eq!(get(addr, "/session", &[("Cookie", cookie)]).status, 204);
        // Other cookies next to ours do not confuse it.
        assert_eq!(get(addr, "/session", &[("Cookie", &format!("a=b; {cookie}; c=d"))]).status, 204);

        // A form on another site may not sign in, and a long body is not read.
        assert_eq!(
            http(addr, "POST", "/login", &[("Origin", "http://evil.example")], &format!("pin={PIN}")).status,
            403
        );
        assert_eq!(http(addr, "POST", "/login", &[], &"pin=12345&".repeat(60)).status, 413);
        assert_eq!(get(addr, "/events.log", &[("Cookie", cookie)]).status, 404);
    }

    #[test]
    fn wrong_pins_cost_more_and_more_time() {
        let (mut guard, t) = (PinGuard::default(), Instant::now());
        let secs = Duration::from_secs;
        assert_eq!(guard.check("1234", "1234", t), Ok(()));
        assert_eq!(guard.check("1234", "0000", t), Err(Denied::Wrong));
        assert_eq!(guard.check("1234", "1234", t + Duration::from_millis(500)), Err(Denied::Wait(1)));
        assert_eq!(guard.check("1234", "0000", t + secs(1)), Err(Denied::Wrong));
        assert_eq!(guard.check("1234", "1234", t + secs(2)), Err(Denied::Wait(1)));
        // Guessing on: 4, 8, 16, 32 s, and from then on a minute per guess.
        let mut now = t + secs(3);
        for wait in [4, 8, 16, 32, 60, 60, 60] {
            assert_eq!(guard.check("1234", "0000", now), Err(Denied::Wrong));
            assert_eq!(guard.check("1234", "1234", now), Err(Denied::Wait(wait)));
            now += secs(wait);
        }
        // The right PIN after the wait, and the count starts again.
        assert_eq!(guard.check("1234", "1234", now), Ok(()));
        assert_eq!(guard.check("1234", "0000", now), Err(Denied::Wrong));
        assert_eq!(guard.check("1234", "1234", now), Err(Denied::Wait(1)));
        // A prefix or a longer guess is wrong too.
        let mut guard = PinGuard::default();
        assert_eq!(guard.check("1234", "123", t), Err(Denied::Wrong));
        assert_eq!(PinGuard::default().check("1234", "12345", t), Err(Denied::Wrong));
        assert_eq!(PinGuard::default().check("1234", "", t), Err(Denied::Wrong));
    }

    #[test]
    fn pins_are_digits() {
        assert_eq!(parse_pin("0042"), Ok("0042".into()));
        for bad in ["", "123", "1234567890123", "12a4", "12 34", "１２３４"] {
            assert!(parse_pin(bad).is_err(), "{bad:?}");
        }
        let pin = random_pin().unwrap();
        assert_eq!(parse_pin(&pin), Ok(pin.clone()));
        assert_eq!(pin.len(), 6);
    }

    #[test]
    fn only_our_own_page_counts_as_the_same_origin() {
        let with = |pairs: &[(&'static str, &str)]| {
            let mut headers = HeaderMap::new();
            for (name, value) in pairs {
                headers.insert(*name, value.parse().unwrap());
            }
            headers
        };
        assert!(same_origin(&with(&[("host", "192.168.4.1:8080")])));
        assert!(same_origin(&with(&[("host", "192.168.4.1:8080"), ("origin", "http://192.168.4.1:8080")])));
        assert!(same_origin(&with(&[("host", "Wildtrack.local"), ("origin", "http://wildtrack.local")])));
        assert!(!same_origin(&with(&[("host", "192.168.4.1:8080"), ("origin", "http://192.168.4.1")])));
        assert!(!same_origin(&with(&[("host", "192.168.4.1:8080"), ("origin", "http://evil.example")])));
        assert!(!same_origin(&with(&[("host", "192.168.4.1:8080"), ("origin", "null")])));
        assert!(!same_origin(&with(&[("origin", "http://192.168.4.1:8080")])));
        // A `Host` that is more than an address is not put into an answer.
        assert_eq!(host(&with(&[("host", "[fe80::1]:8080")])), Some("[fe80::1]:8080"));
        assert_eq!(host(&with(&[("host", "a.example; script-src *")])), None);
    }

    #[test]
    fn the_socket_is_for_our_own_page_only() {
        let (_rig, addr) = rig();
        let cookie = sign_in(addr);
        let origin = format!("http://{addr}");
        assert_eq!(open(addr, None, Some(&origin)).err(), Some(401));
        assert_eq!(open(addr, Some("wt=11111111111111111111111111111111"), Some(&origin)).err(), Some(401));
        assert_eq!(open(addr, Some(&cookie), Some("http://evil.example")).err(), Some(403));
        assert!(open(addr, Some(&cookie), Some(&origin)).is_ok());
        assert!(open(addr, Some(&cookie), None).is_ok());
    }

    #[test]
    fn a_page_gets_live_state_and_can_record() {
        let (_rig, addr) = rig();
        let cookie = sign_in(addr);
        let mut page = open(addr, Some(&cookie), Some(&format!("http://{addr}"))).unwrap();

        let hello = next(&mut page);
        assert_eq!((&hello["type"], &hello["proto"]), (&json!("hello"), &json!(1)));
        assert_eq!(hello["boot"].as_str().unwrap().len(), 8);
        assert!(!hello["events"].as_array().unwrap().is_empty());
        assert_eq!(hello["events"][0]["id"], 1);
        assert_eq!(hello["state"]["snap"]["next_take"], 1);
        assert!(hello["state"]["snap"]["recording"].is_null());
        assert_eq!(hello["state"]["snap"]["stalled"], false);
        assert!(hello["state"]["extra"]["tc"]["ltc"]["frames"].is_number());

        // Levels 20 times a second, the state at least every second.
        let (start, mut meters, mut states) = (Instant::now(), 0, 0);
        while start.elapsed() < Duration::from_millis(1250) {
            let message = next(&mut page);
            match message["type"].as_str() {
                Some("meters") => {
                    meters += 1;
                    assert_eq!(message["ch"].as_array().unwrap().len(), 3);
                    assert_eq!(message["ch"][0].as_array().unwrap().len(), 4);
                }
                Some("state") => states += 1,
                _ => {}
            }
        }
        assert!((18..=28).contains(&meters), "{meters} meter messages in 1.25 s");
        assert!((1..=4).contains(&states), "{states} state messages in 1.25 s");

        say(&mut page, json!({"cmd": "ping", "id": 1}));
        let pong = until(&mut page, |m| m["type"] == "pong");
        assert!(pong["id"] == 1 && pong["t"].as_f64().unwrap() > 1000.0, "{pong}");

        let marked = ask(&mut page, 2, json!({"cmd": "mark"}));
        assert_eq!(marked["ok"], true);
        let at = marked["at"].as_str().unwrap();
        assert!(at.len() == 11 && at.bytes().filter(|b| *b == b':').count() == 3, "{at}");

        let started = ask(&mut page, 3, json!({"cmd": "start_record"}));
        assert_eq!(started, json!({"type": "ack", "id": 3, "ok": true}));
        let state = until(&mut page, |m| m["type"] == "state" && m["snap"]["recording"]["take"] == 1);
        assert!(state["snap"]["recording"]["elapsed_ms"].is_number());
        assert_eq!(state["snap"]["destinations"][0]["state"], "Recording");

        // Refused, each with a reason for the user.
        let again = ask(&mut page, 4, json!({"cmd": "start_record"}));
        assert_eq!((&again["ok"], &again["error"]), (&json!(false), &json!("T001 is already recording.")));
        let other = ask(&mut page, 5, json!({"cmd": "stop_record", "take": 7}));
        assert_eq!((&other["ok"], &other["error"]), (&json!(false), &json!("T007 is not recording any more.")));
        assert_eq!(ask(&mut page, 6, json!({"cmd": "stop_record"}))["ok"], false);
        assert_eq!(ask(&mut page, 7, json!({"cmd": "format_disk"}))["ok"], false);
        // Nonsense is passed over; the connection stays.
        page.send(tungstenite::Message::Text("stop!".into())).unwrap();
        page.send(tungstenite::Message::Binary(vec![1, 2, 3].into())).unwrap();

        let stopped = ask(&mut page, 8, json!({"cmd": "stop_record", "take": 1}));
        assert_eq!(stopped["ok"], true);
        let state = until(&mut page, |m| m["type"] == "state" && m["snap"]["recording"].is_null());
        assert_eq!(state["extra"]["take_end"]["take"], 1);
        assert_eq!(state["extra"]["take_end"]["why"], "user");
        assert_eq!(state["snap"]["next_take"], 2);

        // A second page starts with everything, including who did what.
        let mut second = open(addr, Some(&cookie), None).unwrap();
        let hello = next(&mut second);
        let texts: Vec<&str> =
            hello["events"].as_array().unwrap().iter().map(|e| e["text"].as_str().unwrap()).collect();
        for wanted in [
            "MARK came from web 127.0.0.1",
            "REC came from web 127.0.0.1",
            "REC from web 127.0.0.1 refused: T001 is already recording.",
            "STOP T001 came from web 127.0.0.1",
        ] {
            assert!(texts.contains(&wanted), "{wanted:?} missing in {texts:#?}");
        }
        assert_eq!(hello["state"]["extra"]["take_end"]["take"], 1);
        // The first page was sent every event once, in order.
        let last = hello["events"].as_array().unwrap().last().unwrap()["id"].as_u64().unwrap();
        assert_eq!(last, texts.len() as u64);
    }

    #[test]
    fn a_ninth_page_is_turned_away() {
        let (rig, addr) = rig();
        let cookie = sign_in(addr);
        let pages: Vec<Page> = (0..MAX_CLIENTS).map(|_| open(addr, Some(&cookie), None).unwrap()).collect();
        assert_eq!(open(addr, Some(&cookie), None).err(), Some(503));
        // A place comes free when a page goes, however it goes.
        drop(pages);
        let end = Instant::now() + Duration::from_secs(3);
        let mut page = loop {
            match open(addr, Some(&cookie), None) {
                Ok(page) => break page,
                Err(_) if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
                Err(status) => panic!("still refused with {status}"),
            }
        };
        assert_eq!(next(&mut page)["type"], "hello");
        // Stopping the server ends the connection instead of leaving it hanging.
        drop(rig);
        let ended = (0..200).any(|_| page.read().is_err());
        assert!(ended);
    }

    #[test]
    fn files_need_the_pin_and_stay_in_the_take_folders() {
        let (_rig, addr) = rig();
        assert_eq!(get(addr, "/files", &[]).status, 401);
        assert_eq!(get(addr, "/zip/0/2026-12-23", &[]).status, 401);
        assert_eq!(get(addr, "/files/0/2026-12-23/T001_20261223_100000.wav", &[]).status, 401);
        let cookie = sign_in(addr);
        let listed = get(addr, "/files", &[("Cookie", &cookie)]);
        assert_eq!(listed.status, 200);
        let v: serde_json::Value = serde_json::from_str(&listed.body).unwrap();
        assert!(v["dests"][0]["dir"].is_string(), "{}", listed.body);
        for path in [
            "/files/0/2026-12-23/T001_20261223_100000.wav",
            "/files/0/..%2F..%2Fetc/passwd",
            "/files/9/2026-12-23/x.wav",
        ] {
            assert_eq!(get(addr, path, &[("Cookie", &cookie)]).status, 404, "{path}");
        }
        for path in ["/zip/0/2026-12-23", "/zip/0/..", "/zip/9/2026-12-23"] {
            assert_eq!(get(addr, path, &[("Cookie", &cookie)]).status, 404, "{path}");
        }
        let foreign = [("Cookie", cookie.as_str()), ("Origin", "http://evil.example")];
        assert_eq!(http(addr, "DELETE", "/files/0/2026-12-23/T001_20261223_100000.wav", &foreign, "").status, 403);
    }
}
