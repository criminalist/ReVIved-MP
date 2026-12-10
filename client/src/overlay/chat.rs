//! In-game chat overlay for ReVIved-MP (GDI version).
//!
//! Ported from gta6-mp's GDI chat with the same UX:
//! - **T** to open (when no modifiers)
//! - **Enter** to send, **Escape** to cancel
//! - **Ctrl+V** to paste from clipboard
//! - **Up/Down** to scroll the last 30 seconds of history
//! - Click-through when closed, captures input when open
//! - Shows last N lines with a 30 s TTL, system messages in blue
//!
//! The keyboard is read through a low-level hook (`WH_KEYBOARD_LL`) on our own thread, because the
//! game never gives up focus: a normal window could not receive typing. Every key is passed on
//! unless the chat is open *and* the game's window is in the foreground, so typing in another app
//! is never touched. The window itself is click-through (`WS_EX_TRANSPARENT`) and never activates
//! (`WS_EX_NOACTIVATE`), so it cannot steal focus from the game either.

use std::collections::{HashSet, VecDeque};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    COLORREF, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    ClientToScreen, CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject,
    GetTextExtentPoint32W, SelectObject, SetBkMode, SetTextColor, TextOutW, AC_SRC_ALPHA,
    AC_SRC_OVER, ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
    DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, FF_DONTCARE, FW_BOLD, FW_NORMAL, HDC, HFONT,
    HGDIOBJ, TRANSPARENT,
};
use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, GetKeyboardLayout, ToUnicodeEx, VK_BACK, VK_CAPITAL, VK_CONTROL,
    VK_DOWN, VK_ESCAPE, VK_F2, VK_F3, VK_F4, VK_LMENU, VK_LSHIFT, VK_MENU, VK_RETURN, VK_RMENU,
    VK_RSHIFT, VK_SHIFT, VK_SPACE, VK_T, VK_TAB, VK_UP, VK_V,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DispatchMessageW, EnumWindows, GetClientRect,
    GetForegroundWindow, GetWindowThreadProcessId, IsWindowVisible, PeekMessageW, RegisterClassExW,
    SetWindowPos, SetWindowsHookExW, ShowWindow, TranslateMessage, UpdateLayeredWindow, HHOOK,
    HWND_TOPMOST, MSG, MSLLHOOKSTRUCT, PM_REMOVE, SWP_NOACTIVATE, SW_HIDE, SW_SHOWNOACTIVATE,
    ULW_ALPHA, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

/// Longest chat line accepted from a player. Mirrors `revived_proto::MAX_CHAT`, so the protocol can
/// always carry what the overlay lets a player type.
const MAX_CHAT_LEN: usize = 200;

/// How many lines the overlay shows at once.
const MAX_VISIBLE_LINES: usize = 12;
/// Lines kept in memory (older ones scroll out of the buffer).
const MAX_STORED_LINES: usize = 64;
/// Outgoing lines kept while the session is not draining them.
const MAX_OUTBOX: usize = 32;
/// A line disappears from the overlay this long after it arrived.
const LINE_TTL: Duration = Duration::from_secs(30);
/// Cursor blink half-period.
const BLINK: Duration = Duration::from_millis(500);
/// Overlay frame rate (~30 fps).
const FRAME_MS: u64 = 33;

/// Regular chat text.
const TEXT_COLOR: (u32, u32, u32) = (234, 236, 242);
/// Server notices (`[server] ...`).
const SYSTEM_COLOR: (u32, u32, u32) = (140, 196, 255);
/// Input prompt, accent bar and cursor.
const ACCENT_COLOR: (u32, u32, u32) = (232, 176, 75);

/// Background colour of the box (alpha is per-pixel, see `background_at`).
const BG_COLOR: (u32, u32, u32) = (8, 10, 16);
/// Background alpha at the top / bottom of the box (out of 255).
const BG_ALPHA_TOP: u32 = 82;
const BG_ALPHA_BOTTOM: u32 = 116;

/// Clipboard format id for `CF_UNICODETEXT` (value 13 from WinUser.h).
const CF_UNICODETEXT_ID: u32 = 13;

const CLASS: &str = "ReVIvedChatOverlay";

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct ChatLine {
    text: String,
    at: Instant,
    is_system: bool,
}

/// B125: which field of the account window has the keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoginField {
    Username,
    Password,
}

/// B125: the account window (login or registration) the server asked for. It takes the
/// keyboard until the player presses Enter on the Play line, so the game never gets the keys
/// meant for the form. There is no mouse: the overlay window is click-through by design (it
/// must not steal focus from the game), so Enter is the Play button.
#[derive(Clone, Debug)]
struct LoginForm {
    username: String,
    password: String,
    field: LoginField,
    /// F2 registers a new account instead of logging in.
    register: bool,
    /// A login was sent and its answer is not here yet.
    busy: bool,
    /// The server's last words (an error, or the welcome).
    message: String,
    /// The server accepted: Enter closes the window and the game goes on.
    play: bool,
    /// When the login was last sent, to resend it if the unreliable packet was lost.
    sent_at: Option<Instant>,
}

/// A login with no answer is sent again this often (Auth and AuthResult are unreliable).
const LOGIN_RESEND: Duration = Duration::from_secs(1);

impl LoginForm {
    fn new(text: &str) -> Self {
        Self {
            username: String::new(),
            password: String::new(),
            field: LoginField::Username,
            register: false,
            busy: false,
            message: text.to_string(),
            play: false,
            sent_at: None,
        }
    }

    /// The text field the keyboard edits.
    fn field_mut(&mut self) -> &mut String {
        match self.field {
            LoginField::Username => &mut self.username,
            LoginField::Password => &mut self.password,
        }
    }

    /// Longest text the active field takes (the protocol's limits).
    fn field_max(&self) -> usize {
        match self.field {
            LoginField::Username => revived_proto::MAX_NAME,
            LoginField::Password => revived_proto::MAX_AUTH_PASSWORD,
        }
    }

    /// Sends the form (Enter, or a click on the main button): what to hand the session when it
    /// can go, `None` when it is already waiting or the fields are empty (the message says why).
    fn submit(&mut self) -> Option<(String, String, bool)> {
        if self.busy || self.play {
            return None;
        }
        let username = self.username.trim().to_string();
        if username.is_empty() || self.password.is_empty() {
            self.message = "type a name and a password".into();
            return None;
        }
        self.busy = true;
        self.sent_at = Some(Instant::now());
        self.message = if self.register {
            "registering...".into()
        } else {
            "logging in...".into()
        };
        Some((username, self.password.clone(), self.register))
    }
}

/// Where the account window's parts are, in overlay pixels. Pure geometry, so the drawing and
/// the mouse hit test always agree (and it is tested).
#[derive(Clone, Copy, Debug, PartialEq)]
struct LoginLayout {
    scale: f32,
    panel: (i32, i32, i32, i32),
    title: (i32, i32),
    message: (i32, i32),
    user_label: (i32, i32),
    user_box: (i32, i32, i32, i32),
    pass_label: (i32, i32),
    pass_box: (i32, i32, i32, i32),
    login_btn: (i32, i32, i32, i32),
    register_btn: (i32, i32, i32, i32),
    hint: (i32, i32),
}

/// What a click landed on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoginHit {
    Username,
    Password,
    Login,
    Register,
}

fn inside(r: (i32, i32, i32, i32), x: i32, y: i32) -> bool {
    x >= r.0 && y >= r.1 && x < r.0 + r.2 && y < r.1 + r.3
}

impl LoginLayout {
    /// The layout for an overlay `w` x `h` (the game's client area): a centred panel that
    /// scales with the picture, so it fills the screen the same at 1080p and 4K.
    fn for_size(w: i32, h: i32) -> Self {
        let s = (h as f32 / 1080.0).clamp(0.5, 3.0);
        let px = |v: f32| (v * s) as i32;
        let pw = px(680.0).min(w - px(40.0)).max(px(380.0));
        let ph = px(430.0).min(h - px(40.0)).max(px(250.0));
        let x0 = (w - pw) / 2;
        let y0 = (h - ph) / 2;
        let pad = px(44.0).min(pw / 8);
        let fx = x0 + pad;
        let fw = pw - pad * 2;
        let fh = px(48.0);
        // Both buttons are the same size, half the field width each: one style, one grid.
        let gap = px(14.0);
        let bw = (fw - gap) / 2;
        let bh = px(48.0);
        Self {
            scale: s,
            panel: (x0, y0, pw, ph),
            title: (fx, y0 + px(26.0)),
            message: (fx, y0 + px(100.0)),
            user_label: (fx, y0 + px(130.0)),
            user_box: (fx, y0 + px(154.0), fw, fh),
            pass_label: (fx, y0 + px(216.0)),
            pass_box: (fx, y0 + px(240.0), fw, fh),
            login_btn: (fx, y0 + px(322.0), bw, bh),
            register_btn: (fx + bw + gap, y0 + px(322.0), bw, bh),
            hint: (fx, y0 + px(386.0)),
        }
    }

