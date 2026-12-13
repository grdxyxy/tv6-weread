//! Application UI and main loop: login, bookshelf, reading, progress sync.

use crate::auth::{self, LoginEvent, QrSession};
use crate::client::{Client, ClientError};
use crate::cover::{self, CoverCache};
use crate::content::{
    decode_content_shard, decode_content_shards, extract_reader_state,
    looks_like_stylesheet, looks_like_txt_metadata, normalize_chapters, txt_to_paragraphs,
    Chapter, ReaderState,
};
use crate::css::{sanitize_book_css, CssSheet};
use crate::paginate::{paginate_blocks, Page};
use crate::typography::{html_to_blocks, html_to_blocks_at, paragraphs_to_blocks};
use crate::protocol::{
    is_mp_book, make_content_params, make_enter_read_payload, make_read_payload, utf8_substr,
    USER_AGENT,
};
use crate::qr::blit_qr;
use crate::store::{Account, LocalProgress, Store};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tv6_hal::{Hal, InputEvent, KeyStatus};
use tv6_ui::{hit_test, render, ActionId, Glyph, Layout, LayoutKind, Screen, ScreenBuilder, TileImage, TileShape, VISION6_METRICS};

/// High-level view shown on the panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    /// QR (and optional OTP) login.
    Login,
    /// Entering a one-time code after the phone asked for it.
    Otp,
    /// Bookshelf list.
    Shelf,
    /// Reading a chapter.
    Reading,
    /// Font list opened from the reading menu.
    Fonts,
    /// Local vs cloud progress conflict.
    Conflict,
    /// Confirm before dropping the local session.
    LogoutConfirm,
}

/// Which progress to use when opening a book.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressChoice {
    /// Prefer the on-device cache.
    Local,
    /// Prefer the server record.
    Cloud,
    /// If local and cloud disagree, ask the user.
    Ask,
}

/// Recoverable application error. Messages are redacted by [`ClientError`].
#[derive(Debug)]
pub struct AppError {
    message: String,
}

impl AppError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AppError {}

impl From<ClientError> for AppError {
    fn from(value: ClientError) -> Self {
        Self {
            message: value.to_string(),
        }
    }
}

impl From<std::io::Error> for AppError {
    fn from(value: std::io::Error) -> Self {
        Self {
            message: value.to_string(),
        }
    }
}

impl From<String> for AppError {
    fn from(value: String) -> Self {
        Self { message: value }
    }
}

impl From<&str> for AppError {
    fn from(value: &str) -> Self {
        Self {
            message: value.into(),
        }
    }
}

/// Background login HTTP so the UI thread can keep polling touch.
enum LoginWork {
    Idle,
    Polling {
        uid: String,
        rx: Receiver<Result<(Value, std::collections::BTreeMap<String, String>), String>>,
    },
    Completing {
        uid: String,
        rx: Receiver<Result<Account, String>>,
    },
}

/// User-visible login error. Never include cookies or API keys.
pub(crate) fn friendly_login_status(err: &str) -> String {
    let lower = err.to_ascii_lowercase();
    if lower.contains("api key")
        || lower.contains("apikey")
        || lower.contains("skill")
        || lower.contains("missing_api_key")
    {
        "未返回官方 API Key。请打开微信读书 App > 我 > 设置 > 微信读书 Skill > 获取 API Key，然后点「刷新二维码」再扫一次。".into()
    } else if lower.contains("missing account credentials")
        || lower.contains("missing_credentials")
    {
        "登录返回的账号信息不完整，请刷新二维码后重试。".into()
    } else if lower.contains("timed out") || lower.contains("timeout") {
        "等待扫码确认…".into()
    } else if lower.contains("expired") || err.contains("过期") {
        "二维码已过期，请刷新".into()
    } else if let Some(rest) = lower.split("http ").nth(1) {
        let code: String = rest
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .map(|b| b as char)
            .collect();
        if !code.is_empty() {
            format!("登录失败：服务器返回 HTTP {code}，请刷新二维码后重试。")
        } else if err.is_empty() {
            "登录失败，请刷新二维码后重试。".into()
        } else {
            format!(
                "登录失败（{}），请刷新二维码后重试。",
                auth::classify_login_error(err)
            )
        }
    } else if lower.contains("connection") || lower.contains("network") || lower.contains("dns") {
        "登录失败：网络错误，请检查 Wi-Fi 后重试。".into()
    } else if err.is_empty() {
        "登录失败，请刷新二维码后重试。".into()
    } else {
        format!(
            "登录失败（{}），请刷新二维码后重试。",
            auth::classify_login_error(err)
        )
    }
}

/// One shelf entry.
#[derive(Debug, Clone)]
pub struct BookEntry {
    pub book_id: String,
    pub title: String,
    pub author: String,
    /// Normalized HTTPS cover URL, if the shelf record had one.
    pub cover: Option<String>,
}

/// An opened book and its current chapter pages.
pub struct OpenBook {
    pub book_id: String,
    pub title: String,
    pub author: String,
    pub format: String,
    pub chapters: Vec<Chapter>,
    pub chapter_index: usize,
    pub pages: Vec<Page>,
    pub page: usize,
    pub reader: ReaderState,
    pub entered_at: Instant,
    pub last_sync: Option<Instant>,
}

/// Pending open while the user resolves a progress conflict.
struct PendingOpen {
    book_id: String,
    title: String,
    author: String,
    local: Option<LocalProgress>,
    cloud: Option<LocalProgress>,
}

enum CoverEvent {
    Ready {
        generation: u64,
        book_id: String,
        image: TileImage,
    },
    BatchDone {
        generation: u64,
        ok: usize,
        fail: usize,
        cache_hits: usize,
    },
}

enum CoverWork {
    Idle,
    Fetching {
        generation: u64,
        rx: Receiver<CoverEvent>,
        done: bool,
    },
}

/// Standalone WeRead application state.
pub struct App {
    store: Arc<Mutex<Store>>,
    client: Client,
    pub view: View,
    pub status: String,
    qr: Option<QrSession>,
    pub books: Vec<BookEntry>,
    pub shelf_page: usize,
    pub open: Option<OpenBook>,
    pending: Option<PendingOpen>,
    last_poll: Option<Instant>,
    account_name: String,
    login_work: LoginWork,
    covers: HashMap<String, TileImage>,
    cover_work: CoverWork,
    cover_generation: u64,
    /// Set when the user asks to return to the launcher (does not log out).
    pub exiting: bool,
    /// Reading menu (top bar + bottom controls). Hidden by default so the
    /// body can use the full panel; a centre tap toggles it.
    pub reader_chrome: bool,
    /// Body size in points. 16 is the default the reader opens with.
    body_pt: f32,
    /// Empty path means the built-in CJK/Latin faces.
    font_path: String,
    font_label: String,
    font_page: usize,
    /// Picker rows cached at startup; rescanning the font dirs on every
    /// repaint is slow on the device.
    font_choices: Vec<crate::fonts::FontChoice>,
}

impl App {
    /// Open a client on top of an existing store.
    ///
    /// If the store already has a session, the shelf is loaded. Otherwise a
    /// QR login is started.
    pub fn new(store: Arc<Mutex<Store>>) -> Result<Self, AppError> {
        let client = Client::new(store.clone());
        let (logged, name, font_path, body_pt) = {
            let st = store.lock().map_err(|_| "settings lock")?;
            (
                st.is_logged_in(),
                st.settings.account.name.clone(),
                st.settings.reading_font_path.clone(),
                crate::fonts::clamp_body_pt(st.settings.reading_body_pt),
            )
        };
        let font_label = font_label_for(&font_path);
        let font_choices = crate::fonts::reading_font_choices();
        let mut app = Self {
            store,
            client,
            view: if logged { View::Shelf } else { View::Login },
            status: String::new(),
            qr: None,
            books: Vec::new(),
            shelf_page: 0,
            open: None,
            pending: None,
            last_poll: None,
            account_name: name,
            login_work: LoginWork::Idle,
            covers: HashMap::new(),
            cover_work: CoverWork::Idle,
            cover_generation: 0,
            exiting: false,
            reader_chrome: false,
            body_pt,
            font_path,
            font_label,
            font_page: 0,
            font_choices,
        };
        app.install_reading_font();
        if logged {
            if let Err(err) = app.load_shelf() {
                app.status = err.to_string();
            }
        } else if let Err(err) = app.start_login() {
            app.status = err.to_string();
        }
        Ok(app)
    }

