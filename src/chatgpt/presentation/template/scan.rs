//! Delimiter scanning shared by template expansion and component conversion.

/// End of the quoted run or template literal starting at `start`.
fn quoted_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let quote = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b if b == quote => return Some(i + 1),
            b'$' if quote == b'`' && bytes.get(i + 1) == Some(&b'{') => {
                i = balanced_end(text, i + 1)?;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// End of the `{…}` expression starting at `start`, skipping string contents.
pub(in super::super) fn balanced_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    // An explicit stack-free depth keeps hostile nesting off the call stack;
    // only `${…}` inside template literals recurses.
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' | b'`' => {
                i = quoted_end(text, i)?;
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// End of the markup tag at the start of `text`.
pub(in super::super) fn tag_end(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            quote @ (b'"' | b'\'') => {
                // Markup attribute strings have no escapes.
                i += 1 + bytes[i + 1..].iter().position(|b| *b == quote)?;
            }
            b'{' => {
                i = balanced_end(text, i)?;
                continue;
            }
            b'>' => return Some(i + 1),
            _ => {}
        }
        i += 1;
    }
    None
}

/// A LaTeX `\(…\)` or `\[…\]` run at the start of `text`: its braces are math.
pub(in super::super) fn math_end(text: &str) -> Option<usize> {
    let close = match text.as_bytes().get(..2)? {
        b"\\(" => "\\)",
        b"\\[" => "\\]",
        _ => return None,
    };
    let body = &text[2..2 + text[2..].find(close)?];
    // Markdown also escapes brackets this way; only math notation qualifies.
    let math = body.contains(['^', '_', '='])
        || body
            .as_bytes()
            .windows(2)
            .any(|w| w[0] == b'\\' && w[1].is_ascii_alphabetic());
    (math && !body.contains("\n\n")).then_some(2 + body.len() + 2)
}