    fn hit(&self, x: i32, y: i32) -> Option<LoginHit> {
        if inside(self.user_box, x, y) {
            Some(LoginHit::Username)
        } else if inside(self.pass_box, x, y) {
            Some(LoginHit::Password)
        } else if inside(self.login_btn, x, y) {
            Some(LoginHit::Login)
        } else if inside(self.register_btn, x, y) {
            Some(LoginHit::Register)
        } else {
            None
        }
    }
}

/// A left click at overlay position (x, y) while the account window is open.
fn login_click(chat: &mut ChatShared, x: i32, y: i32) {
    let Some((_, _, w, h)) = chat.window_rect else {
        return;
    };
    let hit = LoginLayout::for_size(w, h).hit(x, y);
    chat.dirty = true;
    let Some(form) = chat.login.as_mut() else {
        return;
    };
    if form.play {
        // Play: the main button (or the other one) closes the window; the game runs underneath.
        if matches!(hit, Some(LoginHit::Login | LoginHit::Register)) {
            chat.login = None;
        }
        return;
    }
    match hit {
        Some(LoginHit::Username) => form.field = LoginField::Username,
        Some(LoginHit::Password) => form.field = LoginField::Password,
        Some(LoginHit::Login) => {
            if let Some(req) = form.submit() {
                chat.login_outbox.push(req);
            }
        }
        Some(LoginHit::Register) => {
            form.register = !form.register;
            form.message = if form.register {
                "register a new account".into()
            } else {
                "log in".into()
            };
        }
        None => {}
    }
}

struct ChatShared {
    lines: VecDeque<ChatLine>,
    input: String,
    open: bool,
    /// Lines the player submitted; drained by the session.
    outbox: Vec<String>,
    /// The overlay thread plays a short click on the next pass.
    click_pending: bool,
    /// Set when the overlay must redraw.
    dirty: bool,
    /// How many lines back from the newest the window starts (0 = bottom/newest).
    scroll_offset: usize,
    /// Our own player name, used to echo what we send (the server relays chat to everyone else).
    my_name: String,
    /// B125: the account window, while the server wants a login.
    login: Option<LoginForm>,
    /// B125: logins submitted by the window, drained by the session.
    login_outbox: Vec<(String, String, bool)>,
    /// The `chat` switch: T opens chat. The overlay runs anyway, because the account window
    /// needs the same window and keyboard hook.
    chat_on: bool,
    /// Where the overlay window is now (screen x, y, w, h), so the mouse hook can turn a click
    /// into a position inside the window. Written by the overlay thread.
    window_rect: Option<(i32, i32, i32, i32)>,
}

impl ChatShared {
    fn new() -> Self {
        Self {
            lines: VecDeque::new(),
            input: String::new(),
            open: false,
            outbox: Vec::new(),
            click_pending: false,
            dirty: true,
            scroll_offset: 0,
            my_name: String::new(),
            login: None,
            login_outbox: Vec::new(),
            chat_on: true,
            window_rect: None,
        }
    }

    fn push_line(&mut self, text: &str) {
        let is_system = text.starts_with("[server]");
        self.lines.push_back(ChatLine {
            text: text.to_string(),
            at: Instant::now(),
            is_system,
        });
        while self.lines.len() > MAX_STORED_LINES {
            self.lines.pop_front();
        }
        self.dirty = true;
    }

    /// Lines still worth showing, oldest first, capped at [`MAX_VISIBLE_LINES`]. `scroll_offset`
    /// moves the window back through history (0 shows the newest lines).
    fn visible_lines(&self) -> Vec<ChatLine> {
        let now = Instant::now();
        let lines: Vec<ChatLine> = self
            .lines
            .iter()
            .filter(|l| now.duration_since(l.at) < LINE_TTL)
            .cloned()
            .collect();
        if lines.is_empty() {
            return lines;
        }
        // Clamp: an offset can outlive some of the lines it pointed at (they expire after TTL).
        let offset = self.scroll_offset.min(lines.len() - 1);
        let end = lines.len() - offset;
        let start = end.saturating_sub(MAX_VISIBLE_LINES);
        lines[start..end].to_vec()
    }

    /// Scroll one line towards older messages. Never scrolls past the oldest kept line.
    fn scroll_up(&mut self) {
        let newest = self.lines.len().saturating_sub(1);
        self.scroll_offset = (self.scroll_offset + 1).min(newest);
        self.dirty = true;
    }

    /// Scroll one line back towards the newest message.
    fn scroll_down(&mut self) {
        self.scroll_offset = self.scroll_offset.saturating_sub(1);
        self.dirty = true;
    }

    /// Any line still inside its TTL? Drives hiding the window once the last line expires.
    fn has_visible_lines(&self) -> bool {
        let now = Instant::now();
        self.lines
            .iter()
            .any(|l| now.duration_since(l.at) < LINE_TTL)
    }

    fn append_text(&mut self, text: &str) {
        for ch in text.chars() {
            if ch.is_control() {
                continue;
            }
            if self.input.chars().count() >= MAX_CHAT_LEN {
                break;
            }
            self.input.push(ch);
        }
        self.dirty = true;
    }

    fn submit(&mut self) {
        let text = self.input.trim().to_string();
        self.input.clear();
        self.open = false;
        self.scroll_offset = 0;
        if !text.is_empty() && self.outbox.len() < MAX_OUTBOX {
            self.outbox.push(text.clone());
            // The server relays chat to everyone *except* the sender (server/src/lib.rs), so echo
            // our own line here; otherwise a sent message would silently vanish from our screen.
            let label = if self.my_name.is_empty() {
                "you".to_string()
            } else {
                self.my_name.clone()
            };
            self.push_line(&format!("[{label}] {text}"));
            self.click_pending = true;
        }
        self.dirty = true;
    }

    fn cancel(&mut self) {
        self.open = false;
        self.input.clear();
        self.scroll_offset = 0;
        self.dirty = true;
    }

    /// Take everything the player typed since the last call.
    fn drain_outgoing(&mut self) -> Vec<String> {
        std::mem::take(&mut self.outbox)
    }
}

/// The single chat instance of this process.
static SHARED: OnceLock<Arc<Mutex<ChatShared>>> = OnceLock::new();

/// Start the chat overlay thread (once per process). Safe to call more than once.
/// `name` is the local player's name, used only to label our own echoed messages;
/// `chat_on` is the `chat` switch (T opens chat). The overlay itself always runs, because the
/// B125 account window needs the same window and keyboard hook.
pub fn start(name: &str, chat_on: bool, log: impl Fn(String) + Send + 'static) {
    let shared = SHARED.get_or_init(|| Arc::new(Mutex::new(ChatShared::new())));
    if let Ok(mut chat) = shared.lock() {
        chat.my_name = name.to_string();
        chat.chat_on = chat_on;
    }
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    let thread_shared = Arc::clone(shared);
    let _ = std::thread::Builder::new()
        .name("revived-chat-overlay".into())
        .spawn(move || unsafe { overlay_main(thread_shared, log) });
}

/// Queue a line received from the server (or a local system notice).
pub fn push_line(text: &str) {
    if let Some(shared) = SHARED.get() {
        if let Ok(mut shared) = shared.lock() {
            shared.push_line(text);
        }
    }
}

/// Take everything the player typed since the last call.
pub fn drain_outgoing() -> Vec<String> {
    SHARED
        .get()
        .and_then(|shared| shared.lock().ok().map(|mut s| s.drain_outgoing()))
        .unwrap_or_default()
}