    fn lock_store(&self) -> Result<std::sync::MutexGuard<'_, Store>, AppError> {
        self.store.lock().map_err(|_| AppError::new("settings lock"))
    }

    /// Begin (or refresh) a QR login session.
    pub fn start_login(&mut self) -> Result<(), AppError> {
        self.open = None;
        self.pending = None;
        self.books.clear();
        self.shelf_page = 0;
        self.login_work = LoginWork::Idle;
        self.view = View::Login;
        self.status = "正在获取登录二维码…".into();
        let session = auth::begin_login(&self.client, &self.store)?;
        self.qr = Some(session);
        // Start the interval after the first frame is shown, so the QR is
        // painted before the login long-poll blocks the event loop.
        self.last_poll = Some(Instant::now());
        self.status = "请用微信扫描二维码".into();
        Ok(())
    }

    /// Poll the current QR session once.
    pub fn poll_login(&mut self) -> Result<LoginEvent, AppError> {
        let Some(session) = self.qr.as_ref() else {
            return Ok(LoginEvent::Failed("没有登录会话".into()));
        };
        if session.expired() {
            self.status = "二维码已过期，请刷新".into();
            return Ok(LoginEvent::Expired);
        }
        self.last_poll = Some(Instant::now());
        let (result, cookies) = match auth::poll_login(&self.client, session) {
            Ok(pair) => pair,
            Err(err) => {
                let msg = err.to_string();
                // Timeouts and brief network errors mean "still waiting".
                if msg.to_ascii_lowercase().contains("timed out")
                    || msg.to_ascii_lowercase().contains("timeout")
                {
                    return Ok(LoginEvent::Waiting);
                }
                return Err(err.into());
            }
        };
        if let Some(session) = self.qr.as_mut() {
            session.cookies = cookies.clone();
        }
        let event = auth::interpret_poll(&result);
        match &event {
            LoginEvent::Waiting => {
                self.status = "等待扫码确认…".into();
            }
            LoginEvent::NeedOtp => {
                self.view = View::Otp;
                self.status = "请输入手机上的验证码".into();
            }
            LoginEvent::Expired => {
                self.status = "二维码已过期，请刷新".into();
            }
            LoginEvent::Failed(msg) => {
                self.status = friendly_login_status(msg);
            }
            LoginEvent::Succeeded { .. } => {
                self.status = "正在完成登录…".into();
                match auth::complete_login(&self.client, &self.store, &result, &cookies) {
                    Ok(account) => {
                        self.account_name = account.name.clone();
                        self.qr = None;
                        self.view = View::Shelf;
                        self.status = format!("已登录：{}", display_name(&account.name));
                        self.load_shelf()?;
                    }
                    Err(err) => {
                        if let Some(session) = self.qr.as_mut() {
                            session.poll_halted = true;
                        }
                        self.status = friendly_login_status(&err.to_string());
                        return Err(AppError::new(self.status.clone()));
                    }
                }
            }
        }
        Ok(event)
    }

    fn maybe_auto_poll(&mut self) -> bool {
        // Collecting a finished HTTP job must not depend on the QR still
        // being present (complete_login may have already cleared it).
        if self.drain_login_work() {
            return true;
        }
        if !matches!(self.view, View::Login | View::Otp) || self.qr.is_none() {
            return false;
        }
        if self.qr.as_ref().map(|s| s.poll_halted).unwrap_or(false) {
            return false;
        }
        if !matches!(self.login_work, LoginWork::Idle) {
            return false;
        }
        let due = match self.last_poll {
            None => true,
            Some(t) => t.elapsed() >= Duration::from_millis(800),
        };
        if !due {
            return false;
        }
        self.spawn_login_poll();
        false
    }

    fn spawn_login_poll(&mut self) {
        let Some(session) = self.qr.clone() else {
            return;
        };
        if session.poll_halted {
            return;
        }
        if session.expired() {
            self.status = "二维码已过期，请刷新".into();
            self.login_work = LoginWork::Idle;
            return;
        }
        let client = self.client.clone();
        let uid = session.uid.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let result = auth::poll_login(&client, &session).map_err(|e| e.to_string());
            let _ = tx.send(result);
        });
        self.last_poll = Some(Instant::now());
        self.login_work = LoginWork::Polling { uid, rx };
        eprintln!("tv6-weread: login poll started");
    }

    /// Apply any finished background login HTTP. Returns true if the UI changed.
    fn drain_login_work(&mut self) -> bool {
        match &self.login_work {
            LoginWork::Idle => false,
            LoginWork::Polling { .. } => self.drain_login_poll(),
            LoginWork::Completing { .. } => self.drain_login_complete(),
        }
    }

    fn drain_login_poll(&mut self) -> bool {
        let (uid, rx) = match std::mem::replace(&mut self.login_work, LoginWork::Idle) {
            LoginWork::Polling { uid, rx } => (uid, rx),
            other => {
                self.login_work = other;
                return false;
            }
        };
        let result = match rx.try_recv() {
            Ok(v) => v,
            Err(TryRecvError::Empty) => {
                self.login_work = LoginWork::Polling { uid, rx };
                return false;
            }
            Err(TryRecvError::Disconnected) => {
                self.status = "登录查询中断，将自动重试。".into();
                eprintln!("tv6-weread: login poll worker disconnected");
                return true;
            }
        };
        let (value, cookies) = match result {
            Ok(pair) => pair,
            Err(err) => {
                let lower = err.to_ascii_lowercase();
                if lower.contains("timed out") || lower.contains("timeout") {
                    if self.status != "等待扫码确认…" {
                        self.status = "等待扫码确认…".into();
                        eprintln!("tv6-weread: login poll timeout (still waiting)");
                        return true;
                    }
                    return false;
                }
                let kind = auth::classify_login_error(&err);
                self.status = friendly_login_status(&err);
                eprintln!("tv6-weread: login poll error kind={kind}");
                return true;
            }
        };
        // Ignore stale polls after the user refreshed the QR.
        if self.qr.as_ref().map(|s| s.uid.as_str()) != Some(uid.as_str()) {
            eprintln!("tv6-weread: ignoring stale login poll");
            return false;
        }
        if let Some(session) = self.qr.as_mut() {
            session.cookies = cookies.clone();
        }
        let event = auth::interpret_poll(&value);
        match &event {
            LoginEvent::Waiting => {
                eprintln!("tv6-weread: login waiting");
                if self.status != "等待扫码确认…" {
                    self.status = "等待扫码确认…".into();
                    return true;
                }
                false
            }
            LoginEvent::NeedOtp => {
                eprintln!("tv6-weread: login needs otp");
                self.view = View::Otp;
                self.status = "请输入手机上的验证码".into();
                true
            }
            LoginEvent::Expired => {
                eprintln!("tv6-weread: login qr expired");
                self.status = "二维码已过期，请刷新".into();
                true
            }
            LoginEvent::Failed(msg) => {
                eprintln!("tv6-weread: login failed");
                self.status = friendly_login_status(msg);
                true
            }
            LoginEvent::Succeeded { .. } => {
                eprintln!("tv6-weread: qr confirmed, completing login");
                self.status = "正在完成登录…".into();
                let client = self.client.clone();
                let store = self.store.clone();
                let (tx, rx) = mpsc::channel();
                thread::spawn(move || {
                    let result = auth::complete_login(&client, &store, &value, &cookies)
                        .map_err(|e| e.to_string());
                    let _ = tx.send(result);
                });
                self.login_work = LoginWork::Completing { uid, rx };
                true
            }
        }
    }

    fn drain_login_complete(&mut self) -> bool {
        let (uid, rx) = match std::mem::replace(&mut self.login_work, LoginWork::Idle) {
            LoginWork::Completing { uid, rx } => (uid, rx),
            other => {
                self.login_work = other;
                return false;
            }
        };
        let result = match rx.try_recv() {
            Ok(v) => v,
            Err(TryRecvError::Empty) => {
                self.login_work = LoginWork::Completing { uid, rx };
                return false;
            }
            Err(TryRecvError::Disconnected) => {
                self.status = friendly_login_status("complete worker disconnected");
                eprintln!("tv6-weread: complete_login worker disconnected");
                return true;
            }
        };
        match result {
            Ok(account) => {
                eprintln!("tv6-weread: login complete, loading shelf");
                self.account_name = account.name.clone();
                self.qr = None;
                self.view = View::Shelf;
                self.status = format!("已登录：{}，正在加载书架…", display_name(&account.name));
                if let Err(err) = self.load_shelf() {
                    self.status = format!(
                        "已登录，但书架加载失败：{}",
                        utf8_substr(&err.to_string(), 60)
                    );
                    eprintln!("tv6-weread: shelf load failed after login");
                }
                true
            }
            Err(err) => {
                if let Some(session) = self.qr.as_mut() {
                    session.poll_halted = true;
                }
                let kind = auth::classify_login_error(&err);
                self.status = friendly_login_status(&err);
                eprintln!("tv6-weread: complete_login failed kind={kind}");
                true
            }
        }
    }

    /// Load the remote bookshelf into `books`.
    pub fn load_shelf(&mut self) -> Result<(), AppError> {
        let data = self.client.get_shelf()?;
        self.books = parse_shelf(&data);
        self.shelf_page = self.shelf_page.min(self.shelf_pages().saturating_sub(1));
        // Always replace the "正在加载书架" sentence. The login-complete
        // status is "已登录：…，正在加载书架…", which does not start with
        // "正在", so a prefix check would leave the loading text on screen
        // even after a successful fetch.
        if self.books.is_empty() {
            self.status = "书架是空的".into();
        } else {
            self.status = format!("共 {} 本", self.books.len());
        }
        self.view = View::Shelf;
        eprintln!("tv6-weread: shelf loaded books={}", self.books.len());
        self.hydrate_and_fetch_covers();
        Ok(())
    }

    fn books_per_page(&self) -> usize {
        // Portrait 4-column grid under the compact status row, with a
        // reserved page-turn strip so capacity is stable.
        let metrics = &VISION6_METRICS;
        let content = metrics.content_rect(true, false);
        let header = metrics.status_row_height() + metrics.gap();
        let strip = metrics.touch_target_minimum() + metrics.gap();
        let avail = (content.height - header - strip).max(0);
        let (_, _, _, cols) = metrics.portrait_book_cell();
        metrics.portrait_book_rows(avail).saturating_mul(cols).max(1)
    }

    fn shelf_pages(&self) -> usize {
        let per = self.books_per_page();
        if self.books.is_empty() {
            1
        } else {
            (self.books.len() + per - 1) / per
        }
    }

    fn cover_cache(&self) -> Option<CoverCache> {
        let dir = self.store.lock().ok()?.data_dir.clone();
        Some(CoverCache::new(dir))
    }

    fn visible_books(&self) -> &[BookEntry] {
        let per = self.books_per_page();
        let start = self.shelf_page * per;
        self.books
            .get(start..self.books.len().min(start + per))
            .unwrap_or(&[])
    }

    fn hydrate_and_fetch_covers(&mut self) {
        let Some(cache) = self.cover_cache() else {
            return;
        };
        let mut cached = 0usize;
        for book in &self.books {
            let Some(url) = book.cover.as_deref() else {
                continue;
            };
            if self.covers.contains_key(&book.book_id) {
                continue;
            }
            if let Some(image) = cache.load(url).or_else(|| cache.thumbnail_from_cached(url)) {
                self.covers.insert(book.book_id.clone(), image);
                cached += 1;
            }
        }
        if cached > 0 {
            eprintln!("tv6-weread: cover cache hits={cached}");
        }
        self.start_cover_fetch();
    }

    fn start_cover_fetch(&mut self) {
        let Some(cache) = self.cover_cache() else {
            return;
        };
        let missing: Vec<(String, String)> = self
            .visible_books()
            .iter()
            .filter_map(|book| {
                if self.covers.contains_key(&book.book_id) {
                    return None;
                }
                book.cover
                    .as_ref()
                    .map(|url| (book.book_id.clone(), url.clone()))
            })
            .collect();
        if missing.is_empty() {
            return;
        }
        self.cover_generation = self.cover_generation.saturating_add(1);
        let generation = self.cover_generation;
        let client = self.client.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut ok = 0usize;
            let mut fail = 0usize;
            let mut cache_hits = 0usize;
            for (book_id, url) in missing {
                if let Some(image) = cache.load(&url).or_else(|| cache.thumbnail_from_cached(&url))
                {
                    cache_hits += 1;
                    if tx
                        .send(CoverEvent::Ready {
                            generation,
                            book_id,
                            image,
                        })
                        .is_err()
                    {
                        return;
                    }
                    continue;
                }
                match client.get_binary(&url, cover::MAX_IMAGE_BYTES) {
                    Ok(bytes) => match cache.store(&url, &bytes) {
                        Ok(image) => {
                            ok += 1;
                            if tx
                                .send(CoverEvent::Ready {
                                    generation,
                                    book_id,
                                    image,
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                        Err(_) => {
                            fail += 1;
                        }
                    },
                    Err(_) => {
                        fail += 1;
                    }
                }
            }
            let _ = cache.prune(cover::MAX_CACHE_BYTES);
            let _ = tx.send(CoverEvent::BatchDone {
                generation,
                ok,
                fail,
                cache_hits,
            });
        });
        self.cover_work = CoverWork::Fetching {
            generation,
            rx,
            done: false,
        };
    }

    /// Drain finished cover downloads. Returns true when the shelf should redraw.
    pub fn poll_covers(&mut self) -> bool {
        let (generation, rx, mut done) = match std::mem::replace(&mut self.cover_work, CoverWork::Idle)
        {
            CoverWork::Idle => return false,
            CoverWork::Fetching {
                generation,
                rx,
                done,
            } => (generation, rx, done),
        };
        let mut dirty = false;
        loop {
            match rx.try_recv() {
                Ok(CoverEvent::Ready {
                    generation: gen,
                    book_id,
                    image,
                }) => {
                    if gen == self.cover_generation {
                        self.covers.insert(book_id, image);
                        dirty = true;
                    }
                }
                Ok(CoverEvent::BatchDone {
                    generation: gen,
                    ok,
                    fail,
                    cache_hits,
                }) => {
                    done = true;
                    if gen == self.cover_generation {
                        eprintln!(
                            "tv6-weread: covers fetched ok={ok} fail={fail} cache={cache_hits}"
                        );
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    done = true;
                    break;
                }
            }
        }
        if !done {
            self.cover_work = CoverWork::Fetching {
                generation,
                rx,
                done,
            };
        } else {
            self.cover_work = CoverWork::Idle;
        }
        dirty
    }

    fn covers_pending(&self) -> bool {
        matches!(self.cover_work, CoverWork::Fetching { done: false, .. })
    }

    /// Block briefly so host previews can include fetched mock covers.
    pub fn wait_covers(&mut self, timeout: Duration) {
        let start = Instant::now();
        while self.covers_pending() && start.elapsed() < timeout {
            let _ = self.poll_covers();
            if self.covers_pending() {
                thread::sleep(Duration::from_millis(20));
            }
        }
        let _ = self.poll_covers();
    }

    /// Open `book_id`, using `choice` when both local and cloud progress exist.
    pub fn open_book(&mut self, book_id: &str, choice: ProgressChoice) -> Result<(), AppError> {
        let entry = self
            .books
            .iter()
            .find(|b| b.book_id == book_id)
            .cloned()
            .unwrap_or(BookEntry {
                book_id: book_id.to_string(),
                title: book_id.to_string(),
                author: String::new(),
                cover: None,
            });
        if is_mp_book(book_id) {
            self.status = "暂不支持公众号类型的书".into();
            return Err(AppError::new(self.status.clone()));
        }
        self.reader_chrome = false;
        self.status = format!("正在打开《{}》…", entry.title);
        let html = self.client.fetch_reader_html(book_id, None)?;
        let reader = extract_reader_state(&html);
        let catalog = self.client.fetch_chapter_infos(book_id)?;
        let _ = {
            let st = self.lock_store()?;
            st.save_catalog(book_id, &catalog)
        };
        let chapters = normalize_chapters(&catalog);
        if chapters.is_empty() {
            return Err(AppError::new("没有可用章节"));
        }
        let format = catalog_format(&catalog);
        let local = self.lock_store()?.load_local_progress(book_id)?;
        let cloud = cloud_progress(&self.client, book_id, &reader);
        if choice == ProgressChoice::Ask && choice_needs_prompt(&local, &cloud) {
            self.pending = Some(PendingOpen {
                book_id: entry.book_id,
                title: entry.title,
                author: entry.author,
                local,
                cloud,
            });
            self.view = View::Conflict;
            self.status = "本机进度与云端不一致".into();
            return Ok(());
        }
        let start = pick_start(&chapters, &local, &cloud, &reader, choice);
        self.pending = None;
        let mut open = OpenBook {
            book_id: entry.book_id,
            title: reader.title.clone().unwrap_or(entry.title),
            author: reader.author.clone().unwrap_or(entry.author),
            format,
            chapters,
            chapter_index: start.chapter_index,
            pages: Vec::new(),
            page: 0,
            reader,
            entered_at: Instant::now(),
            last_sync: None,
        };
        self.load_chapter_into(&mut open, start.chapter_index, start.offset)?;
        self.report_enter(&open)?;
        self.view = View::Reading;
        self.status = chapter_status(&open);
        eprintln!(
            "tv6-weread: book opened chapters={} pages={}",
            open.chapters.len(),
            open.pages.len()
        );
        self.open = Some(open);
        Ok(())
    }

    fn load_chapter_into(
        &self,
        open: &mut OpenBook,
        index: usize,
        offset: i64,
    ) -> Result<(), AppError> {
        if index >= open.chapters.len() {
            return Err(AppError::new("章节索引无效"));
        }
        let chapter = &open.chapters[index];
        let body = self.fetch_chapter_body(open, chapter)?;
        let css = if looks_like_txt_metadata(&body) || open.format == "txt" {
            String::new()
        } else {
            self.fetch_chapter_css(open, chapter)
        };
        let pages = if looks_like_txt_metadata(&body) || open.format == "txt" {
            let paragraphs = txt_to_paragraphs(&body);
            let blocks = paragraphs_to_blocks(&paragraphs, self.body_px());
            paginate_blocks(&blocks, &VISION6_METRICS)
        } else {
            let sheet = CssSheet::parse(&sanitize_book_css(&css));
            let blocks = html_to_blocks_at(&body, &sheet, &VISION6_METRICS, self.body_px());
            paginate_blocks(&blocks, &VISION6_METRICS)
        };
        let page = page_for_offset(&pages, offset);
        open.chapter_index = index;
        open.pages = pages;
        open.page = page;
        open.reader.chapter_uid = Some(chapter.chapter_uid.clone());
        open.reader.chapter_idx = Some(chapter.chapter_idx);
        open.reader.chapter_offset = Some(open.pages[page].start_offset as i64);
        Ok(())
    }

    fn fetch_chapter_body(&self, open: &OpenBook, chapter: &Chapter) -> Result<String, AppError> {
        {
            let st = self.lock_store()?;
            if let Some(cached) = st.load_chapter(&open.book_id, &chapter.chapter_uid)? {
                if !cached.is_empty() && !looks_like_stylesheet(&cached) {
                    return Ok(cached);
                }
                if looks_like_stylesheet(&cached) {
                    eprintln!("tv6-weread: ignoring cached stylesheet, refetching chapter");
                }
            }
        }
        let psvts = open
            .reader
            .psvts
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "0".into());
        let ct = unix_now();
        let r_squared = {
            let r = (rand_u64() % 9_000) + 100;
            r * r
        };
        // Content shards e_0/e_1/e_3 (and t_0) must use st=0. st=1 is only for
        // the e_2 stylesheet, which is not part of the reading-page text.
        let params = make_content_params(
            &open.book_id,
            &chapter.chapter_uid,
            &psvts,
            ct,
            r_squared,
            false,
        );
        let prefix = if open.format == "txt" { "t" } else { "e" };
        let fetch = |endpoint: &str| -> Result<String, AppError> {
            Ok(self
                .client
                .fetch_chapter_shard(&open.book_id, endpoint, &params)?)
        };
        let body = if prefix == "e" {
            let e0 = fetch("e_0")?;
            let e1 = fetch("e_1").unwrap_or_default();
            let e3 = fetch("e_3").unwrap_or_default();
            if e1.is_empty() && e3.is_empty() {
                decode_content_shard(&e0).map_err(AppError::new)?
            } else {
                decode_content_shards(&e0, &e1, &e3).map_err(AppError::new)?
            }
        } else {
            let t0 = fetch("t_0")?;
            decode_content_shard(&t0).map_err(AppError::new)?
        };
        self.lock_store()?
            .save_chapter(&open.book_id, &chapter.chapter_uid, &body)?;
        Ok(body)
    }

    /// Book-level stylesheet (e_2, st=1). Never shown as reading text.
    fn fetch_chapter_css(&self, open: &OpenBook, chapter: &Chapter) -> String {
        {
            let st = match self.lock_store() {
                Ok(s) => s,
                Err(_) => return String::new(),
            };
            if let Ok(Some(cached)) = st.load_book_css(&open.book_id) {
                if !cached.is_empty() && !cached.contains('<') && !looks_like_txt_metadata(&cached)
                {
                    return cached;
                }
            }
        }
        let psvts = open
            .reader
            .psvts
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "0".into());
        let ct = unix_now();
        let r_squared = {
            let r = (rand_u64() % 9_000) + 100;
            r * r
        };
        let params = make_content_params(
            &open.book_id,
            &chapter.chapter_uid,
            &psvts,
            ct,
            r_squared,
            true,
        );
        let raw = match self
            .client
            .fetch_chapter_shard(&open.book_id, "e_2", &params)
        {
            Ok(s) => s,
            Err(err) => {
                eprintln!("tv6-weread: e_2 stylesheet fetch failed: {err}");
                return String::new();
            }
        };
        let decoded = match decode_content_shard(&raw) {
            Ok(s) => s,
            Err(err) => {
                eprintln!("tv6-weread: e_2 stylesheet decode failed: {err}");
                return String::new();
            }
        };
        if looks_like_txt_metadata(&decoded) || decoded.trim_start().starts_with('<') {
            eprintln!("tv6-weread: e_2 did not look like a stylesheet; ignoring");
            return String::new();
        }
        let css = sanitize_book_css(&decoded);
        if let Ok(st) = self.lock_store() {
            let _ = st.save_book_css(&open.book_id, &css);
        }
        css
    }

    fn report_enter(&self, open: &OpenBook) -> Result<(), AppError> {
        let (uid, idx, offset, summary, progress) = position_of(open);
        let now = unix_now();
        let psvts = open.reader.psvts.as_deref().unwrap_or("0");
        let payload = make_enter_read_payload(
            &open.book_id,
            uid,
            idx,
            offset,
            &summary,
            progress,
            now,
            psvts,
            open.reader.pclts.as_deref(),
            USER_AGENT,
        );
        let referer = crate::protocol::reader_url(&open.book_id, uid);
        let _ = self.client.report_read(&payload, &referer);
        save_local_progress(
            &self.store,
            &open.book_id,
            uid,
            idx,
            offset,
            &summary,
            progress,
            open.page,
        )?;
        Ok(())
    }

    /// Upload the current reading position and keep a local copy.
    pub fn sync_progress(&mut self) -> Result<(), AppError> {
        let Some(open) = self.open.as_ref() else {
            return Err(AppError::new("没有打开的书"));
        };
        let book_id = open.book_id.clone();
        let page = open.page;
        let token = open.reader.token.clone();
        let psvts = open.reader.psvts.clone().unwrap_or_else(|| "0".into());
        let pclts = open.reader.pclts.clone();
        let elapsed = open.entered_at.elapsed().as_secs() as i64;
        let (uid, idx, offset, summary, progress) = {
            let (uid, idx, offset, summary, progress) = position_of(open);
            (uid.map(|s| s.to_string()), idx, offset, summary, progress)
        };
        let now = unix_now();
        let ts_ms = unix_ms();
        let rn = (rand_u64() % 1_000) + 1;
        let payload = make_read_payload(
            &book_id,
            uid.as_deref(),
            idx,
            offset,
            &summary,
            progress,
            now,
            &psvts,
            pclts.as_deref(),
            USER_AGENT,
            elapsed,
            ts_ms,
            rn,
            token.as_deref(),
        );
        let referer = crate::protocol::reader_url(&book_id, uid.as_deref());
        self.client.report_read(&payload, &referer)?;
        save_local_progress(
            &self.store,
            &book_id,
            uid.as_deref(),
            idx,
            offset,
            &summary,
            progress,
            page,
        )?;
        if let Some(open) = self.open.as_mut() {
            open.last_sync = Some(Instant::now());
            open.reader.chapter_offset = Some(offset);
            open.reader.progress = Some(progress);
            open.reader.summary = Some(summary.clone());
            self.status = format!("进度已同步 · {}", chapter_status(open));
        }
        Ok(())
    }

    /// Turn the current page by `delta` pages. Crossing a chapter boundary
    /// loads the neighbouring chapter.
    pub fn turn_page(&mut self, delta: i32) -> Result<(), AppError> {
        self.reader_chrome = false;
        let mut open = self.open.take().ok_or_else(|| AppError::new("没有打开的书"))?;
        let result = (|| {
            if open.pages.is_empty() {
                return Ok(());
            }
            let next = open.page as i32 + delta;
            if next >= 0 && (next as usize) < open.pages.len() {
                open.page = next as usize;
                self.status = chapter_status(&open);
                return Ok(());
            }
            if next < 0 {
                if open.chapter_index == 0 {
                    self.status = "已经是第一页".into();
                    return Ok(());
                }
                let idx = open.chapter_index - 1;
                self.load_chapter_into(&mut open, idx, i64::MAX)?;
                if let Some(last) = open.pages.len().checked_sub(1) {
                    open.page = last;
                }
                self.status = chapter_status(&open);
                return Ok(());
            }
            if open.chapter_index + 1 >= open.chapters.len() {
                self.status = "已经是最后一页".into();
                return Ok(());
            }
            let idx = open.chapter_index + 1;
            self.load_chapter_into(&mut open, idx, 0)?;
            self.status = chapter_status(&open);
            Ok(())
        })();
        self.open = Some(open);
        result
    }

    /// Jump to a neighbouring chapter.
    pub fn turn_chapter(&mut self, delta: i32) -> Result<(), AppError> {
        self.reader_chrome = false;
        let mut open = self.open.take().ok_or_else(|| AppError::new("没有打开的书"))?;
        let result = (|| {
            let next = open.chapter_index as i32 + delta;
            if next < 0 {
                self.status = "已经是第一章".into();
                return Ok(());
            }
            if (next as usize) >= open.chapters.len() {
                self.status = "已经是最后一章".into();
                return Ok(());
            }
            self.load_chapter_into(&mut open, next as usize, 0)?;
            self.status = chapter_status(&open);
            Ok(())
        })();
        self.open = Some(open);
        result
    }

    /// Close the book (syncing first) and return to the shelf.
    pub fn close_book(&mut self) -> Result<(), AppError> {
        if self.open.is_some() {
            if let Err(err) = self.sync_progress() {
                self.status = format!("返回书架（同步失败：{err}）");
            }
        }
        self.open = None;
        self.pending = None;
        self.view = View::Shelf;
        if self.status.is_empty() || self.status.contains("同步") {
            self.status = format!("共 {} 本", self.books.len());
        }
        Ok(())
    }

    /// Drop the local session and return to QR login.
    pub fn logout(&mut self) -> Result<(), AppError> {
        self.open = None;
        self.pending = None;
        self.books.clear();
        self.covers.clear();
        self.cover_generation = self.cover_generation.saturating_add(1);
        self.cover_work = CoverWork::Idle;
        self.account_name.clear();
        {
            let mut st = self.lock_store()?;
            st.clear_account()?;
        }
        self.start_login()
    }

    fn otp_push(&mut self, ch: char) {
        if let Some(session) = self.qr.as_mut() {
            if session.otp.len() < 8 {
                session.otp.push(ch);
            }
        }
    }

    fn otp_pop(&mut self) {
        if let Some(session) = self.qr.as_mut() {
            session.otp.pop();
        }
    }

    /// Handle a UI action id.
    pub fn handle(&mut self, action: &str) -> Result<(), AppError> {
        match action {
            "login.refresh" => self.start_login(),
            "login.poll" => {
                if self.qr.as_ref().map(|s| s.poll_halted).unwrap_or(false) {
                    self.status = "请先刷新二维码再试。".into();
                    return Ok(());
                }
                self.status = "正在检查登录状态…".into();
                self.last_poll = None;
                if matches!(self.login_work, LoginWork::Idle) {
                    self.spawn_login_poll();
                }
                Ok(())
            }
            "otp.backspace" => {
                self.otp_pop();
                Ok(())
            }
            "otp.submit" => {
                self.status = "正在校验验证码…".into();
                self.last_poll = None;
                if matches!(self.login_work, LoginWork::Idle) {
                    self.spawn_login_poll();
                }
                Ok(())
            }
            "otp.cancel" => self.start_login(),
            "shelf.refresh" => {
                self.status = "正在刷新书架…".into();
                self.load_shelf()
            }
            "shelf.logout" => {
                self.view = View::LogoutConfirm;
                self.status = "请确认是否退出登录".into();
                Ok(())
            }
            "app.back" => {
                // Return to the waiting launcher. Do not clear the session.
                eprintln!("tv6-weread: returning to launcher");
                self.exiting = true;
                Ok(())
            }
            "logout.cancel" => {
                self.view = View::Shelf;
                self.status = format!("共 {} 本", self.books.len());
                Ok(())
            }
            "logout.confirm" => self.logout(),
            "shelf.prev" => {
                if self.shelf_page > 0 {
                    self.shelf_page -= 1;
                    self.hydrate_and_fetch_covers();
                }
                Ok(())
            }
            "shelf.next" => {
                if self.shelf_page + 1 < self.shelf_pages() {
                    self.shelf_page += 1;
                    self.hydrate_and_fetch_covers();
                }
                Ok(())
            }
            "read.prev" => self.turn_page(-1),
            "read.next" => self.turn_page(1),
            "read.ch_prev" => self.turn_chapter(-1),
            "read.ch_next" => self.turn_chapter(1),
            "read.sync" => self.sync_progress(),
            "read.back" => self.close_book(),
            "read.chrome" => {
                if self.view == View::Reading {
                    self.reader_chrome = !self.reader_chrome;
                }
                Ok(())
            }
            "read.fonts" => {
                self.font_page = 0;
                self.view = View::Fonts;
                Ok(())
            }
            "read.font.back" => {
                self.view = View::Reading;
                self.reader_chrome = true;
                Ok(())
            }
            "read.font.prev" => {
                if self.font_page > 0 {
                    self.font_page -= 1;
                }
                Ok(())
            }
            "read.font.next" => {
                let pages = self.font_pages();
                if self.font_page + 1 < pages {
                    self.font_page += 1;
                }
                Ok(())
            }
            "read.size_down" => self.change_body_pt(-1.0),
            "read.size_up" => self.change_body_pt(1.0),
            "conflict.local" => self.resolve_conflict(ProgressChoice::Local),
            "conflict.cloud" => self.resolve_conflict(ProgressChoice::Cloud),
            "conflict.cancel" => {
                self.pending = None;
                self.view = View::Shelf;
                self.status = "已取消打开".into();
                Ok(())
            }
            other if other.starts_with("otp.") => {
                if let Some(ch) = other.strip_prefix("otp.").and_then(|s| s.chars().next()) {
                    if ch.is_ascii_digit() {
                        self.otp_push(ch);
                    }
                }
                Ok(())
            }
            other if other.starts_with("shelf.open.") => {
                let id = &other["shelf.open.".len()..];
                self.open_book(id, ProgressChoice::Ask)
            }
            other if let Some(rest) = other.strip_prefix("read.font.") => {
                match rest.parse::<usize>() {
                    Ok(idx) => self.select_font(idx),
                    Err(_) => Ok(()),
                }
            }
            other => {
                self.status = format!("未知操作: {other}");
                Ok(())
            }
        }
    }

    fn resolve_conflict(&mut self, choice: ProgressChoice) -> Result<(), AppError> {
        let Some(pending) = self.pending.take() else {
            self.view = View::Shelf;
            return Ok(());
        };
        self.open_book(&pending.book_id, choice)
    }

    /// Build the declarative screen for the current view.
    pub fn screen(&self) -> Screen {
        match self.view {
            View::Login => self.login_screen(),
            View::Otp => self.otp_screen(),
            View::Shelf => self.shelf_screen(),
            View::Reading => self.reading_screen(),
            View::Fonts => self.font_screen(),
            View::Conflict => self.conflict_screen(),
            View::LogoutConfirm => self.logout_confirm_screen(),
        }
    }

    fn login_screen(&self) -> Screen {
        // Lots of log_block lines so the layout fills down to the reserved
        // button strip; the QR is then painted only in that middle slot.
        let spacer: Vec<&str> = std::iter::repeat(" ").take(24).collect();
        ScreenBuilder::new("weread-login")
            .top_bar("微信读书")
            .heading("用微信扫码登录")
            .text(&self.status)
            .log_block(spacer)
            .button_row([
                ("login.refresh", "刷新二维码"),
                ("login.poll", "检查登录状态"),
                ("app.back", "返回启动器"),
            ])
            .build()
    }

    fn otp_screen(&self) -> Screen {
        let code = self.qr.as_ref().map(|s| s.otp.as_str()).unwrap_or("");
        let shown = if code.is_empty() {
            "验证码：_".to_string()
        } else {
            format!("验证码：{code}")
        };
        ScreenBuilder::new("weread-otp")
            .top_bar("微信读书")
            .heading("输入验证码")
            .text(&self.status)
            .text(shown)
            .button_grid(
                3,
                [
                    ("otp.1", "1"),
                    ("otp.2", "2"),
                    ("otp.3", "3"),
                    ("otp.4", "4"),
                    ("otp.5", "5"),
                    ("otp.6", "6"),
                    ("otp.7", "7"),
                    ("otp.8", "8"),
                    ("otp.9", "9"),
                    ("otp.backspace", "删除"),
                    ("otp.0", "0"),
                    ("otp.submit", "确定"),
                ],
            )
            .button("otp.cancel", "重新扫码")
            .build()
    }

    fn shelf_screen(&self) -> Screen {
        let mut b = ScreenBuilder::new("weread-shelf")
            .top_bar_with_leading_actions(
                shelf_heading(&self.account_name),
                [("shelf.logout", "退出登录")],
                [("shelf.refresh", "刷新"), ("app.back", "返回启动器")],
            )
            .status_row(&self.status);
        let per = self.books_per_page();
        let start = self.shelf_page * per;
        let page_books = self
            .books
            .get(start..self.books.len().min(start + per))
            .unwrap_or(&[]);
        if page_books.is_empty() {
            b = b.text("书架上还没有书。");
        } else {
            let tiles: Vec<(String, String, Glyph, Box<dyn FnOnce(tv6_ui::Tile) -> tv6_ui::Tile>)> =
                page_books
                    .iter()
                    .map(|book| {
                        let action = format!("shelf.open.{}", book.book_id);
                        // Renderer clips to the title band; keep a generous cap.
                        let label = utf8_substr(&book.title, 24);
                        let cover = self.covers.get(&book.book_id).cloned();
                        (
                            action,
                            label,
                            Glyph::Book,
                            Box::new(move |tile: tv6_ui::Tile| {
                                if let Some(image) = cover {
                                    tile.with_image(image)
                                } else {
                                    tile
                                }
                            })
                                as Box<dyn FnOnce(tv6_ui::Tile) -> tv6_ui::Tile>,
                        )
                    })
                    .collect();
            b = b.tile_grid_with(TileShape::Portrait, tiles);
        }
        let pages = self.shelf_pages() as u16;
        let page = (self.shelf_page as u16) + 1;
        if pages > 1 {
            b = b.page_turns("shelf.prev", "shelf.next").page_position(page, pages);
        }
        b.build()
    }

    fn reading_screen(&self) -> Screen {
        let Some(open) = self.open.as_ref() else {
            return ScreenBuilder::new("weread-reading")
                .top_bar("微信读书")
                .text("没有打开的书")
                .button("read.back", "返回书架")
                .build();
        };
        let page_content = open.pages.get(open.page);
        let styled = page_content
            .map(|p| p.styled.clone())
            .filter(|s| !s.is_empty());
        let lines = page_content
            .map(|p| p.lines.clone())
            .unwrap_or_else(|| vec!["（空白页）".into()]);
        let body = |builder: ScreenBuilder| match styled.clone() {
            Some(styled) => builder.rich_block_from_start(styled),
            None => builder.log_block_from_start(lines.clone()),
        };
        if !self.reader_chrome {
            // Full-screen body. Chapter names that belong to the book HTML
            // still appear here; no extra heading or status copy.
            return body(ScreenBuilder::new("weread-reading")).build();
        }
        let page = (open.page + 1) as u16;
        let pages = open.pages.len().max(1) as u16;
        let top = if reading_notice(&self.status) {
            utf8_substr(&format!("{}  {}", open.title, self.status), 28)
        } else {
            utf8_substr(&open.title, 20)
        };
        let pt = self.body_pt.round() as i32;
        body(ScreenBuilder::new("weread-reading").top_bar(top))
            .page_position(page, pages)
            .block_row("read.fonts", "字体", &self.font_label)
            .block_stepper("read.size_up", "字号", format!("{pt} 磅"))
            .button_row([("read.size_down", "小一号"), ("read.size_up", "大一号")])
            .button_row([("read.ch_prev", "上一章"), ("read.ch_next", "下一章")])
            .button_row([("read.sync", "同步进度"), ("read.back", "返回书架")])
            .build()
    }

    fn font_screen(&self) -> Screen {
        let choices = &self.font_choices;
        let pages = self.font_pages().max(1);
        let page = self.font_page.min(pages - 1);
        let start = page * crate::fonts::FONT_PAGE_SIZE;
        let end = (start + crate::fonts::FONT_PAGE_SIZE).min(choices.len());
        let mut b = ScreenBuilder::new("weread-fonts")
            .top_bar("选择字体")
            .text(format!("当前：{}", self.font_label));
        for (offset, choice) in choices[start..end].iter().enumerate() {
            let idx = start + offset;
            let mark = if choice.path == self.font_path {
                "当前"
            } else {
                ""
            };
            b = b.block_row(format!("read.font.{idx}"), &choice.label, mark);
        }
        if pages > 1 {
            b = b
                .page_turns("read.font.prev", "read.font.next")
                .page_position((page as u16) + 1, pages as u16);
        }
        b.button("read.font.back", "返回").build()
    }

    fn conflict_screen(&self) -> Screen {
        let (title, author, local, cloud) = match self.pending.as_ref() {
            Some(p) => (
                p.title.as_str(),
                p.author.as_str(),
                describe_progress(p.local.as_ref()),
                describe_progress(p.cloud.as_ref()),
            ),
            None => ("这本书", "", "（无）".into(), "（无）".into()),
        };
        let heading = if author.is_empty() {
            format!("《{title}》")
        } else {
            format!("《{title}》 · {author}")
        };
        ScreenBuilder::new("weread-conflict")
            .top_bar("微信读书")
            .heading("阅读进度不一致")
            .text(heading)
            .text(&self.status)
            .text(format!("本机：{local}"))
            .text(format!("云端：{cloud}"))
            .button("conflict.local", "使用本机进度")
            .button("conflict.cloud", "使用云端进度")
            .button("conflict.cancel", "取消")
            .build()
    }

    fn logout_confirm_screen(&self) -> Screen {
        // Full-screen confirm (same stacked-button style as the progress
        // conflict view). Shelf tiles and the bottom「刷新 / 退出登录」row
        // are not in this layout, so they cannot be hit through the dialog.
        ScreenBuilder::new("weread-logout-confirm")
            .top_bar("微信读书")
            .heading("确定退出登录？")
            .text("退出后需要重新扫码登录。")
            .button("logout.cancel", "取消")
            .button("logout.confirm", "确定退出")
            .build()
    }

    /// Render the current view, overlaying a QR code on the login screen.
    pub fn render_surface(&self) -> tv6_ui::Surface {
        let screen = self.screen();
        let mut surface = render(&screen, &VISION6_METRICS);
        if self.view == View::Login {
            if let Some(session) = self.qr.as_ref() {
                let layout = screen.layout(&VISION6_METRICS);
                let (top, bottom) = login_qr_band(&layout);
                blit_qr(&mut surface, &session.qr, top, bottom);
            }
        }
        surface
    }

    fn body_px(&self) -> f32 {
        crate::typography::body_px_from_points(&VISION6_METRICS, self.body_pt)
    }

    fn font_pages(&self) -> usize {
        self.font_choices
            .len()
            .div_ceil(crate::fonts::FONT_PAGE_SIZE)
            .max(1)
    }

    /// Apply a saved face. A missing file falls back to the built-in faces
    /// without rewriting settings, so an unmounted font directory can recover.
    fn install_reading_font(&mut self) {
        if self.font_path.is_empty() {
            return;
        }
        if tv6_ui::set_reading_font(Some(Path::new(&self.font_path))).is_err() {
            self.font_path.clear();
            self.font_label = "默认".into();
            let _ = tv6_ui::set_reading_font(None);
        }
    }

    fn persist_reading_prefs(&self) -> Result<(), AppError> {
        let mut st = self.lock_store()?;
        st.settings.reading_font_path = self.font_path.clone();
        st.settings.reading_body_pt = if (self.body_pt - crate::fonts::DEFAULT_BODY_PT).abs() < 0.01
        {
            0.0
        } else {
            self.body_pt
        };
        st.save()
            .map_err(|err| AppError::new(format!("无法保存阅读设置：{err}")))
    }

    fn reflow_open(&mut self) -> Result<(), AppError> {
        let Some(mut open) = self.open.take() else {
            return Ok(());
        };
        let index = open.chapter_index;
        let offset = open
            .pages
            .get(open.page)
            .map(|page| page.start_offset as i64)
            .unwrap_or(0);
        let result = self.load_chapter_into(&mut open, index, offset);
        self.open = Some(open);
        result
    }

    fn change_body_pt(&mut self, delta: f32) -> Result<(), AppError> {
        let next = crate::fonts::step_body_pt(self.body_pt, delta);
        if (next - self.body_pt).abs() < 0.01 {
            return Ok(());
        }
        let previous = self.body_pt;
        self.body_pt = next;
        // Reflow before saving: if the chapter cannot be repaginated, roll the
        // size back so the stored value never disagrees with the screen.
        if let Err(err) = self.reflow_open() {
            self.body_pt = previous;
            return Err(err);
        }
        self.reader_chrome = true;
        // A save failure leaves the new size applied and visible; only the
        // error reaches the status line.
        self.persist_reading_prefs()
    }

    fn select_font(&mut self, idx: usize) -> Result<(), AppError> {
        let Some(choice) = self.font_choices.get(idx).cloned() else {
            return Ok(());
        };
        let crate::fonts::FontChoice { label, path } = choice;
        if let Err(err) = set_reading_face(&path) {
            self.status = err;
            self.view = View::Reading;
            self.reader_chrome = true;
            return Ok(());
        }
        let old_path = std::mem::replace(&mut self.font_path, path);
        let old_label = std::mem::replace(&mut self.font_label, label);
        if let Err(err) = self.reflow_open() {
            // The old face and labels still match the pages already on screen.
            let _ = set_reading_face(&old_path);
            self.font_path = old_path;
            self.font_label = old_label;
            self.view = View::Reading;
            self.reader_chrome = true;
            return Err(err);
        }
        self.view = View::Reading;
        self.reader_chrome = true;
        self.persist_reading_prefs()
    }

    /// Hit-test a tap against the current screen.
    pub fn hit(&self, x: i32, y: i32) -> Option<ActionId> {
        let layout = self.screen().layout(&VISION6_METRICS);
        if self.view == View::Reading && self.open.is_some() {
            // Controls win when the menu is visible (buttons, page arrows).
            if self.reader_chrome {
                if let Some(action) = hit_test(&layout, x, y) {
                    return Some(action);
                }
            }
            return Some(ActionId::from(reading_tap_zone(x, VISION6_METRICS.width)));
        }
        hit_test(&layout, x, y)
    }
}


