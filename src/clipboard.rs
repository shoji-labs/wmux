//! The terminal's clipboard, for the server's UI: it asks with OSC 52 when
//! the right button pastes, and Windows Terminal does not answer that (it
//! lets no program read the clipboard), so the attached client answers for
//! it. The client runs on the desktop the terminal is on, so the clipboard it
//! reads is the one the user copied to.

/// What the UI writes to ask what the clipboard holds (xterm's OSC 52 with
/// `?` for the text; ShojiTty's `RequestClipboard`).
pub const REQUEST: &[u8] = b"\x1b]52;c;?\x07";

/// `output` without the clipboard request in it, when it has one.
pub fn without_request(output: &[u8]) -> Option<Vec<u8>> {
    let at = output
        .windows(REQUEST.len())
        .position(|window| window == REQUEST)?;
    let mut rest = output[..at].to_vec();
    rest.extend(&output[at + REQUEST.len()..]);
    Some(rest)
}

/// What a terminal answers the request with: the clipboard's text, or none
/// when it holds no text.
pub fn answer() -> Vec<u8> {
    answer_with(&text().unwrap_or_default())
}

fn answer_with(text: &str) -> Vec<u8> {
    format!("\x1b]52;c;{}\x07", base64(text.as_bytes())).into_bytes()
}

/// RFC 4648 base64, padded, as OSC 52 carries the text.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    const PAD: char = '=';
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for group in bytes.chunks(3) {
        let bits = group.iter().enumerate().fold(0u32, |bits, (at, byte)| {
            bits | u32::from(*byte) << (16 - 8 * at)
        });
        // Three bytes are four characters of six bits; a short last group
        // has one character more than it has bytes, then padding.
        for character in 0..4 {
            if character <= group.len() {
                let six = (bits >> (18 - 6 * character)) & 0x3F;
                encoded.push(char::from(ALPHABET[six as usize]));
            } else {
                encoded.push(PAD);
            }
        }
    }
    encoded
}

/// The text on this desktop's clipboard.
#[cfg(windows)]
fn text() -> Option<String> {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, OpenClipboard,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};

    /// The standard clipboard format CF_UNICODETEXT (winuser.h): UTF-16,
    /// ending in a zero.
    const UNICODE_TEXT: u32 = 13;

    // SAFETY: the clipboard is opened for this thread and closed before
    // returning; the text is read while its memory is locked, up to the
    // zero that CF_UNICODETEXT ends with.
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None; // another program has it open
        }
        let data = GetClipboardData(UNICODE_TEXT);
        let text = if data.is_null() {
            None
        } else {
            let start = GlobalLock(data).cast::<u16>().cast_const();
            if start.is_null() {
                None
            } else {
                let length = (0..).take_while(|at| *start.add(*at) != 0).count();
                let text = String::from_utf16_lossy(std::slice::from_raw_parts(start, length));
                GlobalUnlock(data);
                Some(text)
            }
        };
        CloseClipboard();
        text
    }
}

#[cfg(not(windows))]
fn text() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_pads_what_is_not_a_multiple_of_three_bytes() {
        // RFC 4648's own examples.
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), encoded);
        }
    }

    #[test]
    fn the_request_is_taken_out_of_what_the_terminal_is_sent() {
        const BEFORE: &[u8] = b"drawn before";
        const AFTER: &[u8] = b"drawn after";
        let output = [BEFORE, REQUEST, AFTER].concat();
        assert_eq!(without_request(&output), Some([BEFORE, AFTER].concat()));
        assert_eq!(without_request(BEFORE), None);
    }

    #[test]
    fn the_answer_carries_the_text_as_osc_52_does() {
        const COPIED: &str = "foo";
        const COPIED_ENCODED: &str = "Zm9v";
        assert_eq!(
            answer_with(COPIED),
            format!("\x1b]52;c;{COPIED_ENCODED}\x07").into_bytes()
        );
    }
}