/// B125: opens the account window (the server asked for a login) with its text. Called again
/// while it is open only replaces the message, so a repeated AuthNeeded doesn't clear the fields.
pub fn open_login(text: &str) {
    if let Some(shared) = SHARED.get() {
        if let Ok(mut s) = shared.lock() {
            // Only the first prompt sets the message: the server repeats AuthNeeded every
            // Hello resend, and that must not wipe an error (or "logging in...") the player
            // is reading.
            if s.login.is_none() {
                s.login = Some(LoginForm::new(text));
            }
            s.dirty = true;
        }
    }
}

/// B125: the server's answer to a login or registration. `ok` shows the Play line.
pub fn login_result(ok: bool, text: &str) {
    if let Some(shared) = SHARED.get() {
        if let Ok(mut s) = shared.lock() {
            if let Some(form) = s.login.as_mut() {
                form.busy = false;
                form.message = text.to_string();
                if ok {
                    form.play = true;
                    // Never keep the password on screen once it is in.
                    form.password.clear();
                }
            }
            s.dirty = true;
        }
    }
}

/// B125: logins the player submitted since the last call (username, password, register).
pub fn drain_login() -> Vec<(String, String, bool)> {
    SHARED
        .get()
        .and_then(|shared| {
            shared
                .lock()
                .ok()
                .map(|mut s| std::mem::take(&mut s.login_outbox))
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Keyboard hook
// ---------------------------------------------------------------------------

struct HookState {
    shared: Arc<Mutex<ChatShared>>,
    /// Keys currently held, to tell repeats from the first press.
    pressed: Mutex<HashSet<u32>>,
    /// Keys whose key-down we swallowed; their key-up must be swallowed too.
    swallowed: Mutex<HashSet<u32>>,
}

static HOOK_STATE: OnceLock<HookState> = OnceLock::new();

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    }
    let Some(state) = HOOK_STATE.get() else {
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    };

    let kb = unsafe {
        &*(lparam as *const windows_sys::Win32::UI::WindowsAndMessaging::KBDLLHOOKSTRUCT)
    };
    let vk = kb.vkCode;
    let message = wparam as u32;
    let down = message == WM_KEYDOWN || message == WM_SYSKEYDOWN;
    let up = message == WM_KEYUP || message == WM_SYSKEYUP;
    if !down && !up {
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    }

    let swallow = if down {
        let first = state
            .pressed
            .lock()
            .map(|mut keys| keys.insert(vk))
            .unwrap_or(false);
        let swallow = handle_key(state, vk, kb.scanCode, first);
        if swallow {
            if let Ok(mut keys) = state.swallowed.lock() {
                keys.insert(vk);
            }
        }
        swallow
    } else {
        if let Ok(mut keys) = state.pressed.lock() {
            keys.remove(&vk);
        }
        // Swallow the release of a key the game never saw pressed.
        state
            .swallowed
            .lock()
            .map(|mut keys| keys.remove(&vk))
            .unwrap_or(false)
    };

    if swallow {
        1 as LRESULT
    } else {
        CallNextHookEx(HHOOK::default(), code, wparam, lparam)
    }
}

/// Decide what one key press does. Returns `true` when the event must not reach the game.
unsafe fn handle_key(state: &HookState, vk: u32, scan: u32, first: bool) -> bool {
    if !foreground_in_our_process() {
        return false;
    }
    let Ok(mut chat) = state.shared.lock() else {
        return false;
    };

    // B125: the account window is modal: every key goes to it while it is up, except the
    // window-manager combos (Alt+Tab / Alt+F4), which must keep working.
    if chat.login.is_some() {
        let alt = modifier_down(VK_MENU);
        if vk == VK_LMENU as u32 || vk == VK_RMENU as u32 || vk == VK_MENU as u32 {
            return false;
        }
        if alt && (vk == VK_TAB as u32 || vk == VK_F4 as u32) {
            return false;
        }
        login_key(&mut chat, vk, scan, first);
        return true;
    }

    if !chat.open {
        if chat.chat_on
            && first
            && vk == VK_T as u32
            && !modifier_down(VK_CONTROL)
            && !modifier_down(VK_MENU)
        {
            chat.open = true;
            chat.dirty = true;
            return true;
        }
        return false;
    }

    // Chat is open: every key belongs to it while the game has focus,
    // except the window-manager combos (Alt+Tab / Alt+F4) which must keep working.
    let ctrl = modifier_down(VK_CONTROL);
    let alt = modifier_down(VK_MENU);
    // Alt itself and the window-manager combos must reach the OS.
    if vk == VK_LMENU as u32 || vk == VK_RMENU as u32 || vk == VK_MENU as u32 {
        return false;
    }
    if alt && (vk == VK_TAB as u32 || vk == VK_F4 as u32) {
        return false;
    }

    if first && vk == VK_RETURN as u32 {
        chat.submit();
    } else if first && vk == VK_ESCAPE as u32 {
        chat.cancel();
    } else if first && vk == VK_UP as u32 {
        // Walk back through the last few lines without leaving the input.
        chat.scroll_up();
    } else if first && vk == VK_DOWN as u32 {
        chat.scroll_down();
    } else if vk == VK_BACK as u32 {
        chat.input.pop();
        chat.dirty = true;
    } else if first && ctrl && vk == VK_V as u32 {
        if let Some(text) = clipboard_text() {
            chat.append_text(&text);
        }
    } else if first && vk == VK_TAB as u32 {
        // Swallow Tab to not switch players in game
        chat.dirty = true;
        return true;
    } else if first && vk == VK_V as u32 && !ctrl && !alt {
        // 'V' key without modifiers - append 'v'
        chat.append_text("v");
        chat.dirty = true;
        return true;
    } else if !ctrl && !alt {
        if let Some(text) = translate_key(vk, scan) {
            chat.append_text(&text);
            chat.dirty = true;
            return true;
        }
    }
    // Swallow all other keys while chat is open
    true
}

/// B125: one key for the account window. Typed text goes to the active field; Tab switches
/// fields; Enter logs in (or, once the server said yes, is the Play button); F2 registers.
fn login_key(chat: &mut ChatShared, vk: u32, scan: u32, first: bool) {
    chat.dirty = true;
    if chat.login.as_ref().is_some_and(|f| f.play) {
        // The Play button: Enter (or Space) closes the window; the game is already running.
        if first && (vk == VK_RETURN as u32 || vk == VK_SPACE as u32) {
            chat.login = None;
        }
        return;
    }
    let Some(form) = chat.login.as_mut() else {
        return;
    };
    let ctrl = modifier_down(VK_CONTROL);
    let alt = modifier_down(VK_MENU);
    match vk {
        v if v == VK_BACK as u32 => {
            form.field_mut().pop();
        }
        v if first && v == VK_TAB as u32 => {
            form.field = match form.field {
                LoginField::Username => LoginField::Password,
                LoginField::Password => LoginField::Username,
            };
        }
        v if first && v == VK_RETURN as u32 => {
            if let Some(req) = form.submit() {
                chat.login_outbox.push(req);
            }
        }
        v if first && v == VK_F2 as u32 => {
            form.register = true;
            form.message = "register a new account (F3: log in)".into();
        }
        v if first && v == VK_F3 as u32 => {
            form.register = false;
            form.message = "log in (F2: register)".into();
        }
        _ if !ctrl && !alt => {
            // SAFETY: the keyboard layout of the foreground window, as chat input does.
            if let Some(text) = unsafe { translate_key(vk, scan) } {
                let max = form.field_max();
                let field = form.field_mut();
                for ch in text.chars() {
                    if field.chars().count() < max {
                        field.push(ch);
                    }
                }
            }
        }
        _ => {}
    }
}

fn modifier_down(key: windows_sys::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY) -> bool {
    unsafe { (GetAsyncKeyState(key as i32) as u16 & 0x8000) != 0 }
}

/// B125: mouse clicks for the account window. Like the keyboard hook, it exists because the
/// game keeps focus: our window is click-through, so a left click is taken here, mapped into
/// the window with [`ChatShared::window_rect`], and never reaches the game while the window is
/// up. With no account window (or the game not in front) every click passes through.
unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    }
    let Some(state) = HOOK_STATE.get() else {
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    };
    let msg = wparam as u32;
    let (down, up) = (msg == WM_LBUTTONDOWN, msg == WM_LBUTTONUP);
    if !down && !up {
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    }
    let Ok(mut chat) = state.shared.lock() else {
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    };
    if chat.login.is_none() || !foreground_in_our_process() {
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    }
    if down {
        // SAFETY: a WH_MOUSE_LL callback's lparam is an MSLLHOOKSTRUCT.
        let at = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
        if let Some((x, y, _, _)) = chat.window_rect {
            login_click(&mut chat, at.pt.x - x, at.pt.y - y);
        }
    }
    1 as LRESULT
}