/// Vertical range (exclusive of chrome and buttons) used to paint the login QR.
fn login_qr_band(layout: &Layout) -> (i32, i32) {
    let gap = VISION6_METRICS.gap();
    let mut chrome_bottom = VISION6_METRICS.top_bar_height();
    let mut saw_status = false;
    let mut button_top = VISION6_METRICS.height - VISION6_METRICS.margin();
    for node in &layout.nodes {
        match &node.kind {
            LayoutKind::TopBar | LayoutKind::Heading => {
                chrome_bottom = chrome_bottom.max(node.rect.bottom());
            }
            LayoutKind::Text if !saw_status => {
                chrome_bottom = chrome_bottom.max(node.rect.bottom());
                saw_status = true;
            }
            LayoutKind::Button(_) => {
                button_top = button_top.min(node.rect.y);
            }
            _ => {}
        }
    }
    let top = chrome_bottom + gap * 2;
    let bottom = (button_top - gap * 2).max(top + 64);
    (top, bottom)
}

/// Linux evdev codes for the Vision 6 page buttons.
///
/// gpio-keys emits `KEY_UP` / `KEY_DOWN`. The other codes are the same set
/// Plato treats as backward / forward (page up/down, left/right, volume,
/// Kobo backward/forward).
const KEY_UP: u16 = 103;
const KEY_PAGEUP: u16 = 104;
const KEY_LEFT: u16 = 105;
const KEY_RIGHT: u16 = 106;
const KEY_DOWN: u16 = 108;
const KEY_PAGEDOWN: u16 = 109;
const KEY_VOLUMEDOWN: u16 = 114;
const KEY_VOLUMEUP: u16 = 115;
const KEY_BACKWARD: u16 = 193;
const KEY_FORWARD: u16 = 194;

