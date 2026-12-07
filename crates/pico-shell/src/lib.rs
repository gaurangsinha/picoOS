#![no_std]
#![cfg_attr(all(test, coverage_nightly), feature(coverage_attribute))]

pub mod ast;
mod lexer;
pub mod parser;

pub use ast::{
    AssignSpec, CommandSpec, Connector, ListItem, ParseError, ParsedLine, PipelineSpec, RedirOut,
    TextSpan, WordPart, WordPartKind, WordRef, MAX_ARGS, MAX_ASSIGNS, MAX_COMMANDS, MAX_LINE_LEN,
    MAX_LIST_ITEMS, MAX_PIPELINE_STAGES, MAX_TOKENS, MAX_WORD_BUF, MAX_WORD_PARTS,
};
pub use parser::parse_line;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn parse_error_labels_cover_all_variants() {
        let cases = [
            (ParseError::EmptyInput, "empty input"),
            (ParseError::UnterminatedQuote, "unterminated quote"),
            (ParseError::UnterminatedSubst, "unterminated substitution"),
            (ParseError::UnexpectedToken, "unexpected token"),
            (
                ParseError::MissingRedirectTarget,
                "missing redirection target",
            ),
            (ParseError::EmptyPipelineStage, "empty pipeline stage"),
            (ParseError::CapacityExceeded, "shell line capacity exceeded"),
        ];
        for (err, expected) in cases {
            assert_eq!(err.as_str(), expected);
        }
    }

    #[test]
    fn pipeline_redirections_connectors_and_background() {
        let line = parse_line(
            "echo 1 | tee /tmp/a > /tmp/b && cat < /tmp/a >> /tmp/c || echo err; sleep 10 & # tail comment\n",
        )
        .unwrap();

        let items = line.items();
        assert_eq!(items.len(), 4);

        // Item 0: echo 1 | tee /tmp/a > /tmp/b &&
        assert_eq!(items[0].connector, Connector::And);
        assert!(!items[0].background);
        let p0 = line.pipeline_commands(items[0].pipeline);
        assert_eq!(p0.len(), 2);
        assert_eq!(p0[0].argv().len(), 2);
        assert_eq!(
            line.span_str(line.word_parts(p0[0].argv()[0])[0].span),
            "echo"
        );
        assert_eq!(line.span_str(line.word_parts(p0[0].argv()[1])[0].span), "1");
        assert_eq!(
            line.span_str(line.word_parts(p0[1].argv()[0])[0].span),
            "tee"
        );
        let redir0 = p0[1].stdout.unwrap();
        assert!(!redir0.append);
        assert_eq!(
            line.span_str(line.word_parts(redir0.target)[0].span),
            "/tmp/b"
        );

        // Item 1: cat < /tmp/a >> /tmp/c ||
        assert_eq!(items[1].connector, Connector::Or);
        let p1 = line.pipeline_commands(items[1].pipeline);
        assert_eq!(
            line.span_str(line.word_parts(p1[0].stdin.unwrap())[0].span),
            "/tmp/a"
        );
        assert!(p1[0].stdout.unwrap().append);

        // Item 2: echo err ;
        assert_eq!(items[2].connector, Connector::Semi);
        assert!(!items[2].background);

        // Item 3: sleep 10 &
        assert_eq!(items[3].connector, Connector::None);
        assert!(items[3].background);

        // Also cover & followed by another command + trailing ;
        let line2 = parse_line("a & b;").unwrap();
        assert_eq!(line2.items().len(), 2);
        assert!(line2.items()[0].background);
        assert_eq!(line2.items()[0].connector, Connector::Semi);
        assert_eq!(line2.items()[1].connector, Connector::None);
    }

    #[test]
    fn quotes_escapes_vars_assignments_and_command_substitution() {
        let line = parse_line(
            r#"FOO=hi${X} 123=not_assign echo 'a $b' "c \"\\\$d $FOO ${?} $(echo $(cat /dev/adc/temp)) \n" $ $? \$ $$"#,
        )
        .unwrap();

        let cmd = &line.pipeline_commands(line.items()[0].pipeline)[0];
        assert_eq!(cmd.assigns().len(), 1);
        assert_eq!(line.span_str(cmd.assigns()[0].name), "FOO");
        let val_parts = line.word_parts(cmd.assigns()[0].value);
        assert_eq!(val_parts[0].kind, WordPartKind::Literal);
        assert_eq!(line.span_str(val_parts[0].span), "hi");
        assert_eq!(val_parts[1].kind, WordPartKind::Var);
        assert_eq!(line.span_str(val_parts[1].span), "X");

        // argv[0] is "123=not_assign" because 123 is not a valid identifier!
        assert_eq!(
            line.span_str(line.word_parts(cmd.argv()[0])[0].span),
            "123=not_assign"
        );
        assert_eq!(
            line.span_str(line.word_parts(cmd.argv()[1])[0].span),
            "echo"
        );
        // Single-quoted arg preserves $b literally
        assert_eq!(
            line.span_str(line.word_parts(cmd.argv()[2])[0].span),
            "a $b"
        );
        // Double-quoted arg checks escapes, $FOO, ${?}, nested $(echo $(cat ...)), and \n
        let dq = line.word_parts(cmd.argv()[3]);
        assert_eq!(dq[0].kind, WordPartKind::Literal);
        assert_eq!(line.span_str(dq[0].span), "c \"\\$d ");
        assert_eq!(dq[1].kind, WordPartKind::Var);
        assert_eq!(line.span_str(dq[1].span), "FOO");
        assert_eq!(dq[3].kind, WordPartKind::Var);
        assert_eq!(line.span_str(dq[3].span), "?");
        assert_eq!(dq[5].kind, WordPartKind::CmdSubst);
        assert_eq!(line.span_str(dq[5].span), "echo $(cat /dev/adc/temp)");
        assert_eq!(line.span_str(dq[6].span), " \\n");

        // Bare `$`, `$?`, `\$`, `$$`, empty quotes `''` & `""`, trailing `\`
        let line2 = parse_line("echo '' \"\" $ ? $(echo 'x)' \"y)\\\"\") \\").unwrap();
        let cmd2 = &line2.pipeline_commands(line2.items()[0].pipeline)[0];
        assert_eq!(cmd2.argv().len(), 7);
        assert_eq!(line2.span_str(line2.word_parts(cmd2.argv()[1])[0].span), "");
        assert_eq!(line2.span_str(line2.word_parts(cmd2.argv()[2])[0].span), "");
        assert_eq!(
            line2.span_str(line2.word_parts(cmd2.argv()[3])[0].span),
            "$"
        );
        let subst2 = line2.word_parts(cmd2.argv()[5])[0];
        assert_eq!(subst2.kind, WordPartKind::CmdSubst);
        assert_eq!(line2.span_str(subst2.span), "echo 'x)' \"y)\\\"\"");
        assert_eq!(
            line2.span_str(line2.word_parts(cmd2.argv()[6])[0].span),
            "\\"
        );

        // Dollar at end of line, $=not_var, tight unspaced operators, \r whitespace, standalone assignment, non-literal cmd word
        let line3 = parse_line("echo $=x $").unwrap();
        let cmd3 = &line3.pipeline_commands(line3.items()[0].pipeline)[0];
        assert_eq!(cmd3.argv().len(), 3);

        let unspaced = parse_line(
            "FOO=bar;a=1;b-c=2;$CMD a|cat>/tmp/x&&cat</tmp/x>>/tmp/y;sleep 1&\r\n# comment at eof",
        )
        .unwrap();
        assert_eq!(unspaced.items().len(), 6);
        let c0 = &unspaced.pipeline_commands(unspaced.items()[0].pipeline)[0];
        assert_eq!(c0.assigns().len(), 1);
        assert_eq!(c0.argv().len(), 0);
        let c2 = &unspaced.pipeline_commands(unspaced.items()[2].pipeline)[0];
        assert_eq!(c2.assigns().len(), 0);
        assert_eq!(c2.argv().len(), 1);
        let c3 = &unspaced.pipeline_commands(unspaced.items()[3].pipeline)[0];
        assert_eq!(c3.assigns().len(), 0);
        assert_eq!(c3.argv().len(), 2);

        // Assignment starting with empty name `=val`
        let eq_only = parse_line("=val").unwrap();
        let c_eq = &eq_only.pipeline_commands(eq_only.items()[0].pipeline)[0];
        assert_eq!(c_eq.assigns().len(), 0);
        assert_eq!(c_eq.argv().len(), 1);
    }

    #[test]
    fn parse_errors_and_capacity_limits() {
        assert_eq!(parse_line(""), Err(ParseError::EmptyInput));
        assert_eq!(
            parse_line("   # just a comment\n"),
            Err(ParseError::EmptyInput)
        );
        assert_eq!(
            parse_line("echo 'unterminated"),
            Err(ParseError::UnterminatedQuote)
        );
        assert_eq!(
            parse_line("echo \"unterminated"),
            Err(ParseError::UnterminatedQuote)
        );
        assert_eq!(
            parse_line("echo \"abc\\"),
            Err(ParseError::UnterminatedQuote)
        );
        assert_eq!(
            parse_line("echo $(cat /tmp/a"),
            Err(ParseError::UnterminatedSubst)
        );
        assert_eq!(parse_line("echo ${FOO"), Err(ParseError::UnterminatedSubst));
        assert_eq!(
            parse_line("echo \"${UNTERM\""),
            Err(ParseError::UnterminatedSubst)
        );
        assert_eq!(parse_line("echo ${?x}"), Err(ParseError::UnterminatedSubst));
        assert_eq!(parse_line("echo ${}"), Err(ParseError::UnexpectedToken));
        assert_eq!(parse_line("echo ${1bad}"), Err(ParseError::UnexpectedToken));
        assert_eq!(parse_line("echo ${a-b}"), Err(ParseError::UnexpectedToken));

        assert_eq!(parse_line("| echo"), Err(ParseError::EmptyPipelineStage));
        assert_eq!(parse_line("echo |"), Err(ParseError::EmptyPipelineStage));
        assert_eq!(
            parse_line("echo | | cat"),
            Err(ParseError::EmptyPipelineStage)
        );
        assert_eq!(parse_line("> /tmp/a"), Err(ParseError::EmptyPipelineStage));
        assert_eq!(parse_line("; echo"), Err(ParseError::UnexpectedToken));
        assert_eq!(parse_line("& echo"), Err(ParseError::UnexpectedToken));
        assert_eq!(parse_line("&& echo"), Err(ParseError::UnexpectedToken));
        assert_eq!(parse_line("|| echo"), Err(ParseError::UnexpectedToken));
        assert_eq!(parse_line("echo &&"), Err(ParseError::UnexpectedToken));
        assert_eq!(parse_line("echo ||"), Err(ParseError::UnexpectedToken));
        assert_eq!(parse_line("echo >"), Err(ParseError::MissingRedirectTarget));
        assert_eq!(
            parse_line("echo < | cat"),
            Err(ParseError::MissingRedirectTarget)
        );

        // Capacity checks: > MAX_LINE_LEN, > MAX_TOKENS, > MAX_ARGS, > MAX_ASSIGNS, > MAX_PIPELINE_STAGES, > MAX_COMMANDS, > MAX_LIST_ITEMS.
        let long_line = "a".repeat(MAX_LINE_LEN + 1);
        assert_eq!(parse_line(&long_line), Err(ParseError::CapacityExceeded));

        let many_args = "echo 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16";
        assert_eq!(parse_line(many_args), Err(ParseError::CapacityExceeded));

        let many_assigns = "A=1 B=2 C=3 D=4 E=5 echo";
        assert_eq!(parse_line(many_assigns), Err(ParseError::CapacityExceeded));

        let many_stages = "a | b | c | d | e | f | g";
        assert_eq!(parse_line(many_stages), Err(ParseError::CapacityExceeded));

        let many_items = "a; b; c; d; e; f; g";
        assert_eq!(parse_line(many_items), Err(ParseError::CapacityExceeded));

        let many_cmds = "a | b | c | d | e | f; g | h | i | j | k | l; m";
        assert_eq!(parse_line(many_cmds), Err(ParseError::CapacityExceeded));

        // Hit MAX_TOKENS (64) on both word and operator tokens within 256 bytes
        let many_tokens = "a;".repeat(33);
        assert_eq!(parse_line(&many_tokens), Err(ParseError::CapacityExceeded));
        let many_ops = ";".repeat(65);
        assert_eq!(parse_line(&many_ops), Err(ParseError::CapacityExceeded));

        // Hit MAX_WORD_PARTS (64) within 256 bytes in lexer and in assignment split
        let many_parts = "$a".repeat(65);
        assert_eq!(parse_line(&many_parts), Err(ParseError::CapacityExceeded));
        let assign_overflow = std::format!("A={}", "$a".repeat(63));
        assert_eq!(
            parse_line(&assign_overflow),
            Err(ParseError::CapacityExceeded)
        );
    }
}