/// Translate a virtual key into text using the foreground window's layout
/// (so Cyrillic and other layouts type their real characters).
unsafe fn translate_key(vk: u32, scan: u32) -> Option<String> {
    let mut keys = [0u8; 256];
    for key in [VK_SHIFT, VK_LSHIFT, VK_RSHIFT, VK_CONTROL, VK_MENU] {
        if modifier_down(key) {
            keys[key as usize] = 0x80;
        }
    }
    if GetKeyState(VK_CAPITAL as i32) & 1 != 0 {
        keys[VK_CAPITAL as usize] = 0x01;
    }

    let fg = GetForegroundWindow();
    let mut pid: u32 = 0;
    let layout = GetKeyboardLayout(GetWindowThreadProcessId(fg, &mut pid));

    let mut buf = [0u16; 8];
    let n = ToUnicodeEx(
        vk,
        scan,
        keys.as_ptr(),
        buf.as_mut_ptr(),
        buf.len() as i32,
        0,
        layout,
    );
    if n <= 0 {
        return None;
    }
    let text = String::from_utf16_lossy(&buf[..n as usize]);
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// UTF-16 clipboard text, if the clipboard holds any.
unsafe fn clipboard_text() -> Option<String> {
    if OpenClipboard(HWND::default()) == 0 {
        return None;
    }
    let mut result = None;
    if IsClipboardFormatAvailable(CF_UNICODETEXT_ID) != 0 {
        let handle = GetClipboardData(CF_UNICODETEXT_ID);
        if !handle.is_null() {
            let ptr = GlobalLock(handle) as *const u16;
            if !ptr.is_null() {
                let mut len = 0usize;
                while *ptr.add(len) != 0 {
                    len += 1;
                }
                result = Some(String::from_utf16_lossy(std::slice::from_raw_parts(
                    ptr, len,
                )));
                let _ = GlobalUnlock(handle);
            }
        }
    }
    let _ = CloseClipboard();
    result
}

fn foreground_in_our_process() -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, &mut pid);
        pid == GetCurrentProcessId()
    }
}

// ---------------------------------------------------------------------------
// Overlay window
// ---------------------------------------------------------------------------

unsafe fn overlay_main(shared: Arc<Mutex<ChatShared>>, log: impl Fn(String)) {
    let inst = GetModuleHandleW(std::ptr::null());
    let class_name = wide(CLASS);

    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wndproc),
        hInstance: inst,
        lpszClassName: class_name.as_ptr(),
        ..std::mem::zeroed()
    };
    if RegisterClassExW(&wc) == 0 {
        log("chat: RegisterClassExW failed".into());
        return;
    }

    // Find larp's window to own ours
    let owner = loop {
        if let Some(h) = find_larp_window(std::ptr::null_mut()) {
            break h;
        }
        std::thread::sleep(Duration::from_millis(500));
    };

    let hwnd = CreateWindowExW(
        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
        class_name.as_ptr(),
        class_name.as_ptr(),
        WS_POPUP,
        0,
        0,
        1,
        1,
        owner,
        std::ptr::null_mut(),
        inst,
        std::ptr::null(),
    );
    if hwnd.is_null() {
        log("chat: CreateWindowExW failed".into());
        return;
    };

    let _ = HOOK_STATE.set(HookState {
        shared: Arc::clone(&shared),
        pressed: Mutex::new(HashSet::new()),
        swallowed: Mutex::new(HashSet::new()),
    });
    let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), inst, 0);
    if hook.is_null() {
        log("chat: SetWindowsHookExW failed".into());
        return;
    };
    // The account window's clicks (B125). Without it the window still works from the keyboard.
    let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), inst, 0);
    if mouse.is_null() {
        log("chat: mouse hook failed; the account window is keyboard only".into());
    }

    let shared = &HOOK_STATE.get().expect("hook state was just set").shared;

    let mut renderer: Option<Renderer> = None;
    let mut renderer_size: Option<(i32, i32)> = None;
    let mut window_rect: Option<(i32, i32, i32, i32)> = None;
    let mut visible = false;
    let mut blink_on = true;
    let mut blink_switched = Instant::now();

    log("chat: overlay started".into());

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        // Pump the thread's message queue; the low-level hook is delivered here.
        while unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        // Follow larp's window each pass: it can move or resize (and the overlay must not chase
        // itself), but only reposition when the client rectangle actually changed.
        let game = match find_larp_window(hwnd) {
            Some(h) => h,
            None => {
                hide(&mut visible, hwnd);
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };

        let Some(rect) = client_rect(game) else {
            hide(&mut visible, hwnd);
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        let (x, y, w, h) = rect;
        if window_rect != Some(rect) {
            let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
            window_rect = Some(rect);
        }

        if !game_in_foreground(game) {
            hide(&mut visible, hwnd);
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }

        if blink_switched.elapsed() >= BLINK {
            blink_switched = Instant::now();
            blink_on = !blink_on;
            if let Ok(mut s) = shared.lock() {
                s.dirty = true;
            }
        }

        let (action, click) = {
            let Ok(mut s) = shared.lock() else {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            };
            // The mouse hook turns a click into a position inside this window.
            s.window_rect = Some(rect);
            let click = std::mem::take(&mut s.click_pending);
            // A login whose answer never came (an unreliable packet was lost) goes again.
            if let Some(form) = s.login.as_mut() {
                if form.busy && form.sent_at.is_none_or(|t| t.elapsed() >= LOGIN_RESEND) {
                    form.sent_at = Some(Instant::now());
                    let req = (
                        form.username.trim().to_string(),
                        form.password.clone(),
                        form.register,
                    );
                    s.login_outbox.push(req);
                }
            }
            let has_lines = s.has_visible_lines();
            let draw = if (s.open || s.login.is_some() || has_lines) && s.dirty {
                s.dirty = false;
                Some(match &s.login {
                    // The account window is its own full-screen design, not chat rows.
                    Some(form) => Draw::Login(form.clone()),
                    None => Draw::Chat(build_rows(&s, blink_on)),
                })
            } else {
                None
            };
            (draw, click)
        };
        if click {
            play_click();
        }

        let show = shared
            .lock()
            .map(|s| s.open || s.login.is_some() || s.has_visible_lines())
            .unwrap_or(false);
        if !show {
            hide(&mut visible, hwnd);
        } else {
            if !visible {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                visible = true;
            }
            if let Some(action) = action {
                if renderer_size != Some((w, h)) {
                    renderer = Renderer::new(hwnd, w, h);
                    renderer_size = Some((w, h));
                }
                if let Some(r) = renderer.as_mut() {
                    match action {
                        Draw::Chat(rows) => r.render(&rows),
                        Draw::Login(form) => r.render_login(&form, blink_on),
                    }
                }
            }
        }

        std::thread::sleep(Duration::from_millis(FRAME_MS));
    }
}

fn hide(visible: &mut bool, hwnd: HWND) {
    if *visible {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        *visible = false;
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn game_in_foreground(game: HWND) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg == game {
            return true;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, &mut pid);
        pid == GetCurrentProcessId()
    }
}

struct FindWindowCtx {
    pid: u32,
    exclude: HWND,
    best: HWND,
    best_area: i64,
}

unsafe extern "system" fn enum_window(hwnd: HWND, lparam: LPARAM) -> i32 {
    let ctx = unsafe { &mut *(lparam as *mut FindWindowCtx) };
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    if pid != ctx.pid || hwnd == ctx.exclude || unsafe { IsWindowVisible(hwnd) } == 0 {
        return 1;
    }
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if unsafe { GetClientRect(hwnd, &mut rect) } == 0 {
        return 1;
    }
    let area = (rect.right - rect.left) as i64 * (rect.bottom - rect.top) as i64;
    if area > ctx.best_area {
        ctx.best_area = area;
        ctx.best = hwnd;
    }
    1
}

