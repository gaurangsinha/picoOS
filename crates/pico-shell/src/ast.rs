/// Maximum accepted raw shell input line length in bytes.
pub const MAX_LINE_LEN: usize = 256;

/// Maximum total byte storage for parsed literals, variable names, and command substitutions.
pub const MAX_WORD_BUF: usize = 256;

/// Maximum total [`WordPart`] descriptors across one parsed line.
pub const MAX_WORD_PARTS: usize = 64;

/// Maximum tokens lexed from a single shell line.
pub const MAX_TOKENS: usize = 64;

/// Maximum arguments (`argv`) per command stage.
pub const MAX_ARGS: usize = 16;

/// Maximum leading `KEY=VAL` assignments per command stage.
pub const MAX_ASSIGNS: usize = 4;

/// Maximum total command stages across one parsed line.
pub const MAX_COMMANDS: usize = 12;

/// Maximum stages inside a single `a | b | c` pipeline.
pub const MAX_PIPELINE_STAGES: usize = 6;

/// Maximum chained pipeline items (`;`, `&&`, `||`, `&`) on a line.
pub const MAX_LIST_ITEMS: usize = 6;

/// Lexer and parser failure variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    EmptyInput,
    UnterminatedQuote,
    UnterminatedSubst,
    UnexpectedToken,
    MissingRedirectTarget,
    EmptyPipelineStage,
    CapacityExceeded,
}

impl ParseError {
    /// Returns a concise ASCII diagnostic description.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::EmptyInput => "empty input",
            Self::UnterminatedQuote => "unterminated quote",
            Self::UnterminatedSubst => "unterminated substitution",
            Self::UnexpectedToken => "unexpected token",
            Self::MissingRedirectTarget => "missing redirection target",
            Self::EmptyPipelineStage => "empty pipeline stage",
            Self::CapacityExceeded => "shell line capacity exceeded",
        }
    }
}

/// Byte slice reference inside [`ParsedLine`]'s static text arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSpan {
    pub start: u16,
    pub len: u16,
}

/// Semantic kind of one piece inside a shell word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WordPartKind {
    Literal,
    Var,
    CmdSubst,
}

/// Single literal, variable, or `$(...)` fragment inside a shell word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WordPart {
    pub kind: WordPartKind,
    pub span: TextSpan,
}

/// Slice reference into [`ParsedLine`]'s [`WordPart`] arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WordRef {
    pub first_part: u16,
    pub part_count: u16,
}

/// Leading `NAME=VALUE` assignment attached to a command stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssignSpec {
    pub name: TextSpan,
    pub value: WordRef,
}

/// Output redirection specification (`>` or `>>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RedirOut {
    pub target: WordRef,
    pub append: bool,
}

/// Single command stage inside a pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    pub assigns: [AssignSpec; MAX_ASSIGNS],
    pub assign_count: usize,
    pub argv: [WordRef; MAX_ARGS],
    pub argc: usize,
    pub stdin: Option<WordRef>,
    pub stdout: Option<RedirOut>,
}

impl CommandSpec {
    pub(crate) const EMPTY: Self = Self {
        assigns: [AssignSpec {
            name: TextSpan { start: 0, len: 0 },
            value: WordRef {
                first_part: 0,
                part_count: 0,
            },
        }; MAX_ASSIGNS],
        assign_count: 0,
        argv: [WordRef {
            first_part: 0,
            part_count: 0,
        }; MAX_ARGS],
        argc: 0,
        stdin: None,
        stdout: None,
    };

    /// Returns the parsed leading variable assignments.
    pub fn assigns(&self) -> &[AssignSpec] {
        self.assigns.get(..self.assign_count).unwrap_or(&[])
    }

    /// Returns the parsed `argv` word references.
    pub fn argv(&self) -> &[WordRef] {
        self.argv.get(..self.argc).unwrap_or(&[])
    }

    pub(crate) fn push_assign(&mut self, assign: AssignSpec) -> Result<(), ParseError> {
        if self.assign_count >= MAX_ASSIGNS {
            return Err(ParseError::CapacityExceeded);
        }
        for (idx, slot) in self.assigns.iter_mut().enumerate() {
            if idx == self.assign_count {
                *slot = assign;
            }
        }
        self.assign_count += 1;
        Ok(())
    }

    pub(crate) fn push_arg(&mut self, word: WordRef) -> Result<(), ParseError> {
        if self.argc >= MAX_ARGS {
            return Err(ParseError::CapacityExceeded);
        }
        for (idx, slot) in self.argv.iter_mut().enumerate() {
            if idx == self.argc {
                *slot = word;
            }
        }
        self.argc += 1;
        Ok(())
    }
}

/// Slice reference into [`ParsedLine::commands`] forming one `a | b` pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipelineSpec {
    pub first_cmd: u8,
    pub cmd_count: u8,
}

/// Logical connector linking consecutive pipelines in a shell line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connector {
    None,
    Semi,
    And,
    Or,
}

/// Top-level pipeline entry in [`ParsedLine::items`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListItem {
    pub pipeline: PipelineSpec,
    pub connector: Connector,
    pub background: bool,
}

impl ListItem {
    const EMPTY: Self = Self {
        pipeline: PipelineSpec {
            first_cmd: 0,
            cmd_count: 0,
        },
        connector: Connector::None,
        background: false,
    };
}

