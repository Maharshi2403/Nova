//! Minimal terminal layer for the interactive chat: raw mode (restored on every exit
//! path), terminal width, one stdin reader thread, and key decoding (arrows, Home/End,
//! Delete, Shift+Tab, Alt/Option+Enter, bracketed paste, lone Esc).

use std::{
    collections::VecDeque,
    io::{Read, Write},
    sync::{
        Arc, Mutex, OnceLock,
        mpsc::{Receiver, RecvTimeoutError, channel},
    },
    time::Duration,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    /// Alt/Option+Enter, Shift+Enter (kitty/CSI-u), or Ctrl+J: insert a newline.
    Newline,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    Tab,
    ShiftTab,
    Esc,
    Ctrl(char),
    Paste(String),
}

/// Raw mode: no echo, no line buffering, no signals (Ctrl-C arrives as a key).
/// Output processing stays on so `\n` still returns the carriage.
pub struct RawMode;

impl RawMode {
    pub fn enable() -> Option<Self> {
        if !platform::enable_raw() {
            return None;
        }
        print!("\x1b[?2004h"); // bracketed paste
        let _ = std::io::stdout().flush();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore();
            previous(info);
        }));
        Some(Self)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        restore();
    }
}

/// Put the terminal back as it was (safe to call more than once).
pub fn restore() {
    if platform::saved() {
        print!("\x1b[?2004l");
        let _ = std::io::stdout().flush();
        platform::restore();
    }
}

/// Terminal columns (80 when unknown).
pub fn width() -> usize {
    platform::width().filter(|w| *w > 0).unwrap_or(80)
}

#[cfg(unix)]
mod platform {
    use super::{Mutex, OnceLock};

    static ORIGINAL: OnceLock<Mutex<Option<libc::termios>>> = OnceLock::new();

    pub fn enable_raw() -> bool {
        // SAFETY: tcgetattr/tcsetattr on stdin with a zeroed, then filled, termios.
        unsafe {
            let mut term: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut term) != 0 {
                return false;
            }
            let slot = ORIGINAL.get_or_init(|| Mutex::new(None));
            slot.lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_or_insert(term);
            let mut raw = term;
            raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN);
            raw.c_iflag &= !(libc::IXON | libc::ICRNL);
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) == 0
        }
    }

    pub fn saved() -> bool {
        ORIGINAL
            .get()
            .is_some_and(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).is_some())
    }

    pub fn restore() {
        if let Some(slot) = ORIGINAL.get()
            && let Some(term) = *slot.lock().unwrap_or_else(|e| e.into_inner())
        {
            // SAFETY: restoring the attributes captured by `enable_raw`.
            unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &term);
            }
        }
    }

    pub fn width() -> Option<usize> {
        // SAFETY: TIOCGWINSZ fills a winsize struct for the stdout terminal.
        unsafe {
            let mut size: libc::winsize = std::mem::zeroed();
            (libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) == 0)
                .then_some(usize::from(size.ws_col))
        }
    }
}

/// Windows console: the same raw mode through console modes. Keys arrive as VT
/// sequences (`ENABLE_VIRTUAL_TERMINAL_INPUT`), so one decoder serves both platforms.
#[cfg(windows)]
mod platform {
    use super::{Mutex, OnceLock};
    use windows_sys::Win32::System::Console::{
        CONSOLE_MODE, CONSOLE_SCREEN_BUFFER_INFO, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT,
        ENABLE_PROCESSED_INPUT, ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_INPUT,
        ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetConsoleScreenBufferInfo,
        GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode,
    };

    /// Input and output modes before raw mode.
    static ORIGINAL: OnceLock<Mutex<Option<(CONSOLE_MODE, CONSOLE_MODE)>>> = OnceLock::new();

    pub fn enable_raw() -> bool {
        // SAFETY: console mode calls on the process's own standard handles.
        unsafe {
            let (input, output) = (
                GetStdHandle(STD_INPUT_HANDLE),
                GetStdHandle(STD_OUTPUT_HANDLE),
            );
            let (mut in_mode, mut out_mode) = (0, 0);
            if GetConsoleMode(input, &mut in_mode) == 0
                || GetConsoleMode(output, &mut out_mode) == 0
            {
                return false;
            }
            let slot = ORIGINAL.get_or_init(|| Mutex::new(None));
            slot.lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_or_insert((in_mode, out_mode));
            let raw_in = (in_mode
                & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
                | ENABLE_VIRTUAL_TERMINAL_INPUT;
            let raw_out = out_mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
            SetConsoleMode(input, raw_in) != 0 && SetConsoleMode(output, raw_out) != 0
        }
    }

    pub fn saved() -> bool {
        ORIGINAL
            .get()
            .is_some_and(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).is_some())
    }