/// Hold at least this long, then release, to change chapter instead of page.
/// Same threshold as Plato `HOLD_DELAY_SHORT`.
const KEY_HOLD_CHAPTER: Duration = Duration::from_millis(666);

#[derive(Clone, Copy)]
enum PageDir {
    Backward,
    Forward,
}

fn page_dir(code: u16) -> Option<PageDir> {
    match code {
        KEY_UP | KEY_PAGEUP | KEY_LEFT | KEY_VOLUMEDOWN | KEY_BACKWARD => {
            Some(PageDir::Backward)
        }
        KEY_DOWN | KEY_PAGEDOWN | KEY_RIGHT | KEY_VOLUMEUP | KEY_FORWARD => {
            Some(PageDir::Forward)
        }
        _ => None,
    }
}

/// Action for a page-button release. `held` is the time since the matching press.
///
/// Reading: a short press turns one page, a hold changes chapter. The shelf
/// uses either press to change shelf page. Other views ignore these keys.
/// `KEY_POWER` is not handled here.
fn set_reading_face(path: &str) -> Result<(), String> {
    if path.is_empty() {
        tv6_ui::set_reading_font(None)
    } else {
        tv6_ui::set_reading_font(Some(Path::new(path)))
    }
}

fn font_label_for(path: &str) -> String {
    if path.is_empty() {
        return "默认".into();
    }
    Path::new(path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("字体")
        .to_string()
}

fn page_key_action(view: View, code: u16, held: Duration) -> Option<&'static str> {
    let dir = page_dir(code)?;
    let long = held >= KEY_HOLD_CHAPTER;
    match (view, dir, long) {
        (View::Reading, PageDir::Backward, false) => Some("read.prev"),
        (View::Reading, PageDir::Forward, false) => Some("read.next"),
        (View::Reading, PageDir::Backward, true) => Some("read.ch_prev"),
        (View::Reading, PageDir::Forward, true) => Some("read.ch_next"),
        (View::Fonts, PageDir::Backward, _) => Some("read.font.prev"),
        (View::Fonts, PageDir::Forward, _) => Some("read.font.next"),
        (View::Shelf, PageDir::Backward, _) => Some("shelf.prev"),
        (View::Shelf, PageDir::Forward, _) => Some("shelf.next"),
        _ => None,
    }
}

