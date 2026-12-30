#[derive(Debug, Clone, Copy)]
pub(super) struct Token<'a> {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) text: &'a str,
}

fn scan_guillemet(visible: &str, start: usize) -> Option<usize> {
    let open_len = '«'.len_utf8();
    let rest = &visible[start + open_len..];
    for (rel, ch) in rest.char_indices() {
        match ch {
            '»' => return Some(start + open_len + rel + '»'.len_utf8()),
            '\n' | '\r' | '«' => return None,
            _ => {}
        }
    }
    None
}

fn scan_ident_tail(visible: &str, mut pos: usize) -> usize {
    while let Some(next_ch) = visible[pos..].chars().next() {
        if next_ch == '«' {
            if let Some(end) = scan_guillemet(visible, pos) {
                pos = end;
            } else {
                break;
            }
        } else if next_ch.is_alphanumeric() || matches!(next_ch, '_' | '.' | '\'' | '!' | '?') {
            pos += next_ch.len_utf8();
        } else {
            break;
        }
    }
    pos
}

pub(crate) fn visible_token_texts(visible: &str) -> impl Iterator<Item = &str> {
    tokenize_visible(visible)
        .into_iter()
        .map(|token| token.text)
}

pub(super) fn tokenize_visible(visible: &str) -> Vec<Token<'_>> {
    let mut tokens = Vec::new();
    let mut pos = 0;
    while pos < visible.len() {
        let Some(ch) = visible[pos..].chars().next() else {
            break;
        };
        if ch.is_whitespace() {
            pos += ch.len_utf8();
            continue;
        }
        let start = pos;
        if ch == '«' {
            if let Some(end) = scan_guillemet(visible, pos) {
                pos = scan_ident_tail(visible, end);
            } else {
                pos += ch.len_utf8();
            }
        } else if ch.is_alphanumeric() || matches!(ch, '_' | '.' | '\'') {
            pos += ch.len_utf8();
            pos = scan_ident_tail(visible, pos);
        } else {
            pos += ch.len_utf8();
        }
        tokens.push(Token {
            start,
            end: pos,
            text: &visible[start..pos],
        });
    }
    tokens
}