/// Largest visible top-level window of this process, excluding our own `exclude` overlay.
fn find_larp_window(exclude: HWND) -> Option<HWND> {
    let mut ctx = FindWindowCtx {
        pid: unsafe { GetCurrentProcessId() },
        exclude,
        best: std::ptr::null_mut(),
        best_area: 0,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_window), &mut ctx as *mut _ as LPARAM);
    }
    if ctx.best.is_null() {
        None
    } else {
        Some(ctx.best)
    }
}

/// Screen-space client rectangle of `hwnd`: `(x, y, width, height)`.
fn client_rect(hwnd: HWND) -> Option<(i32, i32, i32, i32)> {
    unsafe {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if GetClientRect(hwnd, &mut rect) == 0 {
            return None;
        }
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        if w <= 0 || h <= 0 {
            return None;
        }
        let mut origin = POINT { x: 0, y: 0 };
        if ClientToScreen(hwnd, &mut origin) == 0 {
            return None;
        }
        Some((origin.x, origin.y, w, h))
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ---------------------------------------------------------------------------
// GDI renderer
// ---------------------------------------------------------------------------

/// One run of text drawn in one colour.
struct Segment {
    text: String,
    color: (u32, u32, u32),
}

/// One line of the overlay. Message lines have a single segment; the input
/// line has an accent prompt plus the typed text.
struct Row {
    segments: Vec<Segment>,
    /// The input line gets a lighter background strip.
    input: bool,
}

impl Row {
    fn message(text: String, color: (u32, u32, u32)) -> Self {
        Self {
            segments: vec![Segment { text, color }],
            input: false,
        }
    }
}

/// What the overlay thread draws this pass: the chat box, or the account window.
enum Draw {
    Chat(Vec<Row>),
    Login(LoginForm),
}

/// Turn the shared chat state into rows ready for the renderer.
fn build_rows(shared: &ChatShared, blink_on: bool) -> Vec<Row> {
    let mut rows: Vec<Row> = shared
        .visible_lines()
        .into_iter()
        .map(|line| {
            let color = if line.is_system {
                SYSTEM_COLOR
            } else {
                TEXT_COLOR
            };
            Row::message(line.text, color)
        })
        .collect();

    if shared.open {
        let cursor = if blink_on { "|" } else { " " };
        rows.push(Row {
            segments: vec![
                Segment {
                    text: "> ".into(),
                    color: ACCENT_COLOR,
                },
                Segment {
                    text: format!("{}{cursor}", shared.input),
                    color: TEXT_COLOR,
                },
            ],
            input: true,
        });
    }
    rows
}

/// Geometry of the chat box in overlay coordinates.
struct BoxGeom {
    x0: i32,
    y0: i32,
    w: i32,
    h: i32,
    radius: i32,
    input_y0: i32,
    input_y1: i32,
    scale: f32,
}

/// Rounded-corner coverage (0..=255) for a pixel inside the box.
fn corner_coverage(x: i32, y: i32, w: i32, h: i32, r: i32) -> u32 {
    if r <= 0 {
        return 255;
    }
    let cx = if x < r {
        Some(r)
    } else if x >= w - r {
        Some(w - r)
    } else {
        None
    };
    let cy = if y < r {
        Some(r)
    } else if y >= h - r {
        Some(h - r)
    } else {
        None
    };
    match (cx, cy) {
        (Some(cx), Some(cy)) => {
            let dx = (x - cx) as f32;
            let dy = (y - cy) as f32;
            let d = (dx * dx + dy * dy).sqrt();
            ((r as f32 - d + 0.5).clamp(0.0, 1.0) * 255.0) as u32
        }
        _ => 255,
    }
}

/// Colour + alpha of the box background at a screen pixel.
fn background_at(g: &BoxGeom, px: i32, py: i32) -> (u32, u32, u32, u32) {
    let lx = px - g.x0;
    let ly = py - g.y0;
    if lx < 0 || ly < 0 || lx >= g.w || ly >= g.h {
        return (0, 0, 0, 0);
    }
    let coverage = corner_coverage(lx, ly, g.w, g.h, g.radius);
    if coverage == 0 {
        return (0, 0, 0, 0);
    }

    // Subtle vertical gradient: a bit denser at the bottom.
    let t = ly as f32 / g.h.max(1) as f32;
    let mut alpha = BG_ALPHA_TOP as f32 + (BG_ALPHA_BOTTOM - BG_ALPHA_TOP) as f32 * t;
    if py >= g.input_y0 && py < g.input_y1 {
        alpha += 22.0;
    }

    // Accent bar on the left edge, inset past the rounded corners.
    let bar_w = (3.0 * g.scale) as i32;
    let in_bar = lx < bar_w && ly >= g.radius && ly < g.h - g.radius;
    let (r, gr, b, a) = if in_bar {
        (ACCENT_COLOR.0, ACCENT_COLOR.1, ACCENT_COLOR.2, 225.0)
    } else {
        (BG_COLOR.0, BG_COLOR.1, BG_COLOR.2, alpha.min(255.0))
    };

    let a = a * coverage as f32 / 255.0;
    (r, gr, b, a as u32)
}

/// Alpha-over one text pixel (`m` = glyph coverage) onto a premultiplied
/// BGRA destination.
unsafe fn blend_text(dst: *mut u32, m: u32, fg: (u32, u32, u32)) {
    let d = unsafe { *dst };
    let da = (d >> 24) & 0xFF;
    let dr = (d >> 16) & 0xFF;
    let dg = (d >> 8) & 0xFF;
    let db = d & 0xFF;

    let inv = 255 - m;
    let oa = m + da * inv / 255;
    let or = fg.0 * m / 255 + dr * inv / 255;
    let og = fg.1 * m / 255 + dg * inv / 255;
    let ob = fg.2 * m / 255 + db * inv / 255;
    unsafe { *dst = (oa << 24) | (or << 16) | (og << 8) | ob };
}

/// Short synthesized "click" played when a chat line is sent.
fn click_wav() -> &'static [u8] {
    static WAV: OnceLock<Vec<u8>> = OnceLock::new();
    WAV.get_or_init(|| {
        const RATE: u32 = 44_100;
        let count = (RATE as usize) * 35 / 1000; // 35 ms
        let mut samples = Vec::with_capacity(count);
        for i in 0..count {
            let t = i as f32 / RATE as f32;
            let envelope = (-t * 140.0).exp();
            let tone = (2.0 * std::f32::consts::PI * 1500.0 * t).sin() * 0.6
                + (2.0 * std::f32::consts::PI * 700.0 * t).sin() * 0.4;
            samples.push((tone * envelope * 0.18 * i16::MAX as f32) as i16);
        }

        let data_len = (samples.len() * 2) as u32;
        let mut wav = Vec::with_capacity(44 + data_len as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&RATE.to_le_bytes());
        wav.extend_from_slice(&(RATE * 2).to_le_bytes()); // byte rate
        wav.extend_from_slice(&2u16.to_le_bytes()); // block align
        wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for sample in samples {
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        wav
    })
}

fn play_click() {
    let wav = click_wav();
    unsafe {
        let _ = PlaySoundW(
            wav.as_ptr() as *const u16,
            std::ptr::null_mut(),
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        );
    }
}

struct Renderer {
    hwnd: HWND,
    width: i32,
    height: i32,
    scale: f32,
    line_h: i32,
    mem_dc: HDC,
    color_bmp: windows_sys::Win32::Graphics::Gdi::HBITMAP,
    color_bits: *mut u32,
    mask_dc: HDC,
    mask_bmp: windows_sys::Win32::Graphics::Gdi::HBITMAP,
    mask_bits: *mut u32,
    old_color: HGDIOBJ,
    old_mask: HGDIOBJ,
    font: HFONT,
    /// Big bold font of the account window's title.
    title_font: HFONT,
    /// Bold font of the account window's buttons.
    mid_font: HFONT,
    /// Font of the text typed into the account window's fields (as tall as the field allows).
    field_font: HFONT,
    old_font: HGDIOBJ,
    /// Rows cleared last frame (full width), so the next clear can cover both
    /// the old and the new box without wiping the whole screen.
    cleared_y0: i32,
    cleared_h: i32,
    /// The account window was drawn last: the next chat frame must wipe the whole screen
    /// first, or the login screen's pixels would stay around the small chat box.
    login_drawn: bool,
}

impl Renderer {
    unsafe fn new(hwnd: HWND, width: i32, height: i32) -> Option<Self> {
        let mem_dc = unsafe { CreateCompatibleDC(0 as HDC) };
        let mask_dc = unsafe { CreateCompatibleDC(0 as HDC) };
        let (color_bmp, color_bits) = unsafe { create_dib(width, height) }?;
        let (mask_bmp, mask_bits) = unsafe { create_dib(width, height) }?;
        let old_color = unsafe { SelectObject(mem_dc, color_bmp) };
        let old_mask = unsafe { SelectObject(mask_dc, mask_bmp) };

        let scale = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32 / 96.0;
        let font_h = (15.0 * scale) as i32;
        let face = wide("Segoe UI");
        let font = unsafe {
            CreateFontW(
                -font_h,
                0,
                0,
                0,
                FW_NORMAL as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                0,
                0,
                ANTIALIASED_QUALITY as u32,
                (DEFAULT_PITCH | FF_DONTCARE) as u32,
                face.as_ptr(),
            )
        };
        // The account window's title and button fonts, same face as the chat.
        let make = |height: f32, weight: i32| unsafe {
            CreateFontW(
                -(height * scale) as i32,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                0,
                0,
                ANTIALIASED_QUALITY as u32,
                (DEFAULT_PITCH | FF_DONTCARE) as u32,
                face.as_ptr(),
            )
        };
        let (title_font, mid_font, field_font) = (
            make(34.0, FW_BOLD as i32),
            make(20.0, FW_BOLD as i32),
            make(26.0, FW_NORMAL as i32),
        );
        let old_font = unsafe { SelectObject(mask_dc, font) };
        unsafe {
            SetBkMode(mask_dc, TRANSPARENT as i32);
            SetTextColor(mask_dc, rgb(255, 255, 255));
        }

        Some(Self {
            hwnd,
            width,
            height,
            scale,
            line_h: (font_h as f32 * 1.35) as i32,
            mem_dc,
            color_bmp,
            color_bits,
            mask_dc,
            mask_bmp,
            mask_bits,
            old_color,
            old_mask,
            font,
            title_font,
            mid_font,
            field_font,
            old_font,
            cleared_y0: 0,
            cleared_h: 0,
            login_drawn: false,
        })
    }

    unsafe fn render(&mut self, rows: &[Row]) {
        if self.login_drawn {
            // Coming back from the account window (closed): its full-screen drawing must go.
            self.login_drawn = false;
            unsafe { self.clear_all() };
        }
        unsafe { self.compose(rows) };
        unsafe { self.present() };
    }

    /// Push the composed pixels to the layered window.
    unsafe fn present(&mut self) {
        let size = SIZE {
            cx: self.width,
            cy: self.height,
        };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = unsafe {
            UpdateLayeredWindow(
                self.hwnd,
                0 as HDC,
                std::ptr::null(),
                &size as *const SIZE,
                self.mem_dc,
                &src as *const POINT,
                0u32 as COLORREF,
                &blend as *const BLENDFUNCTION,
                ULW_ALPHA,
            )
        };
    }

    /// Draw background and text into the DIB (no window update).
    unsafe fn compose(&mut self, rows: &[Row]) {
        if rows.is_empty() {
            // The last line's TTL ran out: wipe the previous box, or its pixels would stay on screen
            // forever (the DIB is only updated when something is drawn).
            if self.cleared_h > 0 {
                let offset = self.cleared_y0 as usize * self.width as usize * 4;
                let len = self.cleared_h as usize * self.width as usize * 4;
                unsafe {
                    std::ptr::write_bytes((self.mask_bits as *mut u8).add(offset), 0, len);
                    std::ptr::write_bytes((self.color_bits as *mut u8).add(offset), 0, len);
                }
                self.cleared_h = 0;
            }
            return;
        }
        let w = self.width;
        let h = self.height;
        let scale = self.scale;
        let margin = (18.0 * scale) as i32;
        let pad = (10.0 * scale) as i32;

        // Measure the widest row (sum of its segments).
        let mut max_w = 0;
        for row in rows {
            let mut x = 0;
            for seg in &row.segments {
                x += unsafe { text_width(self.mask_dc, &seg.text) };
            }
            max_w = max_w.max(x);
        }

        // Keep the box readable even when the history is empty.
        let min_w = ((w as f32) * 0.38).clamp(340.0 * scale, 760.0 * scale) as i32;
        let box_w = (max_w + pad * 2).max(min_w).min((w - margin * 2).max(1));
        let box_h = rows.len() as i32 * self.line_h + pad * 2;
        let x0 = margin.min((w - 1).max(0));
        let y0 = (h - margin - box_h).max(0);

        // Clear the union of the previous and the current box rows.
        let clear_y0 = self.cleared_y0.min(y0);
        let clear_y1 = (self.cleared_y0 + self.cleared_h).max(y0 + box_h).min(h);
        if clear_y1 > clear_y0 {
            let offset = clear_y0 as usize * w as usize * 4;
            let len = (clear_y1 - clear_y0) as usize * w as usize * 4;
            unsafe {
                std::ptr::write_bytes((self.mask_bits as *mut u8).add(offset), 0, len);
                std::ptr::write_bytes((self.color_bits as *mut u8).add(offset), 0, len);
            }
        }
        self.cleared_y0 = y0;
        self.cleared_h = box_h;

        let input_index = rows.iter().position(|r| r.input);
        let input_y0 = input_index
            .map(|i| y0 + pad + i as i32 * self.line_h)
            .unwrap_or(-1);
        let geom = BoxGeom {
            x0,
            y0,
            w: box_w,
            h: box_h,
            radius: (7.0 * scale) as i32,
            input_y0,
            input_y1: input_y0 + self.line_h,
            scale,
        };

        // Background: rounded box, soft gradient, accent bar, input strip.
        for y in y0..(y0 + box_h).min(h) {
            for x in x0..(x0 + box_w).min(w) {
                let (r, g, b, a) = background_at(&geom, x, y);
                if a == 0 {
                    continue;
                }
                let idx = (y as usize) * (w as usize) + x as usize;
                let px = (a << 24) | ((r * a / 255) << 16) | ((g * a / 255) << 8) | (b * a / 255);
                unsafe {
                    *self.color_bits.add(idx) = px;
                }
            }
        }

        // Text: one segment at a time, so every segment can have its own colour.
        for (i, row) in rows.iter().enumerate() {
            let band_y0 = y0 + pad + i as i32 * self.line_h;
            let band_y1 = (band_y0 + self.line_h).min(h);
            let mut x = x0 + pad;

            for seg in &row.segments {
                let seg_w = unsafe { text_width(self.mask_dc, &seg.text) };
                let wide_text: Vec<u16> = seg.text.encode_utf16().collect();

                // Clear this band in the mask, draw the segment, composite it.
                for y in band_y0..band_y1 {
                    unsafe {
                        std::ptr::write_bytes(
                            self.mask_bits.add(y as usize * w as usize),
                            0,
                            w as usize,
                        );
                    }
                }
                unsafe {
                    let _ = TextOutW(
                        self.mask_dc,
                        x,
                        band_y0,
                        wide_text.as_ptr(),
                        wide_text.len() as i32,
                    );
                }
                for y in band_y0..band_y1 {
                    for px in x.max(x0)..(x + seg_w).min(x0 + box_w).min(w) {
                        let idx = (y as usize) * (w as usize) + px as usize;
                        let m = unsafe { (*self.mask_bits.add(idx) >> 16) & 0xFF };
                        if m > 0 {
                            unsafe { blend_text(self.color_bits.add(idx), m, seg.color) };
                        }
                    }
                }
                x += seg_w;
            }
        }
    }

    // ---- B125: the full-screen account window ----

    /// Wipes both DIBs: the account window redraws every pixel it wants.
    unsafe fn clear_all(&mut self) {
        let len = self.width as usize * self.height as usize * 4;
        unsafe {
            std::ptr::write_bytes(self.mask_bits as *mut u8, 0, len);
            std::ptr::write_bytes(self.color_bits as *mut u8, 0, len);
        }
    }

    /// One pixel, alpha-over, with coverage `m` (0..255) of `color`.
    unsafe fn put(&mut self, x: i32, y: i32, color: (u32, u32, u32), m: u32) {
        if m == 0 || x < 0 || y < 0 || x >= self.width || y >= self.height {
            return;
        }
        let idx = y as usize * self.width as usize + x as usize;
        unsafe { blend_text(self.color_bits.add(idx), m, color) };
    }

    /// Fills a rectangle with `color` at `alpha` (0..255), corners rounded by `radius`.
    unsafe fn fill_rect(
        &mut self,
        r: (i32, i32, i32, i32),
        color: (u32, u32, u32),
        alpha: u32,
        radius: i32,
    ) {
        let (x0, y0, w, h) = r;
        for y in 0..h {
            for x in 0..w {
                let cov = corner_coverage(x, y, w, h, radius);
                if cov == 0 {
                    continue;
                }
                unsafe { self.put(x0 + x, y0 + y, color, cov * alpha / 255) };
            }
        }
    }

    /// Width of `text` in `font` pixels (the mask DC measures it, as `text_at` draws it).
    unsafe fn measure(&self, text: &str, font: HFONT) -> i32 {
        unsafe {
            SelectObject(self.mask_dc, font);
            text_width(self.mask_dc, text)
        }
    }

    /// One line's height in `font` (measured on "Ag", so empty text has one too).
    unsafe fn line_height(&self, font: HFONT) -> i32 {
        unsafe {
            SelectObject(self.mask_dc, font);
            let probe: Vec<u16> = "Ag".encode_utf16().collect();
            let mut size = SIZE { cx: 0, cy: 0 };
            GetTextExtentPoint32W(self.mask_dc, probe.as_ptr(), probe.len() as i32, &mut size);
            size.cy
        }
    }

    /// Draws `text` at (x, y), clipped to the window, and returns its width. (x, y) must be
    /// inside; the glyph band is cleared from the mask first, so old text under it can't ghost.
    unsafe fn text_at(
        &mut self,
        text: &str,
        x: i32,
        y: i32,
        color: (u32, u32, u32),
        font: HFONT,
    ) -> i32 {
        if text.is_empty() || x < 0 || y < 0 || x >= self.width || y >= self.height {
            return 0;
        }
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            SelectObject(self.mask_dc, font);
            let mut size = SIZE { cx: 0, cy: 0 };
            GetTextExtentPoint32W(self.mask_dc, wide.as_ptr(), wide.len() as i32, &mut size);
            let (tw, th) = (size.cx, size.cy);
            for row in y..(y + th).min(self.height) {
                std::ptr::write_bytes(
                    self.mask_bits
                        .add(row as usize * self.width as usize + x as usize),
                    0,
                    tw.min(self.width - x) as usize,
                );
            }
            TextOutW(self.mask_dc, x, y, wide.as_ptr(), wide.len() as i32);
            for row in y..(y + th).min(self.height) {
                for col in x..(x + tw).min(self.width) {
                    let idx = row as usize * self.width as usize + col as usize;
                    let m = (*self.mask_bits.add(idx) >> 16) & 0xFF;
                    if m > 0 {
                        blend_text(self.color_bits.add(idx), m, color);
                    }
                }
            }
            tw
        }
    }

    /// One input field of the account window: label above, box with a border (accent when it
    /// has the keyboard), the text, and a caret while focused.
    #[allow(clippy::too_many_arguments)]
    unsafe fn login_field(
        &mut self,
        r: (i32, i32, i32, i32),
        label_at: (i32, i32),
        label: &str,
        text: &str,
        focused: bool,
        caret: bool,
        font: HFONT,
        scale: f32,
    ) {
        let (x, y, w, h) = r;
        let label_font = self.font;
        unsafe { self.text_at(label, label_at.0, label_at.1, (150, 156, 170), label_font) };
        let radius = (10.0 * scale) as i32;
        let border = if focused { ACCENT_COLOR } else { (64, 70, 90) };
        let th = unsafe { self.line_height(font) };
        // The text is centred in the field: the field is as tall as it is for the text to fit.
        let ty = y + (h - th) / 2;
        unsafe {
            // The border is a rounded ring: the outer rounded box in the border colour, the
            // inner one in the field colour. (Four straight strips left square corners.)
            self.fill_rect((x, y, w, h), border, 255, radius);
            let t = (2.0 * scale).max(1.0) as i32;
            self.fill_rect(
                (x + t, y + t, w - 2 * t, h - 2 * t),
                (22, 26, 38),
                255,
                (radius - t).max(0),
            );
            let pad = (14.0 * scale) as i32;
            let tw = self.text_at(text, x + pad, ty, TEXT_COLOR, font);
            if focused && caret {
                self.fill_rect(
                    (x + pad + tw + 2, ty, (2.0 * scale).max(1.0) as i32, th),
                    ACCENT_COLOR,
                    255,
                    0,
                );
            }
        }
    }

    /// A button: filled in the accent colour (primary) or outlined (secondary), label centred.
    unsafe fn login_button(
        &mut self,
        r: (i32, i32, i32, i32),
        text: &str,
        primary: bool,
        font: HFONT,
        scale: f32,
    ) {
        let (x, y, w, h) = r;
        let tw = unsafe { self.measure(text, font) };
        let th = unsafe { self.line_height(font) };
        let (tx, ty) = (x + (w - tw) / 2, y + (h - th) / 2);
        let radius = (10.0 * scale) as i32;
        unsafe {
            // Both buttons share one shape (same size, radius, centred label); only the fill
            // says which is primary.
            if primary {
                self.fill_rect(r, ACCENT_COLOR, 255, radius);
                self.text_at(text, tx, ty, (22, 24, 32), font);
            } else {
                self.fill_rect(r, (64, 70, 90), 255, radius);
                let t = (2.0 * scale).max(1.0) as i32;
                self.fill_rect(
                    (x + t, y + t, w - 2 * t, h - 2 * t),
                    (22, 26, 38),
                    255,
                    (radius - t).max(0),
                );
                self.text_at(text, tx, ty, (210, 214, 224), font);
            }
        }
    }

    /// The account window: the game dimmed, a centred panel with two fields and two buttons.
    unsafe fn render_login(&mut self, form: &LoginForm, blink_on: bool) {
        self.login_drawn = true;
        unsafe { self.compose_login(form, blink_on) };
        unsafe { self.present() };
    }

    unsafe fn compose_login(&mut self, form: &LoginForm, blink_on: bool) {
        let (title_font, mid_font, field_font, font) =
            (self.title_font, self.mid_font, self.field_font, self.font);
        let (w, h) = (self.width, self.height);
        let l = LoginLayout::for_size(w, h);
        let s = l.scale;
        unsafe { self.clear_all() };
        // Dim the game behind the window; the panel is drawn over it.
        for y in 0..h {
            for x in 0..w {
                unsafe { self.put(x, y, (6, 8, 14), 150) };
            }
        }
        unsafe { self.fill_rect(l.panel, (16, 19, 29), 245, (16.0 * s) as i32) };
        unsafe { self.text_at("ReVIved", l.title.0, l.title.1, ACCENT_COLOR, title_font) };
        let msg_color = if form.play {
            (140, 220, 150)
        } else if form.busy {
            (150, 156, 170)
        } else {
            (190, 196, 210)
        };
        unsafe { self.text_at(&form.message, l.message.0, l.message.1, msg_color, font) };

        let caret = blink_on && !form.busy;
        let masked: String = form.password.chars().map(|_| '*').collect();
        unsafe {
            self.login_field(
                l.user_box,
                l.user_label,
                "Account name",
                &form.username,
                form.field == LoginField::Username,
                caret,
                field_font,
                s,
            );
            self.login_field(
                l.pass_box,
                l.pass_label,
                "Password",
                &masked,
                form.field == LoginField::Password,
                caret,
                field_font,
                s,
            );
        }
        // The main button logs in, or is Play once the server said yes; the second registers.
        let (main, other) = if form.play {
            ("PLAY", "")
        } else if form.register {
            ("REGISTER", "LOG IN INSTEAD")
        } else {
            ("LOG IN", "REGISTER")
        };
        unsafe {
            self.login_button(l.login_btn, main, true, mid_font, s);
            if !other.is_empty() {
                self.login_button(l.register_btn, other, false, mid_font, s);
            }
        }
        let hint = if form.play {
            "Enter or a click on Play closes this window; the game goes on."
        } else {
            "Tab: next field   Enter: send   F2: register   F3: log in   (or click)"
        };
        unsafe { self.text_at(hint, l.hint.0, l.hint.1, (120, 126, 140), font) };
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem_dc, self.old_color);
            SelectObject(self.mask_dc, self.old_mask);
            SelectObject(self.mask_dc, self.old_font);
            let _ = DeleteObject(self.color_bmp);
            let _ = DeleteObject(self.mask_bmp);
            let _ = DeleteObject(self.font);
            let _ = DeleteObject(self.title_font);
            let _ = DeleteObject(self.mid_font);
            let _ = DeleteObject(self.field_font);
            let _ = DeleteDC(self.mem_dc);
            let _ = DeleteDC(self.mask_dc);
        }
    }
}