    pub fn restore() {
        if let Some(slot) = ORIGINAL.get()
            && let Some((in_mode, out_mode)) = *slot.lock().unwrap_or_else(|e| e.into_inner())
        {
            // SAFETY: restoring the modes captured by `enable_raw`.
            unsafe {
                SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), in_mode);
                SetConsoleMode(GetStdHandle(STD_OUTPUT_HANDLE), out_mode);
            }
        }
    }

    pub fn width() -> Option<usize> {
        // SAFETY: fills a screen buffer info struct for the stdout console.
        unsafe {
            let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
            (GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut info) != 0)
                .then(|| usize::try_from(info.srWindow.Right - info.srWindow.Left + 1).unwrap_or(0))
        }
    }
}

/// Keyboard input decoded from the single stdin reader thread.
pub struct Keys {
    bytes: Receiver<u8>,
    pending: VecDeque<Key>,
}

pub type SharedKeys = Arc<Mutex<Keys>>;

impl Keys {
    /// Start the reader thread (once per process).
    pub fn start() -> SharedKeys {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin();
            let mut byte = [0u8; 1];
            while stdin.read(&mut byte).is_ok_and(|n| n == 1) {
                if tx.send(byte[0]).is_err() {
                    return;
                }
            }
        });
        Arc::new(Mutex::new(Self {
            bytes: rx,
            pending: VecDeque::new(),
        }))
    }

    fn byte(&self, wait: Duration) -> Option<u8> {
        self.bytes.recv_timeout(wait).ok()
    }

    /// Next key, waiting at most `wait` (`None` on timeout or closed input).
    pub fn next(&mut self, wait: Duration) -> Option<Key> {
        if let Some(key) = self.pending.pop_front() {
            return Some(key);
        }
        let first = match self.bytes.recv_timeout(wait) {
            Ok(b) => b,
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return None,
        };
        Some(self.decode(first))
    }

    /// Whether stdin is closed (EOF).
    pub fn closed(&self) -> bool {
        matches!(
            self.bytes.recv_timeout(Duration::ZERO),
            Err(RecvTimeoutError::Disconnected)
        )
    }

    fn decode(&mut self, first: u8) -> Key {
        let quick = Duration::from_millis(30);
        match first {
            b'\r' => Key::Enter,
            b'\n' => Key::Newline,
            b'\t' => Key::Tab,
            0x7f | 0x08 => Key::Backspace,
            0x1b => match self.byte(quick) {
                None => Key::Esc,
                Some(b'\r') => Key::Newline,
                Some(b'[') => self.csi(),
                Some(b'O') => match self.byte(quick) {
                    Some(b'H') => Key::Home,
                    Some(b'F') => Key::End,
                    _ => Key::Esc,
                },
                Some(b'b') => Key::Ctrl('b'), // Alt-b: word back (treated as Ctrl-B)
                Some(_) => Key::Esc,
            },
            1..=26 => Key::Ctrl((b'a' + first - 1) as char),
            _ => {
                // UTF-8: collect continuation bytes.
                let len = match first {
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf7 => 4,
                    _ => 1,
                };
                let mut buf = vec![first];
                for _ in 1..len {
                    if let Some(b) = self.byte(quick) {
                        buf.push(b);
                    }
                }
                String::from_utf8_lossy(&buf)
                    .chars()
                    .next()
                    .map_or(Key::Esc, Key::Char)
            }
        }
    }

    fn csi(&mut self) -> Key {
        let quick = Duration::from_millis(30);
        let mut params = String::new();
        let last = loop {
            match self.byte(quick) {
                Some(b) if (0x40..=0x7e).contains(&b) => break b,
                Some(b) => params.push(b as char),
                None => return Key::Esc,
            }
        };
        match (last, params.as_str()) {
            (b'A', _) => Key::Up,
            (b'B', _) => Key::Down,
            (b'C', _) => Key::Right,
            (b'D', _) => Key::Left,
            (b'H', _) => Key::Home,
            (b'F', _) => Key::End,
            (b'Z', _) => Key::ShiftTab,
            (b'~', "3") => Key::Delete,
            (b'~', "1" | "7") => Key::Home,
            (b'~', "4" | "8") => Key::End,
            (b'~', "200") => Key::Paste(self.paste()),
            (b'u', "13;2") => Key::Newline, // Shift+Enter in CSI-u terminals
            _ => Key::Esc,
        }
    }

    /// Bracketed paste body up to ESC [ 201 ~.
    fn paste(&mut self) -> String {
        let end = b"\x1b[201~";
        let mut data = Vec::new();
        while let Some(b) = self.byte(Duration::from_millis(500)) {
            data.push(b);
            if data.ends_with(end) {
                data.truncate(data.len() - end.len());
                break;
            }
            if data.len() > 1024 * 1024 {
                break;
            }
        }
        String::from_utf8_lossy(&data)
            .replace("\r\n", "\n")
            .replace('\r', "\n")
    }
}
