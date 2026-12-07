use crate::ast::{
    AssignSpec, CommandSpec, Connector, ListItem, ParseError, ParsedLine, PipelineSpec, RedirOut,
    TextSpan, WordPart, WordPartKind, WordRef, MAX_PIPELINE_STAGES,
};
use crate::lexer::{is_valid_ident_bytes, lex, Token};

enum Terminator {
    End,
    Pipe,
    Semi,
    Amp,
    AndIf,
    OrIf,
}

/// Parses a shell command line into a bounded [`ParsedLine`] AST.
pub fn parse_line(input: &str) -> Result<ParsedLine, ParseError> {
    let mut line = ParsedLine::new();
    let tok_list = lex(input, &mut line)?;
    let tokens = tok_list.as_slice();
    if tokens.is_empty() {
        return Err(ParseError::EmptyInput);
    }

    let mut pos = 0usize;
    while pos < tokens.len() {
        let (pipeline, connector, background) = parse_pipeline(tokens, &mut pos, &mut line)?;
        line.push_item(ListItem {
            pipeline,
            connector,
            background,
        })?;
    }

    Ok(line)
}

fn parse_pipeline(
    tokens: &[Token],
    pos: &mut usize,
    line: &mut ParsedLine,
) -> Result<(PipelineSpec, Connector, bool), ParseError> {
    let first_cmd = line.cmd_count() as u8;
    let mut stage_count = 0usize;

    loop {
        let Some(&tok) = tokens.get(*pos) else {
            return Err(ParseError::EmptyPipelineStage);
        };
        if tok == Token::Pipe {
            return Err(ParseError::EmptyPipelineStage);
        }
        if is_list_connector(tok) {
            return Err(ParseError::UnexpectedToken);
        }

        if stage_count >= MAX_PIPELINE_STAGES {
            return Err(ParseError::CapacityExceeded);
        }
        let (cmd, term) = parse_command(tokens, pos, line)?;
        if line.has_part_overflow() {
            return Err(ParseError::CapacityExceeded);
        }
        line.push_command(cmd)?;
        stage_count += 1;

        let (connector, background) = match term {
            Terminator::Pipe => {
                *pos += 1;
                continue;
            }
            Terminator::End => (Connector::None, false),
            Terminator::Semi => (trailing_connector(*pos, tokens.len()), false),
            Terminator::Amp => (trailing_connector(*pos, tokens.len()), true),
            Terminator::AndIf => {
                if *pos >= tokens.len() {
                    return Err(ParseError::UnexpectedToken);
                }
                (Connector::And, false)
            }
            Terminator::OrIf => {
                if *pos >= tokens.len() {
                    return Err(ParseError::UnexpectedToken);
                }
                (Connector::Or, false)
            }
        };
        return Ok((
            PipelineSpec {
                first_cmd,
                cmd_count: stage_count as u8,
            },
            connector,
            background,
        ));
    }
}

fn trailing_connector(pos: usize, total_tokens: usize) -> Connector {
    if pos < total_tokens {
        Connector::Semi
    } else {
        Connector::None
    }
}

fn parse_command(
    tokens: &[Token],
    pos: &mut usize,
    line: &mut ParsedLine,
) -> Result<(CommandSpec, Terminator), ParseError> {
    let mut cmd = CommandSpec::EMPTY;
    let mut term = Terminator::End;

    while let Some(tok) = tokens.get(*pos).copied() {
        match tok {
            Token::Pipe => {
                term = Terminator::Pipe;
                break;
            }
            Token::Semi => {
                *pos += 1;
                term = Terminator::Semi;
                break;
            }
            Token::Amp => {
                *pos += 1;
                term = Terminator::Amp;
                break;
            }
            Token::AndIf => {
                *pos += 1;
                term = Terminator::AndIf;
                break;
            }
            Token::OrIf => {
                *pos += 1;
                term = Terminator::OrIf;
                break;
            }
            Token::Word(word) => {
                *pos += 1;
                if cmd.argc == 0 {
                    if let Some(assign) = try_split_assignment(line, word) {
                        cmd.push_assign(assign)?;
                        continue;
                    }
                }
                cmd.push_arg(word)?;
            }
            Token::RedirIn => {
                *pos += 1;
                let target = expect_word_target(tokens, pos)?;
                cmd.stdin = Some(target);
            }
            Token::RedirOut | Token::RedirAppend => {
                let append = tok == Token::RedirAppend;
                *pos += 1;
                let target = expect_word_target(tokens, pos)?;
                cmd.stdout = Some(RedirOut { target, append });
            }
        }
    }

    if cmd.argc == 0 && cmd.assign_count == 0 {
        return Err(ParseError::EmptyPipelineStage);
    }
    Ok((cmd, term))
}

fn expect_word_target(tokens: &[Token], pos: &mut usize) -> Result<WordRef, ParseError> {
    let Some(Token::Word(target)) = tokens.get(*pos).copied() else {
        return Err(ParseError::MissingRedirectTarget);
    };
    *pos += 1;
    Ok(target)
}

fn try_split_assignment(line: &mut ParsedLine, word: WordRef) -> Option<AssignSpec> {
    let first_part = line.part_at(usize::from(word.first_part));
    if first_part.kind != WordPartKind::Literal {
        return None;
    }
    let lit = line.span_str(first_part.span);
    let eq_idx = lit.find('=')?;
    let name_bytes = lit.as_bytes().get(..eq_idx).unwrap_or(&[]);
    if !is_valid_ident_bytes(name_bytes) {
        return None;
    }

    let name_span = TextSpan {
        start: first_part.span.start,
        len: eq_idx as u16,
    };
    let rest_offset = eq_idx + 1;
    let rest_len = usize::from(first_part.span.len) - rest_offset;
    let head_val_span = TextSpan {
        start: first_part.span.start + (rest_offset as u16),
        len: rest_len as u16,
    };

    let orig_total = usize::from(word.part_count);
    let new_first = line.part_count() as u16;
    line.push_part(WordPart {
        kind: WordPartKind::Literal,
        span: head_val_span,
    });
    if orig_total > 1 {
        line.duplicate_parts(usize::from(word.first_part) + 1, orig_total - 1);
    }

    Some(AssignSpec {
        name: name_span,
        value: WordRef {
            first_part: new_first,
            part_count: orig_total as u16,
        },
    })
}

fn is_list_connector(tok: Token) -> bool {
    let is_sep = tok == Token::Semi || tok == Token::Amp;
    let is_cond = tok == Token::AndIf || tok == Token::OrIf;
    is_sep || is_cond
}
