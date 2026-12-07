use crate::ast::{
    ParseError, ParsedLine, TextSpan, WordPart, WordPartKind, WordRef, MAX_LINE_LEN, MAX_TOKENS,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Token {
    Word(WordRef),
    Pipe,
    OrIf,
    AndIf,
    Amp,
    Semi,
    RedirIn,
    RedirOut,
    RedirAppend,
}

pub(crate) struct TokenList {
    tokens: [Token; MAX_TOKENS],
    len: usize,
}

impl TokenList {
    fn new() -> Self {
        Self {
            tokens: [Token::Semi; MAX_TOKENS],
            len: 0,
        }
    }

    fn push(&mut self, tok: Token) -> Result<(), ParseError> {
        if self.len >= MAX_TOKENS {
            return Err(ParseError::CapacityExceeded);
        }
        for (idx, slot) in self.tokens.iter_mut().enumerate() {
            if idx == self.len {
                *slot = tok;
            }
        }
        self.len += 1;
        Ok(())
    }

    pub(crate) fn as_slice(&self) -> &[Token] {
        self.tokens.get(..self.len).unwrap_or(&[])
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn advance(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn slice_from(&self, start: usize) -> &'a [u8] {
        self.bytes.get(start..self.pos).unwrap_or(&[])
    }
}

pub(crate) fn lex(input: &str, line: &mut ParsedLine) -> Result<TokenList, ParseError> {
    if input.len() > MAX_LINE_LEN {
        return Err(ParseError::CapacityExceeded);
    }
    let mut cur = Cursor::new(input);
    let mut out = TokenList::new();

    while let Some(b) = cur.peek() {
        if is_whitespace(b) {
            cur.advance();
            continue;
        }
        if b == b'#' {
            skip_comment(&mut cur);
            continue;
        }
        if let Some(op_tok) = lex_operator(b, &mut cur) {
            out.push(op_tok)?;
            continue;
        }
        let word = lex_word(&mut cur, line)?;
        out.push(Token::Word(word))?;
    }

    Ok(out)
}

fn skip_comment(cur: &mut Cursor<'_>) {
    while let Some(b) = cur.advance() {
        if b == b'\n' {
            break;
        }
    }
}

fn lex_operator(first: u8, cur: &mut Cursor<'_>) -> Option<Token> {
    match first {
        b'|' => {
            cur.advance();
            if cur.peek() == Some(b'|') {
                cur.advance();
                Some(Token::OrIf)
            } else {
                Some(Token::Pipe)
            }
        }
        b'&' => {
            cur.advance();
            if cur.peek() == Some(b'&') {
                cur.advance();
                Some(Token::AndIf)
            } else {
                Some(Token::Amp)
            }
        }
        b';' => {
            cur.advance();
            Some(Token::Semi)
        }
        b'<' => {
            cur.advance();
            Some(Token::RedirIn)
        }
        b'>' => {
            cur.advance();
            if cur.peek() == Some(b'>') {
                cur.advance();
                Some(Token::RedirAppend)
            } else {
                Some(Token::RedirOut)
            }
        }
        _ => None,
    }
}

fn lex_word(cur: &mut Cursor<'_>, line: &mut ParsedLine) -> Result<WordRef, ParseError> {
    let first_part = line.part_count();
    let mut lit_buf = [0u8; MAX_LINE_LEN];
    let mut lit_len = 0usize;

    while let Some(b) = cur.peek() {
        if is_word_terminator(b) {
            break;
        }
        if b == b'\'' {
            flush_literal(&lit_buf, &mut lit_len, line);
            cur.advance();
            lex_single_quoted(cur, line)?;
            continue;
        }
        if b == b'"' {
            flush_literal(&lit_buf, &mut lit_len, line);
            cur.advance();
            lex_double_quoted(cur, line)?;
            continue;
        }
        if b == b'\\' {
            cur.advance();
            if let Some(escaped) = cur.advance() {
                push_lit_byte(&mut lit_buf, &mut lit_len, escaped);
            } else {
                push_lit_byte(&mut lit_buf, &mut lit_len, b'\\');
            }
            continue;
        }
        if b == b'$' {
            flush_literal(&lit_buf, &mut lit_len, line);
            cur.advance();
            lex_dollar(cur, line)?;
            continue;
        }
        cur.advance();
        push_lit_byte(&mut lit_buf, &mut lit_len, b);
    }

    flush_literal(&lit_buf, &mut lit_len, line);
    if line.has_part_overflow() {
        return Err(ParseError::CapacityExceeded);
    }
    let part_count = line.part_count() - first_part;

    Ok(WordRef {
        first_part: first_part as u16,
        part_count: part_count as u16,
    })
}

fn lex_single_quoted(cur: &mut Cursor<'_>, line: &mut ParsedLine) -> Result<(), ParseError> {
    let start = cur.pos;
    loop {
        let Some(b) = cur.peek() else {
            return Err(ParseError::UnterminatedQuote);
        };
        if b == b'\'' {
            let text = cur.slice_from(start);
            cur.advance();
            push_part_bytes(line, WordPartKind::Literal, text);
            return Ok(());
        }
        cur.advance();
    }
}

fn lex_double_quoted(cur: &mut Cursor<'_>, line: &mut ParsedLine) -> Result<(), ParseError> {
    let mut lit_buf = [0u8; MAX_LINE_LEN];
    let mut lit_len = 0usize;
    let before_parts = line.part_count();

    loop {
        let Some(b) = cur.peek() else {
            return Err(ParseError::UnterminatedQuote);
        };
        if b == b'"' {
            cur.advance();
            flush_literal(&lit_buf, &mut lit_len, line);
            if line.part_count() == before_parts {
                push_part_bytes(line, WordPartKind::Literal, &[]);
            }
            return Ok(());
        }
        if b == b'\\' {
            cur.advance();
            let Some(next) = cur.advance() else {
                return Err(ParseError::UnterminatedQuote);
            };
            if is_dquote_escapable(next) {
                push_lit_byte(&mut lit_buf, &mut lit_len, next);
            } else {
                push_lit_byte(&mut lit_buf, &mut lit_len, b'\\');
                push_lit_byte(&mut lit_buf, &mut lit_len, next);
            }
            continue;
        }
        if b == b'$' {
            flush_literal(&lit_buf, &mut lit_len, line);
            cur.advance();
            lex_dollar(cur, line)?;
            continue;
        }
        cur.advance();
        push_lit_byte(&mut lit_buf, &mut lit_len, b);
    }
}

fn lex_dollar(cur: &mut Cursor<'_>, line: &mut ParsedLine) -> Result<(), ParseError> {
    let Some(b) = cur.peek() else {
        push_part_bytes(line, WordPartKind::Literal, b"$");
        return Ok(());
    };
    if b == b'(' {
        cur.advance();
        return lex_cmd_subst(cur, line);
    }
    if b == b'{' {
        cur.advance();
        return lex_braced_var(cur, line);
    }
    if b == b'?' {
        cur.advance();
        push_part_bytes(line, WordPartKind::Var, b"?");
        return Ok(());
    }
    if is_ident_start(b) {
        let start = cur.pos;
        while let Some(ch) = cur.peek() {
            if !is_ident_cont(ch) {
                break;
            }
            cur.advance();
        }
        push_part_bytes(line, WordPartKind::Var, cur.slice_from(start));
        return Ok(());
    }
    push_part_bytes(line, WordPartKind::Literal, b"$");
    Ok(())
}

fn lex_braced_var(cur: &mut Cursor<'_>, line: &mut ParsedLine) -> Result<(), ParseError> {
    let start = cur.pos;
    if cur.peek() == Some(b'?') {
        cur.advance();
        if cur.advance() != Some(b'}') {
            return Err(ParseError::UnterminatedSubst);
        }
        push_part_bytes(line, WordPartKind::Var, b"?");
        return Ok(());
    }
    while let Some(b) = cur.peek() {
        if b == b'}' {
            let name = cur.slice_from(start);
            cur.advance();
            if !is_valid_ident_bytes(name) {
                return Err(ParseError::UnexpectedToken);
            }
            push_part_bytes(line, WordPartKind::Var, name);
            return Ok(());
        }
        cur.advance();
    }
    Err(ParseError::UnterminatedSubst)
}

fn lex_cmd_subst(cur: &mut Cursor<'_>, line: &mut ParsedLine) -> Result<(), ParseError> {
    let start = cur.pos;
    let mut depth = 1usize;
    let mut in_single = false;
    let mut in_double = false;

    while let Some(b) = cur.peek() {
        if in_single {
            cur.advance();
            if b == b'\'' {
                in_single = false;
            }
            continue;
        }
        if in_double {
            cur.advance();
            if b == b'\\' {
                cur.advance();
            } else if b == b'"' {
                in_double = false;
            }
            continue;
        }
        if b == b'\'' {
            in_single = true;
            cur.advance();
            continue;
        }
        if b == b'"' {
            in_double = true;
            cur.advance();
            continue;
        }
        if b == b'(' {
            depth += 1;
            cur.advance();
            continue;
        }
        if b == b')' {
            depth -= 1;
            if depth == 0 {
                let inner = cur.slice_from(start);
                cur.advance();
                push_part_bytes(line, WordPartKind::CmdSubst, inner);
                return Ok(());
            }
            cur.advance();
            continue;
        }
        cur.advance();
    }
    Err(ParseError::UnterminatedSubst)
}

fn push_lit_byte(buf: &mut [u8; MAX_LINE_LEN], len: &mut usize, byte: u8) {
    for (idx, slot) in buf.iter_mut().enumerate() {
        if idx == *len {
            *slot = byte;
        }
    }
    *len += 1;
}

fn flush_literal(buf: &[u8; MAX_LINE_LEN], len: &mut usize, line: &mut ParsedLine) {
    if *len == 0 {
        return;
    }
    let slice = buf.get(..*len).unwrap_or(&[]);
    *len = 0;
    push_part_bytes(line, WordPartKind::Literal, slice);
}

fn push_part_bytes(line: &mut ParsedLine, kind: WordPartKind, bytes: &[u8]) {
    let span: TextSpan = line.push_bytes(bytes);
    line.push_part(WordPart { kind, span });
}

fn is_whitespace(b: u8) -> bool {
    let is_horiz = b == b' ' || b == b'\t';
    let is_vert = b == b'\r' || b == b'\n';
    is_horiz || is_vert
}

fn is_operator_char(b: u8) -> bool {
    let is_flow = b == b'|' || b == b'&';
    let is_sep = b == b';' || b == b'<';
    let flow_or_sep = is_flow || is_sep;
    flow_or_sep || b == b'>'
}

fn is_word_terminator(b: u8) -> bool {
    is_whitespace(b) || is_operator_char(b)
}

fn is_dquote_escapable(b: u8) -> bool {
    let is_q = b == b'"' || b == b'\\';
    is_q || b == b'$'
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

pub(crate) fn is_valid_ident_bytes(bytes: &[u8]) -> bool {
    let Some((&first, rest)) = bytes.split_first() else {
        return false;
    };
    if !is_ident_start(first) {
        return false;
    }
    for &b in rest {
        if !is_ident_cont(b) {
            return false;
        }
    }
    true
}