/// 32-bit top-down DIB: returns the bitmap and its pixel buffer.
unsafe fn create_dib(
    width: i32,
    height: i32,
) -> Option<(windows_sys::Win32::Graphics::Gdi::HBITMAP, *mut u32)> {
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB as u32,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [windows_sys::Win32::Graphics::Gdi::RGBQUAD {
            rgbBlue: 0,
            rgbGreen: 0,
            rgbRed: 0,
            rgbReserved: 0,
        }; 1],
    };

    let mut bits: *mut c_void = null_mut();
    let bmp =
        unsafe { CreateDIBSection(0 as HDC, &bmi, DIB_RGB_COLORS, &mut bits, 0 as HANDLE, 0) };
    if bmp.is_null() {
        return None;
    }
    Some((bmp, bits as *mut u32))
}

unsafe fn text_width(dc: HDC, text: &str) -> i32 {
    let wide_text: Vec<u16> = text.encode_utf16().collect();
    let mut size = SIZE { cx: 0, cy: 0 };
    unsafe { GetTextExtentPoint32W(dc, wide_text.as_ptr(), wide_text.len() as i32, &mut size) };
    size.cx
}

#[cfg(test)]
mod tests {
    use super::*;

    fn middle(r: (i32, i32, i32, i32)) -> (i32, i32) {
        (r.0 + r.2 / 2, r.1 + r.3 / 2)
    }