struct HeldPageKey {
    code: u16,
    at: Instant,
}

/// Present the current view and dispatch input until the HAL asks to quit.
///
/// The device HAL uses Plato's schedule: partial GLR16, with a full GC16
/// every 8 frames. Identical buffers are skipped so a waiting QR poll does
/// not refresh. Taps are debounced so repeated evdev "finger up" reports
/// cannot keep redrawing the shelf.
pub fn run<H: Hal>(mut app: App, mut hal: H) -> Result<(), AppError> {
    let mut dirty = true;
    let mut last_pixels: Option<Vec<u8>> = None;
    let mut last_tap_at: Option<Instant> = None;
    let mut held_key: Option<HeldPageKey> = None;
    const TAP_DEBOUNCE: Duration = Duration::from_millis(400);
    loop {
        // Paint first, then poll. The WeRead login long-poll can block for
        // seconds; doing it before the first present leaves the panel blank.
        if dirty {
            let surface = app.render_surface();
            let unchanged = last_pixels
                .as_ref()
                .is_some_and(|prev| prev.as_slice() == surface.pixels.as_slice());
            if unchanged {
                dirty = false;
            } else {
                hal.present(&surface)
                    .map_err(|e| AppError::new(e.to_string()))?;
                last_pixels = Some(surface.pixels.clone());
                dirty = false;
            }
        }
        if app.maybe_auto_poll() {
            dirty = true;
        }
        if app.poll_covers() {
            dirty = true;
        }
        match hal.poll_input().map_err(|e| AppError::new(e.to_string()))? {
            Some(InputEvent::Quit) => return Ok(()),
            Some(InputEvent::Key { code, status }) => {
                // Power / idle sleep stay with the launcher when it owns the
                // panel. This client does not suspend on KEY_POWER.
                match status {
                    KeyStatus::Pressed => {
                        if page_dir(code).is_some() {
                            held_key = Some(HeldPageKey {
                                code,
                                at: Instant::now(),
                            });
                        }
                    }
                    KeyStatus::Repeated => {}
                    KeyStatus::Released => {
                        let Some(press) = held_key.as_ref() else {
                            continue;
                        };
                        if press.code != code {
                            continue;
                        }
                        let held_for = press.at.elapsed();
                        held_key = None;
                        let Some(action) = page_key_action(app.view, code, held_for) else {
                            continue;
                        };
                        eprintln!(
                            "tv6-weread: key {code} held {}ms -> {action}",
                            held_for.as_millis()
                        );
                        if let Err(err) = app.handle(action) {
                            app.status = friendly_login_status(&err.to_string());
                        }
                        if app.exiting {
                            return Ok(());
                        }
                        dirty = true;
                    }
                }
            }
            Some(InputEvent::Tap { x, y }) => {
                if last_tap_at.is_some_and(|t| t.elapsed() < TAP_DEBOUNCE) {
                    continue;
                }
                if let Some(action) = app.hit(x, y) {
                    eprintln!("tv6-weread: tap {x},{y} -> {}", action.as_str());
                    last_tap_at = Some(Instant::now());
                    if let Err(err) = app.handle(action.as_str()) {
                        app.status = friendly_login_status(&err.to_string());
                    }
                    if app.exiting {
                        return Ok(());
                    }
                    dirty = true;
                } else {
                    eprintln!("tv6-weread: tap {x},{y} -> (no control)");
                }
            }
            None => thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Walk the mock main path and write PPM preview frames under `out_dir`.
pub fn write_previews(
    out_dir: impl AsRef<Path>,
    data_dir: impl AsRef<Path>,
    mock_endpoint: Option<String>,
) -> Result<Vec<PathBuf>, AppError> {
    let out_dir = out_dir.as_ref();
    std::fs::create_dir_all(out_dir)?;
    let _server;
    let endpoint = match mock_endpoint {
        Some(e) => e,
        None => {
            let server = crate::mock::MockServer::start()?;
            let e = server.endpoint();
            _server = server;
            e
        }
    };
    let mut store = Store::open(data_dir.as_ref())?;
    store.settings.mock_endpoint = Some(endpoint);
    // Fresh session for a reproducible preview.
    store.clear_account()?;
    store.save()?;
    let mut app = App::new(Arc::new(Mutex::new(store)))?;
    if app.qr.is_none() {
        app.start_login()?;
    }
    let mut written = Vec::new();
    written.push(write_frame(out_dir, "weread-login", &app)?);

    let mut ok = false;
    for _ in 0..8 {
        match app.poll_login() {
            Ok(LoginEvent::Succeeded { .. }) | Ok(_) if app.view == View::Shelf => {
                ok = true;
                break;
            }
            Ok(LoginEvent::Failed(msg)) => return Err(AppError::new(msg)),
            Ok(_) => {}
            Err(err) => return Err(err),
        }
    }
    if !ok || app.view != View::Shelf {
        return Err(AppError::new("mock 登录未完成"));
    }
    app.wait_covers(Duration::from_secs(3));
    written.push(write_frame(out_dir, "weread-shelf", &app)?);
    written.push(write_frame(out_dir, "weread-shelf-v2", &app)?);
    app.handle("shelf.logout")?;
    written.push(write_frame(out_dir, "weread-logout-confirm", &app)?);
    app.handle("logout.cancel")?;

    let book_id = app
        .books
        .first()
        .map(|b| b.book_id.clone())
        .ok_or_else(|| AppError::new("mock 书架为空"))?;
    app.open_book(&book_id, ProgressChoice::Cloud)?;
    // Default: menu hidden, chapter start, full-screen body.
    written.push(write_frame(out_dir, "weread-reader", &app)?);
    written.push(write_frame(out_dir, "weread-reader-clean", &app)?);
    app.handle("read.chrome")?;
    written.push(write_frame(out_dir, "weread-reader-chrome", &app)?);
    app.handle("read.chrome")?;
    let _ = app.turn_page(1);
    written.push(write_frame(out_dir, "weread-reader-2", &app)?);
    // Rewind to the chapter start so typography contrast (title vs body,
    // quotation / kaiti) is visible on the first page.
    if let Some(open) = app.open.as_mut() {
        open.page = 0;
    }
    app.reader_chrome = false;
    written.push(write_frame(out_dir, "weread-reader-css", &app)?);
    written.extend(write_fixture_previews(out_dir)?);
    let _ = app.sync_progress();
    Ok(written)
}

/// Extra typography frames from a fixture (and a sanitized on-disk chapter if present).
fn write_fixture_previews(out_dir: &Path) -> Result<Vec<PathBuf>, AppError> {
    use crate::typography::wrap_blocks;
    let mut written = Vec::new();
    let metrics = &VISION6_METRICS;
    let (html, css) = typography_preview_sources();
    let sheet = CssSheet::parse(&sanitize_book_css(&css));
    let blocks = html_to_blocks(&html, &sheet, metrics);
    let lines = wrap_blocks(&blocks, crate::typography::reading_wrap_width(metrics), metrics);
    if lines.is_empty() {
        return Ok(written);
    }
    let avail = tv6_ui::reading_body_avail_immersive(metrics);
    // First page: title + poetry + start of body.
    let mut page1 = Vec::new();
    let mut h = 0i32;
    for line in &lines {
        if h + line.height > avail && !page1.is_empty() {
            break;
        }
        h += line.height;
        page1.push(line.clone());
    }
    written.push(write_rich_frame(out_dir, "weread-reader-css-quote", page1)?);
    Ok(written)
}

fn typography_preview_sources() -> (String, String) {
    let chapter = PathBuf::from("/tmp/weread-preview-chapter.xhtml");
    let css_path = PathBuf::from("/tmp/weread-book.css");
    let html = std::fs::read_to_string(&chapter).ok().filter(|s| s.contains('<'));
    let css = std::fs::read_to_string(&css_path).ok().filter(|s| s.contains('{') && !s.contains("bookId"));
    match (html, css) {
        (Some(h), Some(c)) => (h, c),
        (Some(h), None) => (h, typography_preview_css().into()),
        _ => (typography_preview_html().into(), typography_preview_css().into()),
    }
}

fn typography_preview_css() -> &'static str {
    r#"
    .secondTitle, .secondTitle1 { font-size: 1.3em; font-weight: normal; text-indent: 0; text-align: center; margin: 0.8em 0 1em 0; }
    .content { font-size: 1em; text-indent: 2em; text-align: justify; }
    .quotation { font-size: 1em; text-indent: 2em; text-align: justify; font-family: "楷体", KaiTi; }
    .quotation-right { font-family: "楷体"; text-align: right; text-indent: 0; }
    .content-center { text-align: center; text-indent: 0; }
    .bold { font-weight: bold; }
    "#
}

fn typography_preview_html() -> &'static str {
    r#"<html><body>
    <h2 class="secondTitle">第1回 启程</h2>
    <p class="quotation">诗曰：</p>
    <p class="quotation">窗外的风穿过树梢，带来远处山谷的回声。</p>
    <p class="quotation">我们沿着小路慢慢前行，记下沿途的灯光。</p>
    <p class="quotation-right">——题记</p>
    <p class="content">这是正文第一段。章标应当明显大于这一段，诗词使用楷体，这一段有首行缩进。</p>
    <p class="content">这里有<strong>加粗的词语</strong>，用来核对字重。</p>
    <p class="content-center">（居中一行）</p>
    <p class="content">窗外的风穿过树梢，带来远处山谷的回声。我们沿着小路慢慢前行，记下沿途的灯光、溪水和陌生人的问候。每一次翻页，都能看见新的文字。</p>
    </body></html>"#
}

fn write_rich_frame(dir: &Path, name: &str, lines: Vec<tv6_ui::RichLine>) -> Result<PathBuf, AppError> {
    let screen = ScreenBuilder::new("weread-reading")
        .rich_block_from_start(lines)
        .build();
    let path = dir.join(format!("{name}.ppm"));
    render(&screen, &VISION6_METRICS)
        .write_ppm(&path)
        .map_err(|e| AppError::new(format!("{}: {e}", path.display())))?;
    Ok(path)
}

fn write_frame(dir: &Path, name: &str, app: &App) -> Result<PathBuf, AppError> {
    let path = dir.join(format!("{name}.ppm"));
    app.render_surface()
        .write_ppm(&path)
        .map_err(|e| AppError::new(format!("{}: {e}", path.display())))?;
    Ok(path)
}

fn save_local_progress(
    store: &Arc<Mutex<Store>>,
    book_id: &str,
    uid: Option<&str>,
    idx: i64,
    offset: i64,
    summary: &str,
    progress: i64,
    page: usize,
) -> Result<(), AppError> {
    let progress = LocalProgress {
        chapter_uid: uid.unwrap_or("").to_string(),
        chapter_idx: idx,
        chapter_offset: offset,
        progress,
        summary: summary.to_string(),
        page,
    };
    store
        .lock()
        .map_err(|_| AppError::new("settings lock"))?
        .save_local_progress(book_id, &progress)?;
    Ok(())
}

fn parse_shelf(data: &Value) -> Vec<BookEntry> {
    let books = data
        .get("books")
        .or_else(|| data.get("data").and_then(|d| d.get("books")))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    books
        .iter()
        .filter_map(|book| {
            let book = book.get("bookInfo").unwrap_or(book);
            let book_id = json_string(book, "bookId")?;
            if book_id.is_empty() {
                return None;
            }
            Some(BookEntry {
                title: json_string(book, "title").unwrap_or_else(|| book_id.clone()),
                author: json_string(book, "author").unwrap_or_default(),
                cover: json_string(book, "cover").and_then(|u| cover::shelf_cover_url(&u)),
                book_id,
            })
        })
        .collect()
}

fn catalog_format(payload: &Value) -> String {
    let mut rec = payload;
    if let Some(data) = payload.get("data") {
        rec = data;
    }
    let first = if rec.is_array() {
        rec.get(0)
    } else {
        Some(rec)
    };
    first
        .and_then(|v| json_string(v, "format"))
        .unwrap_or_else(|| "epub".into())
}

fn json_string(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(|x| {
        x.as_str()
            .map(|s| s.to_string())
            .or_else(|| x.as_i64().map(|n| n.to_string()))
    })
}

fn cloud_progress(client: &Client, book_id: &str, reader: &ReaderState) -> Option<LocalProgress> {
    let from_value = |value: &Value| -> Option<LocalProgress> {
        let book = value.get("book").unwrap_or(value);
        let uid = json_string(book, "chapterUid")?;
        Some(LocalProgress {
            chapter_uid: uid,
            chapter_idx: book.get("chapterIdx").and_then(|v| v.as_i64()).unwrap_or(0),
            chapter_offset: book
                .get("chapterOffset")
                .and_then(|v| v.as_i64())
                .unwrap_or(0),
            progress: book.get("progress").and_then(|v| v.as_i64()).unwrap_or(0),
            summary: json_string(book, "summary").unwrap_or_default(),
            page: 0,
        })
    };
    if let Ok(value) = client.get_web_progress(book_id) {
        if let Some(p) = from_value(&value) {
            return Some(p);
        }
    }
    if let Ok(value) = client.get_progress(book_id) {
        if let Some(p) = from_value(&value) {
            return Some(p);
        }
    }
    let uid = reader.chapter_uid.clone()?;
    Some(LocalProgress {
        chapter_uid: uid,
        chapter_idx: reader.chapter_idx.unwrap_or(0),
        chapter_offset: reader.chapter_offset.unwrap_or(0),
        progress: reader.progress.unwrap_or(0),
        summary: reader.summary.clone().unwrap_or_default(),
        page: 0,
    })
}

fn choice_needs_prompt(local: &Option<LocalProgress>, cloud: &Option<LocalProgress>) -> bool {
    match (local, cloud) {
        (Some(local), Some(cloud)) => {
            !local.chapter_uid.is_empty()
                && !cloud.chapter_uid.is_empty()
                && (local.chapter_uid != cloud.chapter_uid
                    || local.chapter_offset != cloud.chapter_offset)
        }
        _ => false,
    }
}

struct StartAt {
    chapter_index: usize,
    offset: i64,
}

fn pick_start(
    chapters: &[Chapter],
    local: &Option<LocalProgress>,
    cloud: &Option<LocalProgress>,
    reader: &ReaderState,
    choice: ProgressChoice,
) -> StartAt {
    let preferred = match choice {
        ProgressChoice::Local => local.as_ref().or(cloud.as_ref()),
        ProgressChoice::Cloud | ProgressChoice::Ask => cloud.as_ref().or(local.as_ref()),
    };
    if let Some(p) = preferred {
        if let Some(index) = find_chapter(chapters, &p.chapter_uid, p.chapter_idx) {
            return StartAt {
                chapter_index: index,
                offset: p.chapter_offset,
            };
        }
    }
    if let Some(uid) = reader.chapter_uid.as_deref() {
        if let Some(index) = find_chapter(chapters, uid, reader.chapter_idx.unwrap_or(0)) {
            return StartAt {
                chapter_index: index,
                offset: reader.chapter_offset.unwrap_or(0),
            };
        }
    }
    StartAt {
        chapter_index: 0,
        offset: 0,
    }
}

fn find_chapter(chapters: &[Chapter], uid: &str, idx: i64) -> Option<usize> {
    chapters
        .iter()
        .position(|c| c.chapter_uid == uid)
        .or_else(|| chapters.iter().position(|c| c.chapter_idx == idx && idx > 0))
}

fn page_for_offset(pages: &[Page], offset: i64) -> usize {
    if pages.is_empty() {
        return 0;
    }
    if offset == i64::MAX {
        return pages.len() - 1;
    }
    let offset = offset.max(0) as usize;
    let mut best = 0usize;
    for (i, page) in pages.iter().enumerate() {
        if page.start_offset <= offset {
            best = i;
        } else {
            break;
        }
    }
    best
}

fn position_of(open: &OpenBook) -> (Option<&str>, i64, i64, String, i64) {
    let chapter = open.chapters.get(open.chapter_index);
    let uid = chapter.map(|c| c.chapter_uid.as_str());
    let idx = chapter.map(|c| c.chapter_idx).unwrap_or(0);
    let offset = open
        .pages
        .get(open.page)
        .map(|p| p.start_offset as i64)
        .unwrap_or(0);
    let summary = open
        .pages
        .get(open.page)
        .and_then(|p| p.lines.first())
        .cloned()
        .unwrap_or_default();
    let summary = utf8_substr(&summary, 20);
    let words: i64 = open.chapters.iter().map(|c| c.word_count.max(0)).sum();
    let before: i64 = open
        .chapters
        .iter()
        .take(open.chapter_index)
        .map(|c| c.word_count.max(0))
        .sum();
    let progress = if words > 0 {
        ((before + offset) * 100 / words).clamp(0, 100)
    } else if !open.pages.is_empty() {
        let total = open.pages.last().map(|p| p.start_offset.max(1)).unwrap_or(1);
        ((offset * 100) / total as i64).clamp(0, 100)
    } else {
        0
    };
    (uid, idx, offset, summary, progress)
}

fn chapter_status(open: &OpenBook) -> String {
    let title = open
        .chapters
        .get(open.chapter_index)
        .map(|c| c.title.as_str())
        .unwrap_or("章节");
    format!(
        "{} · 第 {}/{} 页",
        utf8_substr(title, 18),
        open.page + 1,
        open.pages.len().max(1)
    )
}

/// True when `status` is a transient reading notice, not a chapter label.
fn reading_notice(status: &str) -> bool {
    status.starts_with("已经是") || status.contains("进度已同步") || status.contains("同步失败")
}

/// Left / right thirds turn the page; the centre third toggles the menu.
fn reading_tap_zone(x: i32, width: i32) -> &'static str {
    let width = width.max(1);
    let third = width / 3;
    if x < third {
        "read.prev"
    } else if x >= width - third {
        "read.next"
    } else {
        "read.chrome"
    }
}

