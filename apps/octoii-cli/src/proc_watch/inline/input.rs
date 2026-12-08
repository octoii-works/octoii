use super::model::MAX_DRAFT;

#[derive(PartialEq, Eq)]
pub(super) enum Key {
    Text(String),
    Space,
    Enter,
    Confirm,
    Tab,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    Backspace,
    Delete,
    ClearBefore,
    ClearAfter,
    Eof,
    Quit,
}

const PASTE_END: &[u8] = b"\x1b[201~";

#[derive(Default)]
pub(super) struct Keys {
    pending: Vec<u8>,
    paste: Option<Vec<u8>>,
    control_string: bool,
}

impl Keys {
    pub(super) fn feed(&mut self, input: &[u8]) -> Vec<Key> {
        self.pending.extend_from_slice(input);
        let mut keys = Vec::new();
        let mut at = 0;
        while at < self.pending.len() {
            let bytes = &self.pending[at..];
            if self.control_string {
                let end = bytes
                    .iter()
                    .position(|&byte| byte == b'\x07')
                    .map(|index| index + 1)
                    .into_iter()
                    .chain(
                        bytes
                            .windows(2)
                            .position(|pair| pair == b"\x1b\\")
                            .map(|index| index + 2),
                    )
                    .min();
                if let Some(end) = end {
                    at += end;
                    self.control_string = false;
                    continue;
                }
                at += bytes.len() - usize::from(bytes.last() == Some(&b'\x1b'));
                break;
            }
            if let Some(paste) = self.paste.as_mut() {
                if let Some(end) = bytes
                    .windows(PASTE_END.len())
                    .position(|part| part == PASTE_END)
                {
                    extend_paste(paste, &bytes[..end]);
                    let text = String::from_utf8_lossy(paste)
                        .replace("\r\n", "\n")
                        .replace('\r', "\n");
                    keys.push(Key::Text(crate::proc_watch::clean(&text)));
                    at += end + PASTE_END.len();
                    self.paste = None;
                    continue;
                }
                let keep = bytes.len().min(PASTE_END.len() - 1);
                let take = bytes.len() - keep;
                extend_paste(paste, &bytes[..take]);
                at += take;
                break;
            }

            let Some((count, action)) = decode(bytes) else {
                break;
            };
            match action {
                Action::Key(key) => keys.push(key),
                Action::Paste => self.paste = Some(Vec::new()),
                Action::ControlString => self.control_string = true,
                Action::Ignore => {}
            }
            at += count;
        }
        self.pending.drain(..at);
        keys
    }
}

fn extend_paste(paste: &mut Vec<u8>, input: &[u8]) {
    let available = MAX_DRAFT.saturating_sub(paste.len());
    paste.extend_from_slice(&input[..input.len().min(available)]);
}

enum Action {
    Key(Key),
    Paste,
    ControlString,
    Ignore,
}

fn decode(bytes: &[u8]) -> Option<(usize, Action)> {
    let first = *bytes.first()?;
    let key = match first {
        b'\x1b' => return escape(bytes),
        b'\x03' => Key::Quit,
        b'\x04' => Key::Eof,
        b'\x13' => Key::Confirm,
        b'\x01' => Key::Home,
        b'\x05' => Key::End,
        b'\x15' => Key::ClearBefore,
        b'\x0b' => Key::ClearAfter,
        b'\x08' | b'\x7f' => Key::Backspace,
        b'\r' | b'\n' => Key::Enter,
        b'\t' => Key::Tab,
        b' ' => Key::Space,
        0x21..=0x7e => {
            let count = bytes
                .iter()
                .take_while(|byte| (0x21..=0x7e).contains(*byte))
                .count();
            let text = std::str::from_utf8(&bytes[..count]).expect("printable ASCII");
            return Some((count, Action::Key(Key::Text(text.into()))));
        }
        0xc2..=0xf4 => {
            let width = match first {
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                _ => 4,
            };
            let text = bytes.get(..width)?;
            return Some(match std::str::from_utf8(text) {
                Ok(text) => (
                    width,
                    Action::Key(Key::Text(crate::proc_watch::clean(text))),
                ),
                Err(_) => (1, Action::Ignore),
            });
        }
        _ => return Some((1, Action::Ignore)),
    };
    Some((1, Action::Key(key)))
}

fn escape(bytes: &[u8]) -> Option<(usize, Action)> {
    match *bytes.get(1)? {
        b']' | b'P' | b'^' | b'_' | b'X' => Some((2, Action::ControlString)),
        b'\r' | b'\n' => Some((2, Action::Key(Key::Text("\n".into())))),
        b'O' => Some((3, csi(bytes.get(2..3)?))),
        b'[' if bytes.starts_with(b"\x1b[[") => bytes.get(3).map(|_| (4, Action::Ignore)),
        b'[' => {
            let body = &bytes[2..];
            if let Some(end) = body
                .iter()
                .take(64)
                .position(|byte| (0x40..=0x7e).contains(byte))
            {
                Some((end + 3, csi(&body[..=end])))
            } else if body.len() >= 64 {
                Some((66, Action::Ignore))
            } else {
                None
            }
        }
        _ => Some((2, Action::Ignore)),
    }
}

fn csi(bytes: &[u8]) -> Action {
    Action::Key(match bytes {
        b"A" => Key::Up,
        b"B" => Key::Down,
        b"C" => Key::Right,
        b"D" => Key::Left,
        b"Z" => Key::Tab,
        b"H" | b"1~" | b"7~" => Key::Home,
        b"F" | b"4~" | b"8~" => Key::End,
        b"3~" => Key::Delete,
        b"13;2u" | b"27;2;13~" => Key::Text("\n".into()),
        b"115;5u" => Key::Confirm,
        b"200~" => return Action::Paste,
        _ => return Action::Ignore,
    })
}