    #[test]
    fn login_layout_hit_test_matches_the_fields_and_buttons() {
        let l = LoginLayout::for_size(1920, 1080);
        assert_eq!(
            l.hit(middle(l.user_box).0, middle(l.user_box).1),
            Some(LoginHit::Username)
        );
        assert_eq!(
            l.hit(middle(l.pass_box).0, middle(l.pass_box).1),
            Some(LoginHit::Password)
        );
        assert_eq!(
            l.hit(middle(l.login_btn).0, middle(l.login_btn).1),
            Some(LoginHit::Login)
        );
        assert_eq!(
            l.hit(middle(l.register_btn).0, middle(l.register_btn).1),
            Some(LoginHit::Register)
        );
        assert_eq!(l.hit(5, 5), None, "outside the panel is no control");
        // The panel stays centred and inside a small window too (the scale shrinks).
        let small = LoginLayout::for_size(800, 600);
        assert!(small.panel.0 >= 0 && small.panel.1 >= 0);
        assert!(small.panel.0 + small.panel.2 <= 800 && small.panel.1 + small.panel.3 <= 600);
        assert!((small.panel.0 + small.panel.2 / 2 - 400).abs() <= 1);
    }

    #[test]
    fn login_clicks_focus_fields_and_submit() {
        let mut s = ChatShared::new();
        s.window_rect = Some((0, 0, 1920, 1080));
        s.login = Some(LoginForm::new("log in"));
        let l = LoginLayout::for_size(1920, 1080);
        // Clicking the password field moves the keyboard there.
        login_click(&mut s, middle(l.pass_box).0, middle(l.pass_box).1);
        assert_eq!(s.login.as_ref().unwrap().field, LoginField::Password);
        // Empty fields: the button says what is missing and nothing is sent.
        login_click(&mut s, middle(l.login_btn).0, middle(l.login_btn).1);
        assert!(s.login_outbox.is_empty());
        assert!(s.login.as_ref().unwrap().message.contains("name"));
        {
            let f = s.login.as_mut().unwrap();
            f.username = "choccy".into();
            f.password = "pw".into();
        }
        login_click(&mut s, middle(l.login_btn).0, middle(l.login_btn).1);
        assert_eq!(s.login_outbox, vec![("choccy".into(), "pw".into(), false)]);
        // A second click while the server checks it sends nothing more.
        login_click(&mut s, middle(l.login_btn).0, middle(l.login_btn).1);
        assert_eq!(s.login_outbox.len(), 1);
        // Register: the second button toggles the mode instead of sending.
        let f = s.login.as_mut().unwrap();
        f.busy = false;
        login_click(&mut s, middle(l.register_btn).0, middle(l.register_btn).1);
        assert!(s.login.as_ref().unwrap().register);
        // Once the server said yes, a click on the main button closes the window.
        s.login.as_mut().unwrap().play = true;
        login_click(&mut s, middle(l.login_btn).0, middle(l.login_btn).1);
        assert!(s.login.is_none());
    }