/// Static-arena AST produced by [`crate::parse_line`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLine {
    buf: [u8; MAX_WORD_BUF],
    buf_len: usize,
    parts: [WordPart; MAX_WORD_PARTS],
    part_count: usize,
    part_overflow: bool,
    commands: [CommandSpec; MAX_COMMANDS],
    cmd_count: usize,
    items: [ListItem; MAX_LIST_ITEMS],
    item_count: usize,
}

impl ParsedLine {
    pub(crate) const fn new() -> Self {
        Self {
            buf: [0; MAX_WORD_BUF],
            buf_len: 0,
            parts: [WordPart {
                kind: WordPartKind::Literal,
                span: TextSpan { start: 0, len: 0 },
            }; MAX_WORD_PARTS],
            part_count: 0,
            part_overflow: false,
            commands: [CommandSpec::EMPTY; MAX_COMMANDS],
            cmd_count: 0,
            items: [ListItem::EMPTY; MAX_LIST_ITEMS],
            item_count: 0,
        }
    }

    /// Resolves a [`TextSpan`] back to its UTF-8 slice.
    pub fn span_str(&self, span: TextSpan) -> &str {
        let start = usize::from(span.start);
        let end = start + usize::from(span.len);
        let slice = self.buf.get(start..end).unwrap_or(&[]);
        core::str::from_utf8(slice).unwrap_or("")
    }

    /// Returns the ordered [`WordPart`] fragments comprising `word`.
    pub fn word_parts(&self, word: WordRef) -> &[WordPart] {
        let start = usize::from(word.first_part);
        let end = start + usize::from(word.part_count);
        self.parts.get(start..end).unwrap_or(&[])
    }

    /// Returns the ordered command stages belonging to `pipeline`.
    pub fn pipeline_commands(&self, pipeline: PipelineSpec) -> &[CommandSpec] {
        let start = usize::from(pipeline.first_cmd);
        let end = start + usize::from(pipeline.cmd_count);
        self.commands.get(start..end).unwrap_or(&[])
    }

    pub(crate) fn pipeline_command_at(&self, pipeline: PipelineSpec, offset: usize) -> CommandSpec {
        let [first, ..] = &self.commands;
        let idx = usize::from(pipeline.first_cmd) + offset;
        *self.commands.get(idx).unwrap_or(first)
    }

    pub(crate) fn list_item_at(&self, index: usize) -> ListItem {
        let [first, ..] = &self.items;
        *self.items.get(index).unwrap_or(first)
    }

    pub(crate) fn item_count(&self) -> usize {
        self.item_count
    }

    /// Returns the top-level chained pipeline list items.
    pub fn items(&self) -> &[ListItem] {
        self.items.get(..self.item_count).unwrap_or(&[])
    }

    pub(crate) fn part_count(&self) -> usize {
        self.part_count
    }

    pub(crate) fn cmd_count(&self) -> usize {
        self.cmd_count
    }

    pub(crate) fn has_part_overflow(&self) -> bool {
        self.part_overflow
    }

    pub(crate) fn push_bytes(&mut self, bytes: &[u8]) -> TextSpan {
        let start = self.buf_len;
        let mut written = 0usize;
        for (dst, &src) in self.buf.iter_mut().skip(start).zip(bytes.iter()) {
            *dst = src;
            written += 1;
        }
        self.buf_len = start + written;
        TextSpan {
            start: start as u16,
            len: written as u16,
        }
    }

    pub(crate) fn push_part(&mut self, part: WordPart) {
        if self.part_count >= MAX_WORD_PARTS {
            self.part_overflow = true;
            return;
        }
        for (idx, slot) in self.parts.iter_mut().enumerate() {
            if idx == self.part_count {
                *slot = part;
            }
        }
        self.part_count += 1;
    }

    pub(crate) fn part_at(&self, target: usize) -> WordPart {
        let mut found = WordPart {
            kind: WordPartKind::Literal,
            span: TextSpan { start: 0, len: 0 },
        };
        for (idx, &part) in self.parts.iter().enumerate() {
            if idx == target {
                found = part;
            }
        }
        found
    }

    pub(crate) fn duplicate_parts(&mut self, start: usize, count: usize) {
        for offset in 0..count {
            let found = self.part_at(start + offset);
            self.push_part(found);
        }
    }

    pub(crate) fn push_command(&mut self, cmd: CommandSpec) -> Result<u8, ParseError> {
        if self.cmd_count >= MAX_COMMANDS {
            return Err(ParseError::CapacityExceeded);
        }
        let idx_out = self.cmd_count as u8;
        for (idx, slot) in self.commands.iter_mut().enumerate() {
            if idx == self.cmd_count {
                *slot = cmd;
            }
        }
        self.cmd_count += 1;
        Ok(idx_out)
    }

    pub(crate) fn push_item(&mut self, item: ListItem) -> Result<(), ParseError> {
        if self.item_count >= MAX_LIST_ITEMS {
            return Err(ParseError::CapacityExceeded);
        }
        for (idx, slot) in self.items.iter_mut().enumerate() {
            if idx == self.item_count {
                *slot = item;
            }
        }
        self.item_count += 1;
        Ok(())
    }
}