fn describe_progress(progress: Option<&LocalProgress>) -> String {
    match progress {
        Some(p) if !p.chapter_uid.is_empty() => {
            let summary = if p.summary.is_empty() {
                String::new()
            } else {
                format!(" · {}", utf8_substr(&p.summary, 16))
            };
            format!("章节 {} 偏移 {}{}", p.chapter_uid, p.chapter_offset, summary)
        }
        _ => "（无记录）".into(),
    }
}

fn display_name(name: &str) -> String {
    utf8_substr(name.trim(), 16)
}

/// Shelf top-bar title: "书架 · 显示名", or just "书架" when the name is empty.
/// Uses the session nickname only — never a vid or other secret.
fn shelf_heading(account_name: &str) -> String {
    let name = display_name(account_name);
    if name.is_empty() {
        "书架".into()
    } else {
        format!("书架 · {name}")
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn rand_u64() -> u64 {
    let mut bytes = [0u8; 8];
    let _ = getrandom::getrandom(&mut bytes);
    u64::from_le_bytes(bytes)
}

/// Centre of a named action, if it is laid out on `screen`.
pub fn action_center(screen: &Screen, action: &str) -> Option<(i32, i32)> {
    let layout = screen.layout(&VISION6_METRICS);
    for node in &layout.nodes {
        if hit_test(&layout, node.rect.x + 1, node.rect.y + 1)
            .as_ref()
            .map(|a| a.as_str() == action)
            .unwrap_or(false)
        {
            return Some((
                node.rect.x + node.rect.width / 2,
                node.rect.y + node.rect.height / 2,
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::MockServer;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn page_keys_turn_pages_and_a_hold_changes_chapter() {
        let short = Duration::from_millis(80);
        let long = KEY_HOLD_CHAPTER;
        assert_eq!(page_key_action(View::Reading, KEY_UP, short), Some("read.prev"));
        assert_eq!(
            page_key_action(View::Reading, KEY_DOWN, short),
            Some("read.next")
        );
        assert_eq!(
            page_key_action(View::Reading, KEY_PAGEUP, short),
            Some("read.prev")
        );
        assert_eq!(
            page_key_action(View::Reading, KEY_PAGEDOWN, short),
            Some("read.next")
        );
        assert_eq!(
            page_key_action(View::Reading, KEY_VOLUMEDOWN, long),
            Some("read.ch_prev")
        );
        assert_eq!(
            page_key_action(View::Reading, KEY_VOLUMEUP, long),
            Some("read.ch_next")
        );
        assert_eq!(
            page_key_action(View::Reading, KEY_BACKWARD, long),
            Some("read.ch_prev")
        );
        assert_eq!(
            page_key_action(View::Reading, KEY_FORWARD, short),
            Some("read.next")
        );
        assert_eq!(page_key_action(View::Shelf, KEY_LEFT, short), Some("shelf.prev"));
        assert_eq!(
            page_key_action(View::Shelf, KEY_RIGHT, long),
            Some("shelf.next")
        );
        assert_eq!(page_key_action(View::Login, KEY_DOWN, short), None);
        assert_eq!(page_key_action(View::Otp, KEY_UP, short), None);
        assert_eq!(page_key_action(View::Conflict, KEY_DOWN, short), None);
        assert_eq!(page_key_action(View::LogoutConfirm, KEY_UP, short), None);
        assert_eq!(page_key_action(View::Reading, 116, short), None);
    }

    fn temp_dir() -> PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "tv6-weread-{}-{}",
            std::process::id(),
            n
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn app_on_mock(server: &MockServer, dir: &Path) -> App {
        let mut store = Store::open(dir).unwrap();
        store.settings.mock_endpoint = Some(server.endpoint());
        store.save().unwrap();
        App::new(Arc::new(Mutex::new(store))).unwrap()
    }

    fn login_to_shelf(app: &mut App) {
        if app.qr.is_none() {
            app.start_login().unwrap();
        }
        for _ in 0..8 {
            let ev = app.poll_login().unwrap();
            if app.view == View::Shelf || matches!(ev, LoginEvent::Succeeded { .. }) {
                break;
            }
        }
        assert_eq!(app.view, View::Shelf, "status={}", app.status);
        assert!(!app.books.is_empty());
    }

    #[test]
    fn mock_login_shelf_read_and_sync() {
        let server = MockServer::start().unwrap();
        let dir = temp_dir();
        let mut app = app_on_mock(&server, &dir);
        assert_eq!(app.view, View::Login);
        assert!(app.qr.is_some());
        let login = app.render_surface();
        assert!(
            login.pixels.iter().any(|p| *p == tv6_ui::tone::INK),
            "QR code should paint ink pixels"
        );
        login_to_shelf(&mut app);
        assert!(app.screen().id.contains("shelf") || app.view == View::Shelf);

        let book_id = app.books[0].book_id.clone();
        app.open_book(&book_id, ProgressChoice::Cloud).unwrap();
        assert_eq!(app.view, View::Reading);
        let pages = app.open.as_ref().unwrap().pages.len();
        assert!(pages >= 1);
        let page_before = app.open.as_ref().unwrap().page;
        app.turn_page(1).unwrap();
        let open = app.open.as_ref().unwrap();
        assert!(open.page > page_before || pages == 1);
        app.sync_progress().unwrap();
        let stored = server.state.lock().unwrap();
        assert!(
            stored.progress.contains_key(&book_id),
            "cloud progress should be updated"
        );
        drop(stored);
        let local = Store::open(&dir)
            .unwrap()
            .load_local_progress(&book_id)
            .unwrap();
        assert!(local.is_some());

        // Progress conflict: rewrite local to a different chapter and reopen.
        {
            let store = Store::open(&dir).unwrap();
            store
                .save_local_progress(
                    &book_id,
                    &LocalProgress {
                        chapter_uid: "3".into(),
                        chapter_idx: 3,
                        chapter_offset: 10,
                        progress: 40,
                        summary: "本地进度".into(),
                        page: 0,
                    },
                )
                .unwrap();
        }
        app.close_book().unwrap();
        // Re-bind store? close_book already synced, which overwrote local.
        // Force a mismatch again after close.
        {
            let store = Store::open(&dir).unwrap();
            store
                .save_local_progress(
                    &book_id,
                    &LocalProgress {
                        chapter_uid: "5".into(),
                        chapter_idx: 5,
                        chapter_offset: 20,
                        progress: 80,
                        summary: "本地进度".into(),
                        page: 0,
                    },
                )
                .unwrap();
        }
        // The in-memory store still has the previous local file if it is the
        // same directory — load_local_progress reads from disk each time.
        app.open_book(&book_id, ProgressChoice::Ask).unwrap();
        // Because local (ch 5) differs from cloud (whatever sync wrote), we
        // should have been prompted.
        assert_eq!(app.view, View::Conflict, "status={}", app.status);
        app.handle("conflict.local").unwrap();
        assert_eq!(app.view, View::Reading);
        let uid = app
            .open
            .as_ref()
            .unwrap()
            .chapters
            .get(app.open.as_ref().unwrap().chapter_index)
            .map(|c| c.chapter_uid.clone())
            .unwrap();
        assert_eq!(uid, "5");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_frames_are_written() {
        let dir = temp_dir();
        let out = dir.join("frames");
        let data = dir.join("data");
        let frames = write_previews(&out, &data, None).unwrap();
        assert_eq!(frames.len(), 10);
        let names: Vec<_> = frames
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        for need in [
            "weread-reader.ppm",
            "weread-reader-clean.ppm",
            "weread-reader-chrome.ppm",
            "weread-reader-2.ppm",
            "weread-reader-css.ppm",
            "weread-reader-css-quote.ppm",
            "weread-shelf.ppm",
            "weread-shelf-v2.ppm",
        ] {
            assert!(names.iter().any(|n| n == need), "missing {need} in {names:?}");
        }
        for path in &frames {
            let meta = std::fs::metadata(path).unwrap();
            assert!(meta.len() > 100, "{} too small", path.display());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn logout_requires_confirmation_cancel_keeps_session() {
        let server = MockServer::start().unwrap();
        let dir = temp_dir();
        let mut app = app_on_mock(&server, &dir);
        login_to_shelf(&mut app);
        assert_eq!(app.view, View::Shelf);
        assert!(!app.books.is_empty());
        let books = app.books.len();
        assert!(Store::open(&dir).unwrap().is_logged_in());

        let shelf_layout = app.screen().layout(&VISION6_METRICS);
        let shelf_logout = shelf_layout
            .nodes
            .iter()
            .find(|n| {
                matches!(&n.kind, LayoutKind::TextAction(id) | LayoutKind::Button(id) if id.as_str() == "shelf.logout")
            })
            .map(|n| n.rect)
            .expect("shelf logout action");

        // First tap only asks; session stays.
        app.handle("shelf.logout").unwrap();
        assert_eq!(app.view, View::LogoutConfirm);
        assert_eq!(app.books.len(), books);
        assert!(Store::open(&dir).unwrap().is_logged_in());

        let confirm_layout = app.screen().layout(&VISION6_METRICS);
        let actions: Vec<String> = confirm_layout
            .nodes
            .iter()
            .filter_map(|n| n.kind.acts_on().map(|a| a.as_str().to_string()))
            .collect();
        assert!(
            actions.iter().any(|a| a == "logout.cancel"),
            "missing cancel: {actions:?}"
        );
        assert!(
            actions.iter().any(|a| a == "logout.confirm"),
            "missing confirm: {actions:?}"
        );
        assert!(
            actions
                .iter()
                .all(|a| !a.starts_with("shelf.")),
            "confirm screen must not expose shelf controls: {actions:?}"
        );

        let cancel = confirm_layout
            .nodes
            .iter()
            .find(|n| matches!(&n.kind, LayoutKind::Button(id) if id.as_str() == "logout.cancel"))
            .expect("cancel button");
        let confirm = confirm_layout
            .nodes
            .iter()
            .find(|n| matches!(&n.kind, LayoutKind::Button(id) if id.as_str() == "logout.confirm"))
            .expect("confirm button");
        assert!(
            cancel.rect.height >= VISION6_METRICS.touch_target_minimum(),
            "cancel too short: {}",
            cancel.rect.height
        );
        assert!(
            confirm.rect.height >= VISION6_METRICS.touch_target_minimum(),
            "confirm too short: {}",
            confirm.rect.height
        );
        assert!(
            cancel.rect.intersection(confirm.rect).is_none(),
            "confirm buttons overlap"
        );
        // Keep「确定退出」away from the shelf's bottom-right logout button
        // so a second tap in the same place cannot confirm.
        assert!(
            confirm.rect.intersection(shelf_logout).is_none(),
            "确定退出 overlaps the shelf 退出登录 hot zone: confirm={:?} shelf={:?}",
            confirm.rect,
            shelf_logout
        );

        let hit_cancel = hit_test(
            &confirm_layout,
            cancel.rect.x + cancel.rect.width / 2,
            cancel.rect.y + cancel.rect.height / 2,
        );
        assert_eq!(hit_cancel.as_ref().map(|a| a.as_str()), Some("logout.cancel"));

        app.handle("logout.cancel").unwrap();
        assert_eq!(app.view, View::Shelf);
        assert_eq!(app.books.len(), books);
        assert!(Store::open(&dir).unwrap().is_logged_in());
        assert!(
            app.status.starts_with("共 ") && app.status.ends_with(" 本"),
            "status={}",
            app.status
        );

        // Confirm actually logs out.
        app.handle("shelf.logout").unwrap();
        app.handle("logout.confirm").unwrap();
        assert_eq!(app.view, View::Login);
        assert!(app.books.is_empty());
        assert!(!Store::open(&dir).unwrap().is_logged_in());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reading_body_clears_page_strip_and_arrows_turn_pages() {
        let server = MockServer::start().unwrap();
        let dir = temp_dir();
        let mut app = app_on_mock(&server, &dir);
        login_to_shelf(&mut app);
        let book_id = app.books[0].book_id.clone();
        app.open_book(&book_id, ProgressChoice::Cloud).unwrap();
        assert_eq!(app.view, View::Reading);
        let pages = app.open.as_ref().unwrap().pages.len();
        assert!(pages >= 2, "mock chapter should paginate to more than one page");
        assert!(!app.reader_chrome, "reading menu starts hidden");

        // First page shows › only; last page shows ‹ only — once the menu is on.
        assert_eq!(app.open.as_ref().unwrap().page, 0);
        app.handle("read.chrome").unwrap();
        assert!(app.reader_chrome);
        let layout = app.screen().layout(&VISION6_METRICS);
        let texts: Vec<_> = layout
            .nodes
            .iter()
            .filter(|n| matches!(n.kind, LayoutKind::Text))
            .collect();
        assert!(!texts.is_empty(), "expected reading body");
        let body = texts.last().unwrap();
        let strip: Vec<_> = layout
            .nodes
            .iter()
            .filter(|n| {
                matches!(
                    n.kind,
                    LayoutKind::PagePrev(_) | LayoutKind::PageNext(_) | LayoutKind::PagePosition
                )
            })
            .collect();
        assert!(!strip.is_empty(), "expected page strip on a multi-page chapter");
        let strip_top = strip.iter().map(|n| n.rect.y).min().unwrap();
        let strip_bottom = strip.iter().map(|n| n.rect.bottom()).max().unwrap();
        assert!(
            body.rect.bottom() <= strip_top,
            "reader body {} overlaps page strip y={}",
            body.rect.bottom(),
            strip_top
        );
        assert!(
            !layout.nodes.iter().any(|n| matches!(
                n.kind,
                LayoutKind::PagePrev(_) | LayoutKind::PageNext(_)
            )),
            "reading menu has no previous/next page arrows"
        );
        let buttons: Vec<_> = layout
            .nodes
            .iter()
            .filter(|n| matches!(n.kind, LayoutKind::Button(_)))
            .collect();
        let button_top = buttons.iter().map(|n| n.rect.y).min().unwrap();
        assert!(
            strip_bottom <= button_top,
            "page strip bottom {} overlaps buttons y={}",
            strip_bottom,
            button_top
        );
        assert!(
            action_center(&app.screen(), "read.fonts").is_some(),
            "menu must expose 字体"
        );
        assert!(
            action_center(&app.screen(), "read.next").is_none(),
            "menu must not expose 下一页"
        );

        app.handle("read.next").unwrap();
        assert!(app.open.as_ref().unwrap().page >= 1);
        assert!(!app.reader_chrome, "turning a page hides the menu");
        app.handle("read.chrome").unwrap();
        assert_eq!(app.view, View::Reading);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reading_pages_show_chapter_start_and_end() {
        let server = MockServer::start().unwrap();
        let dir = temp_dir();
        let mut app = app_on_mock(&server, &dir);
        login_to_shelf(&mut app);
        let book_id = app.books[0].book_id.clone();
        app.open_book(&book_id, ProgressChoice::Cloud).unwrap();
        let page_count = app.open.as_ref().unwrap().pages.len();
        assert!(page_count >= 2, "mock chapter should span multiple pages");

        // Visible text on page 1 must include the start of the chapter, not
        // a later mid-sentence fragment (the previous LogBlock tail clip).
        let layout = app.screen().layout(&VISION6_METRICS);
        let body = layout
            .nodes
            .iter()
            .rev()
            .find(|n| matches!(n.kind, LayoutKind::Text))
            .expect("reading body");
        let visible = body.text_lines.join("");
        assert!(
            visible.contains("第1段"),
            "page 1 must show the chapter start, got {} chars",
            visible.chars().count()
        );
        assert!(
            !visible.contains("wr-mock-css-token"),
            "reading body must not show stylesheet rules"
        );
        // The chapter name may appear once in the body (book HTML). It must
        // not be repeated by heading / status chrome.
        let all_text = layout
            .nodes
            .iter()
            .flat_map(|n| n.text_lines.iter())
            .cloned()
            .collect::<Vec<_>>()
            .join("
");
        assert_eq!(
            all_text.matches("第1章 启程").count(),
            1,
            "chapter title should appear once (body only), got:
{all_text}"
        );
        assert!(
            !layout.nodes.iter().any(|n| matches!(n.kind, LayoutKind::Heading | LayoutKind::TopBar)),
            "hidden menu must not add chapter chrome"
        );
        // The laid-out body must show every line of this page (no tail trim).
        let page_lines = app.open.as_ref().unwrap().pages[0].lines.clone();
        assert_eq!(
            body.text_lines, page_lines,
            "layout must show the whole first page, not a clipped tail"
        );

        let mut seen = std::collections::BTreeSet::new();
        for i in 0..page_count {
            if i > 0 {
                app.turn_page(1).unwrap();
            }
            assert_eq!(app.open.as_ref().unwrap().page, i);
            let layout = app.screen().layout(&VISION6_METRICS);
            let body = layout
                .nodes
                .iter()
                .rev()
                .find(|n| matches!(n.kind, LayoutKind::Text))
                .expect("reading body");
            let page_lines = &app.open.as_ref().unwrap().pages[i].lines;
            assert_eq!(
                &body.text_lines, page_lines,
                "page {} clipped or showed a tail fragment",
                i + 1
            );
            let strip_top = layout
                .nodes
                .iter()
                .filter(|n| {
                    matches!(
                        n.kind,
                        LayoutKind::PagePrev(_)
                            | LayoutKind::PageNext(_)
                            | LayoutKind::PagePosition
                    )
                })
                .map(|n| n.rect.y)
                .min();
            if let Some(top) = strip_top {
                assert!(
                    body.rect.bottom() <= top,
                    "page {} body {} overlaps strip {}",
                    i + 1,
                    body.rect.bottom(),
                    top
                );
            }
            for line in &body.text_lines {
                for n in 1..=18 {
                    if line.contains(&format!("第{n}段")) {
                        seen.insert(n);
                    }
                }
            }
        }
        assert!(
            seen.contains(&18),
            "last paragraphs must be reachable by turning pages, seen={seen:?}"
        );
        assert_eq!(
            seen.len(),
            18,
            "every synthetic paragraph must appear on some page, seen={seen:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reading_menu_toggles_and_side_taps_turn_pages() {
        let server = MockServer::start().unwrap();
        let dir = temp_dir();
        let mut app = app_on_mock(&server, &dir);
        login_to_shelf(&mut app);
        let book_id = app.books[0].book_id.clone();
        app.open_book(&book_id, ProgressChoice::Cloud).unwrap();
        assert!(!app.reader_chrome);
        let w = VISION6_METRICS.width;
        let h = VISION6_METRICS.height;
        let mid_y = h / 2;
        assert_eq!(
            app.hit(w / 6, mid_y).as_ref().map(|a| a.as_str()),
            Some("read.prev")
        );
        assert_eq!(
            app.hit(w / 2, mid_y).as_ref().map(|a| a.as_str()),
            Some("read.chrome")
        );
        assert_eq!(
            app.hit(w - w / 6, mid_y).as_ref().map(|a| a.as_str()),
            Some("read.next")
        );

        app.handle("read.chrome").unwrap();
        assert!(app.reader_chrome);
        let screen = app.screen();
        assert!(
            action_center(&screen, "read.back").is_some(),
            "menu must expose 返回书架"
        );
        assert!(
            action_center(&screen, "read.fonts").is_some(),
            "menu must expose 字体"
        );
        assert!(
            action_center(&screen, "read.next").is_none(),
            "menu must not expose 下一页"
        );
        // Controls win over the left/right page-turn zones.
        let (bx, by) = action_center(&screen, "read.back").unwrap();
        assert_eq!(
            app.hit(bx, by).as_ref().map(|a| a.as_str()),
            Some("read.back")
        );

        // Body must sit above the page strip / buttons (no overlap).
        let layout = screen.layout(&VISION6_METRICS);
        let body = layout
            .nodes
            .iter()
            .rev()
            .find(|n| matches!(n.kind, LayoutKind::Text))
            .expect("body");
        let page_lines = &app.open.as_ref().unwrap().pages[0].lines;
        assert!(
            body.text_lines.len() <= page_lines.len(),
            "menu should not invent extra lines"
        );
        assert_eq!(
            &body.text_lines[..],
            &page_lines[..body.text_lines.len()],
            "visible body must be the start of the page, not a tail clip"
        );
        let strip_top = layout
            .nodes
            .iter()
            .filter(|n| {
                matches!(
                    n.kind,
                    LayoutKind::PagePrev(_)
                        | LayoutKind::PageNext(_)
                        | LayoutKind::PagePosition
                        | LayoutKind::Button(_)
                        | LayoutKind::BlockRow(_)
                        | LayoutKind::BlockSection
                )
            })
            .map(|n| n.rect.y)
            .min()
            .expect("menu chrome");
        assert!(
            body.rect.bottom() <= strip_top,
            "menu must not overlap the body ({} vs {})",
            body.rect.bottom(),
            strip_top
        );
        // Book title may appear in the top bar; chapter title stays only in the body.
        let all_text = layout
            .nodes
            .iter()
            .flat_map(|n| n.text_lines.iter())
            .cloned()
            .collect::<Vec<_>>()
            .join("
");
        assert_eq!(
            all_text.matches("第1章 启程").count(),
            1,
            "menu must not add extra chapter-name chrome, got:
{all_text}"
        );
        assert!(
            !layout.nodes.iter().any(|n| matches!(n.kind, LayoutKind::Heading)),
            "no chapter heading chrome"
        );

        app.handle("read.next").unwrap();
        assert_eq!(app.open.as_ref().unwrap().page, 1);
        assert!(!app.reader_chrome, "page turn hides the menu");

        app.handle("read.chrome").unwrap();
        app.handle("read.size_up").unwrap();
        assert!(app.reader_chrome, "changing size keeps the menu open");
        let sized = app.screen().layout(&VISION6_METRICS);
        let size_row = sized
            .nodes
            .iter()
            .find(|n| matches!(&n.kind, LayoutKind::BlockRow(id) if id.as_str() == "read.size_up"))
            .expect("字号 row");
        assert!(
            size_row.text_lines.iter().any(|line| line.contains("17")),
            "size row should show 17 pt, got {:?}",
            size_row.text_lines
        );
        assert_eq!(Store::open(&dir).unwrap().settings.reading_body_pt, 17.0);
        app.handle("read.size_down").unwrap();
        assert_eq!(
            Store::open(&dir).unwrap().settings.reading_body_pt, 0.0,
            "16 pt is stored as the default"
        );

        app.handle("read.fonts").unwrap();
        assert_eq!(app.view, View::Fonts);
        assert!(
            action_center(&app.screen(), "read.font.0").is_some(),
            "font list starts with 默认"
        );
        app.handle("read.font.back").unwrap();
        assert_eq!(app.view, View::Reading);
        assert!(app.reader_chrome, "returning from fonts keeps the menu");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_stylesheet_cache_is_ignored_and_body_is_shown() {
        let server = MockServer::start().unwrap();
        let dir = temp_dir();
        let mut app = app_on_mock(&server, &dir);
        login_to_shelf(&mut app);
        let book_id = app.books[0].book_id.clone();
        {
            let store = Store::open(&dir).unwrap();
            for uid in 1..=8 {
                store
                    .save_chapter(
                        &book_id,
                        &uid.to_string(),
                        "html, body { margin: 0; padding: 0; }\n.wr-stale-css { font-size: 99px; line-height: 1.2; color: #111; }\np { font-family: serif; }\n",
                    )
                    .unwrap();
            }
        }
        app.open_book(&book_id, ProgressChoice::Cloud).unwrap();
        assert_eq!(app.view, View::Reading);
        let open = app.open.as_ref().unwrap();
        assert!(open.pages.len() >= 2, "real chapter should paginate past a short CSS prefix");
        let joined: String = open
            .pages
            .iter()
            .flat_map(|p| p.lines.iter())
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!joined.contains("wr-stale-css"));
        assert!(!joined.contains("font-size"));
        assert!(!joined.contains("line-height"));
        assert!(
            joined.contains("第") && joined.contains("段"),
            "reader should show chapter prose, not the cached stylesheet"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn login_qr_does_not_cover_buttons() {
        let screen = ScreenBuilder::new("weread-login")
            .top_bar("微信读书")
            .heading("用微信扫码登录")
            .text("未能获取官方 API Key。请在手机微信里开启「微信读书」Skill，然后点「刷新二维码」再扫一次。")
            .log_block(std::iter::repeat(" ").take(24))
            .button_row([
                ("login.refresh", "刷新二维码"),
                ("login.poll", "检查登录状态"),
                ("app.back", "返回启动器"),
            ])
            .build();
        let layout = screen.layout(&VISION6_METRICS);
        let (top, bottom) = login_qr_band(&layout);
        let buttons: Vec<_> = layout
            .nodes
            .iter()
            .filter(|n| matches!(n.kind, LayoutKind::Button(_)))
            .collect();
        assert_eq!(buttons.len(), 3, "expected login + back-to-launcher buttons");
        for b in &buttons {
            assert!(
                b.rect.y >= bottom,
                "button y={} overlaps QR band {}..{}",
                b.rect.y,
                top,
                bottom
            );
            assert!(
                b.rect.height >= VISION6_METRICS.touch_target_minimum(),
                "button too short: {}",
                b.rect.height
            );
        }
        assert!(bottom - top >= 400, "QR slot too short: {}..{}", top, bottom);

        let qr = crate::qr::QrBitmap::encode(
            "https://weread.qq.com/web/confirm?uid=mock-uid-tv6-weread-layout-check",
        )
        .unwrap();
        let mut surface = render(&screen, &VISION6_METRICS);
        crate::qr::blit_qr(&mut surface, &qr, top, bottom);
        // Ink from the QR must not appear inside button rectangles.
        for b in &buttons {
            let mut ink = 0u32;
            for y in b.rect.y..b.rect.bottom() {
                for x in b.rect.x..b.rect.right() {
                    if x >= 0
                        && y >= 0
                        && (x as usize) < surface.width
                        && (y as usize) < surface.height
                    {
                        let i = (y as usize) * surface.width + (x as usize);
                        if surface.pixels[i] < 0x40 {
                            ink += 1;
                        }
                    }
                }
            }
            // Labels may use dark glyphs; allow a modest amount of ink from text,
            // but a QR block would fill a large fraction of the button.
            let area = (b.rect.width * b.rect.height).max(1) as u32;
            assert!(
                ink * 5 < area,
                "button {} has too much ink ({ink}/{area}), likely covered by QR",
                b.rect.y
            );
        }
        let refresh = action_center(&screen, "login.refresh").expect("refresh button");
        assert!(refresh.1 >= bottom, "hit target still inside QR band");
    }

    #[test]
    fn friendly_status_explains_missing_skill_key() {
        let msg = friendly_login_status(
            "No official API key was returned. This account has not enabled WeRead Skill.",
        );
        assert!(msg.contains("Skill"), "{msg}");
        assert!(msg.contains("API Key"), "{msg}");
        assert!(msg.contains("微信读书 App"), "{msg}");
        assert!(
            friendly_login_status("QR login response is missing account credentials")
                .contains("账号信息不完整")
        );
        assert!(!msg.to_ascii_lowercase().contains("wrk-"));
        assert_eq!(friendly_login_status("timed out"), "等待扫码确认…");
    }

    #[test]
    fn shelf_after_login_replaces_loading_status_and_does_not_overlap() {
        let dir = temp_dir();
        let server = MockServer::start().unwrap();
        let mut store = Store::open(&dir).unwrap();
        store.settings.mock_endpoint = Some(server.endpoint());
        store.save().unwrap();
        let mut app = App::new(Arc::new(Mutex::new(store))).unwrap();
        app.start_login().unwrap();
        let mut ok = false;
        for _ in 0..8 {
            if matches!(app.poll_login(), Ok(LoginEvent::Succeeded { .. })) || app.view == View::Shelf
            {
                ok = true;
                break;
            }
        }
        assert!(ok && app.view == View::Shelf, "status={}", app.status);
        assert!(
            app.status.starts_with("共 ") && app.status.ends_with(" 本"),
            "stale loading status: {}",
            app.status
        );
        assert!(!app.status.contains("正在加载"), "status={}", app.status);
        assert!(!app.books.is_empty());

        let layout = app.screen().layout(&VISION6_METRICS);
        let tiles: Vec<_> = layout
            .nodes
            .iter()
            .filter(|n| matches!(n.kind, LayoutKind::Tile(..)))
            .collect();
        assert!(!tiles.is_empty(), "expected book tiles");
        // Four-column portrait grid; titles sit under the covers.
        let cols = tiles
            .iter()
            .map(|t| t.rect.x)
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        assert!(
            cols >= 3,
            "shelf should use a 4-column grid, got {cols} distinct x positions"
        );
        for t in &tiles {
            assert!(
                t.rect.y >= 200,
                "tile starts too high, under the title: y={}",
                t.rect.y
            );
            assert!(
                t.rect.height >= t.rect.width + t.rect.width / 4,
                "book tile should be taller than it is wide (2:3 cover + title), got {}x{}",
                t.rect.width,
                t.rect.height
            );
            // Author is not shown as a caption line on the cover.
            assert!(
                t.text_lines.get(1).is_none() || t.text_lines[1].is_empty(),
                "author must not be stacked on the cover: {:?}",
                t.text_lines
            );
        }

        let actions: Vec<_> = layout
            .nodes
            .iter()
            .filter(|n| {
                matches!(
                    &n.kind,
                    LayoutKind::TextAction(_) | LayoutKind::Button(_)
                )
            })
            .collect();
        let ids: Vec<String> = actions
            .iter()
            .filter_map(|n| n.kind.acts_on().map(|a| a.as_str().to_string()))
            .collect();
        for need in ["shelf.refresh", "app.back", "shelf.logout"] {
            assert!(ids.iter().any(|a| a == need), "missing {need} in {ids:?}");
        }
        // No boxed button row at the bottom of the shelf.
        assert!(
            !layout
                .nodes
                .iter()
                .any(|n| matches!(n.kind, LayoutKind::Button(_))),
            "shelf should use lightweight text actions, not boxed buttons"
        );
        for a in &actions {
            assert!(
                a.rect.height >= VISION6_METRICS.touch_target_minimum(),
                "action too short: {} {:?}",
                a.kind.acts_on().map(|x| x.as_str()).unwrap_or("?"),
                a.rect
            );
            for t in &tiles {
                let overlap_x = t.rect.x < a.rect.right() && a.rect.x < t.rect.right();
                let overlap_y = t.rect.y < a.rect.bottom() && a.rect.y < t.rect.bottom();
                assert!(
                    !(overlap_x && overlap_y),
                    "tile {:?} overlaps action {:?}",
                    t.rect,
                    a.rect
                );
            }
        }
        let logout = actions
            .iter()
            .find(|n| n.kind.acts_on().map(|a| a.as_str()) == Some("shelf.logout"))
            .unwrap();
        let back = actions
            .iter()
            .find(|n| n.kind.acts_on().map(|a| a.as_str()) == Some("app.back"))
            .unwrap();
        let refresh = actions
            .iter()
            .find(|n| n.kind.acts_on().map(|a| a.as_str()) == Some("shelf.refresh"))
            .unwrap();
        let top = layout
            .nodes
            .iter()
            .find(|n| matches!(n.kind, LayoutKind::TopBar))
            .expect("top bar");
        let heading = top.text_lines.first().map(String::as_str).unwrap_or("");
        assert!(
            heading.starts_with("书架 · "),
            "title should show the login name after 书架, got {heading:?}"
        );
        assert!(!heading.contains("900000"), "title must not use a vid");
        // 退出登录 follows the title in the title band, left of 刷新/返回启动器.
        assert!(
            logout.rect.y < VISION6_METRICS.top_bar_height(),
            "退出登录 should be in the title band: {:?}",
            logout.rect
        );
        assert_eq!(logout.rect.y, refresh.rect.y);
        assert!(
            logout.rect.x > top.rect.x + VISION6_METRICS.margin(),
            "退出登录 should sit after the title"
        );
        assert!(
            logout.rect.right() + VISION6_METRICS.touch_target_minimum() <= refresh.rect.x,
            "退出登录 too close to 刷新: logout={:?} refresh={:?}",
            logout.rect,
            refresh.rect
        );
        assert!(
            logout.rect.right() < back.rect.x,
            "退出登录 should sit left of 返回启动器: logout={:?} back={:?}",
            logout.rect,
            back.rect
        );
        // Status row is just the count — no logout there.
        let count = layout
            .nodes
            .iter()
            .find(|n| {
                matches!(n.kind, LayoutKind::Text)
                    && n.text_lines.iter().any(|s| s.starts_with("共 ") && s.ends_with(" 本"))
            })
            .expect("共 N 本");
        assert!(count.rect.y >= VISION6_METRICS.top_bar_height());
        assert!(logout.rect.bottom() <= count.rect.y);
    }

    #[test]
    fn shelf_refresh_button_is_hittable() {
        let server = MockServer::start().unwrap();
        let dir = temp_dir();
        let mut app = app_on_mock(&server, &dir);
        login_to_shelf(&mut app);
        let (x, y) = action_center(&app.screen(), "shelf.refresh").expect("refresh button");
        assert_eq!(
            app.hit(x, y).as_ref().map(|a| a.as_str()),
            Some("shelf.refresh")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn back_to_launcher_does_not_log_out() {
        let server = MockServer::start().unwrap();
        let dir = temp_dir();
        let mut app = app_on_mock(&server, &dir);
        // From the login page.
        assert_eq!(app.view, View::Login);
        let login = app.screen().layout(&VISION6_METRICS);
        assert!(
            login.nodes.iter().any(|n| {
                matches!(&n.kind, LayoutKind::Button(id) if id.as_str() == "app.back")
            }),
            "login screen must have 返回启动器"
        );
        app.handle("app.back").unwrap();
        assert!(app.exiting, "login app.back should request exit");
        assert_eq!(app.view, View::Login);
        assert!(app.qr.is_some(), "returning must not drop the QR session");
        assert!(!Store::open(&dir).unwrap().is_logged_in());

        // Fresh app, log in, return from the shelf.
        let mut app = app_on_mock(&server, &dir);
        login_to_shelf(&mut app);
        app.exiting = false;
        assert!(Store::open(&dir).unwrap().is_logged_in());
        let shelf = app.screen().layout(&VISION6_METRICS);
        assert!(
            shelf.nodes.iter().any(|n| {
                matches!(&n.kind, LayoutKind::TextAction(id) | LayoutKind::Button(id) if id.as_str() == "app.back")
            }),
            "shelf screen must have 返回启动器"
        );
        let books = app.books.len();
        app.handle("app.back").unwrap();
        assert!(app.exiting);
        assert_eq!(app.view, View::Shelf);
        assert_eq!(app.books.len(), books);
        assert!(
            Store::open(&dir).unwrap().is_logged_in(),
            "returning to the launcher must not clear the session"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_shelf_reads_cover_and_skips_insecure_urls() {
        let data = serde_json::json!({
            "books": [
                {
                    "bookId": "1",
                    "title": "A",
                    "author": "X",
                    "cover": "https://cdn.example/t3_a.jpg"
                },
                {
                    "bookId": "2",
                    "title": "B",
                    "author": "Y",
                    "cover": "http://example.com/nope.jpg"
                },
                {
                    "bookId": "3",
                    "title": "C",
                    "author": "Z"
                }
            ]
        });
        let books = parse_shelf(&data);
        assert_eq!(books.len(), 3);
        assert_eq!(
            books[0].cover.as_deref(),
            Some("https://cdn.example/t9_a.jpg")
        );
        assert!(books[1].cover.is_none(), "plain http covers must be ignored");
        assert!(books[2].cover.is_none(), "missing cover stays empty");
    }

    #[test]
    fn shelf_covers_load_from_mock_and_missing_keeps_placeholder() {
        let server = MockServer::start().unwrap();
        let dir = temp_dir();
        let mut app = app_on_mock(&server, &dir);
        login_to_shelf(&mut app);
        app.wait_covers(Duration::from_secs(3));
        assert_eq!(app.books.len(), 4);
        assert!(
            app.books.iter().all(|b| b.cover.is_some()),
            "mock books should expose a cover URL"
        );
        assert_eq!(
            app.covers.len(),
            4,
            "all mock covers should load from the local mock"
        );

        let layout = app.screen().layout(&VISION6_METRICS);
        let tiles: Vec<_> = layout
            .nodes
            .iter()
            .filter(|n| matches!(n.kind, LayoutKind::Tile(..)))
            .collect();
        assert_eq!(tiles.len(), 4);
        assert!(
            tiles.iter().all(|t| t.image.is_some()),
            "visible tiles should carry a cover bitmap"
        );

        // A book with no cover URL stays a glyph placeholder and does not stall the shelf.
        app.books.push(BookEntry {
            book_id: "no-cover".into(),
            title: "无封面".into(),
            author: "测试".into(),
            cover: None,
        });
        app.hydrate_and_fetch_covers();
        app.wait_covers(Duration::from_secs(1));
        assert!(!app.covers.contains_key("no-cover"));

        let cache = CoverCache::new(&dir);
        let url = app.books[0].cover.as_deref().unwrap();
        assert!(cache.path_for(url).is_some(), "cover should be cached on disk");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