    #[test]
    fn input_is_capped_and_submits_once() {
        let mut s = ChatShared::new();
        s.open = true;
        s.append_text(&"x".repeat(MAX_CHAT_LEN + 10));
        assert_eq!(s.input.chars().count(), MAX_CHAT_LEN);

        s.submit();
        assert_eq!(s.outbox, vec!["x".repeat(MAX_CHAT_LEN)]);
        assert!(s.input.is_empty());
        assert!(!s.open);
    }

    #[test]
    fn blank_input_is_not_sent() {
        let mut s = ChatShared::new();
        s.open = true;
        s.append_text("   ");
        s.submit();
        assert!(s.outbox.is_empty());
    }

    #[test]
    fn control_chars_are_dropped() {
        let mut s = ChatShared::new();
        s.open = true;
        s.append_text("a\nb\tc");
        assert_eq!(s.input, "abc");
    }

    #[test]
    fn stored_lines_are_bounded() {
        let mut s = ChatShared::new();
        for i in 0..(MAX_STORED_LINES + 10) {
            s.push_line(&format!("line {i}"));
        }
        assert_eq!(s.lines.len(), MAX_STORED_LINES);
        assert_eq!(s.visible_lines().len(), MAX_VISIBLE_LINES);
    }

    #[test]
    fn system_message_color() {
        let mut s = ChatShared::new();
        s.push_line("[server] test");
        s.push_line("player msg");
        let lines = s.visible_lines();
        assert!(lines[0].is_system);
        assert!(!lines[1].is_system);
    }

    #[test]
    fn expired_lines_are_not_shown() {
        let mut s = ChatShared::new();
        s.push_line("old");
        if let Some(line) = s.lines.front_mut() {
            line.at = Instant::now() - LINE_TTL - Duration::from_secs(1);
        }
        assert!(s.visible_lines().is_empty());
        assert!(
            !s.has_visible_lines(),
            "an expired line must hide the window again"
        );
    }

    #[test]
    fn our_own_message_is_echoed_with_our_name() {
        // The server relays chat to everyone *except* the sender, so the overlay must echo it.
        let mut s = ChatShared::new();
        s.my_name = "snotyep".into();
        s.open = true;
        s.append_text("hello");
        s.submit();
        assert_eq!(s.visible_lines().last().unwrap().text, "[snotyep] hello");
    }

    #[test]
    fn scrolling_shows_older_lines_and_stops_at_the_oldest() {
        let mut s = ChatShared::new();
        for i in 0..(MAX_VISIBLE_LINES + 2) {
            s.push_line(&format!("line {i}"));
        }
        assert_eq!(
            s.visible_lines().last().unwrap().text,
            format!("line {}", MAX_VISIBLE_LINES + 1)
        );
        s.scroll_up();
        let older = s.visible_lines();
        // One line back: the window slides up by one, revealing line 1 and dropping the newest.
        assert_eq!(older.first().unwrap().text, "line 1");
        assert_eq!(
            older.last().unwrap().text,
            format!("line {MAX_VISIBLE_LINES}")
        );
        for _ in 0..100 {
            s.scroll_up();
        }
        let oldest = s.visible_lines();
        assert_eq!(oldest.len(), 1);
        assert_eq!(oldest[0].text, "line 0");
        s.scroll_down();
        assert_eq!(s.scroll_offset, 12);
    }
}
