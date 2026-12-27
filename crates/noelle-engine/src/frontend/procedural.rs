//! The T-SQL procedural layer.
//!
//! `sqlparser` understands the general SQL surface but not the parts of T-SQL
//! that hold procedures together: `GO` batches, statements without semicolons,
//! `IF`/`WHILE`/`TRY…CATCH`, `EXEC` named arguments and return variables,
//! `RAISERROR`, `DECLARE` lists, and `CREATE`/`ALTER PROCEDURE`. This module
//! tokenizes those constructs, splits statement boundaries, and delegates the
//! ordinary statements (`SELECT`, DML, `CREATE TABLE`) to the adapter.
//!
//! Nothing here names a `sqlparser` type.

use crate::error::EngineError;
use crate::frontend::sqlparser_adapter;
use crate::ir;
use noelle_types::SqlType;

/// Parses a batch, including `GO` separators, into the IR.
pub(crate) fn parse_batch(source: &str) -> Result<Vec<ir::Statement>, EngineError> {
    let tokens = tokenize(source)?;
    let ranges = split_batches(&tokens)?;
    let mut statements = Vec::new();
    for (start, end) in ranges {
        if start == end {
            continue;
        }
        let mut parser = Parser {
            tokens: &tokens[start..end],
            source,
            pos: 0,
        };
        let mut batch = parser.parse_statements_until(&[])?;
        if !batch.is_empty() {
            if !statements.is_empty() {
                statements.push(ir::Statement::BatchSeparator);
            }
            statements.append(&mut batch);
        }
    }
    Ok(statements)
}

// ---------------------------------------------------------------------------
// Tokens
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TokenKind {
    Word(String),
    Variable(String),
    GlobalVariable(String),
    Number(String),
    String(String),
    Binary(Vec<u8>),
    Symbol(String),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Token {
    pub kind: TokenKind,
    pub line: u32,
    pub start: usize,
    pub end: usize,
    /// `[name]` or `"name"`: a quoted identifier must never be mistaken for a
    /// statement keyword (an alias such as `as "exec"`).
    pub quoted: bool,
}

impl Token {
    /// The word when it was written without quotes, so keyword checks skip
    /// identifiers such as `"exec"`.
    fn bare_word(&self) -> Option<&str> {
        if self.quoted { None } else { self.word() }
    }

    fn word(&self) -> Option<&str> {
        match &self.kind {
            TokenKind::Word(word) => Some(word),
            _ => None,
        }
    }

    fn is_word(&self, expected: &str) -> bool {
        self.word()
            .is_some_and(|word| word.eq_ignore_ascii_case(expected))
    }

    fn is_symbol(&self, expected: &str) -> bool {
        matches!(&self.kind, TokenKind::Symbol(symbol) if symbol == expected)
    }
}

fn tokenize(source: &str) -> Result<Vec<Token>, EngineError> {
    let chars: Vec<(usize, char)> = source.char_indices().collect();
    let mut lexer = Lexer {
        source,
        chars: &chars,
        index: 0,
        line: 1,
    };
    let mut tokens = Vec::new();
    while let Some(token) = lexer.next_token()? {
        tokens.push(token);
    }
    Ok(tokens)
}

struct Lexer<'a> {
    source: &'a str,
    chars: &'a [(usize, char)],
    index: usize,
    line: u32,
}

impl Lexer<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.index).map(|(_, character)| *character)
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars
            .get(self.index + offset)
            .map(|(_, character)| *character)
    }

    fn byte_pos(&self) -> usize {
        self.chars
            .get(self.index)
            .map_or(self.source.len(), |(offset, _)| *offset)
    }

    fn bump(&mut self) -> Option<char> {
        let character = self.peek()?;
        self.index += 1;
        if character == '\n' {
            self.line += 1;
        }
        Some(character)
    }

    fn next_token(&mut self) -> Result<Option<Token>, EngineError> {
        self.skip_trivia()?;
        let line = self.line;
        let start = self.byte_pos();
        let Some(character) = self.peek() else {
            return Ok(None);
        };

        let quoted = matches!(character, '[' | '"');
        let kind = if character == '\''
            || ((character == 'N' || character == 'n') && self.peek_at(1) == Some('\''))
        {
            if character != '\'' {
                self.bump();
            }
            TokenKind::String(self.read_string()?)
        } else if character == '[' {
            self.bump();
            TokenKind::Word(self.read_bracketed()?)
        } else if character == '"' {
            self.bump();
            TokenKind::Word(self.read_quoted()?)
        } else if character.is_ascii_digit()
            || (character == '.' && self.peek_at(1).is_some_and(|next| next.is_ascii_digit()))
        {
            self.read_number(line)?
        } else if character == '@' {
            self.bump();
            if self.peek() == Some('@') {
                self.bump();
                TokenKind::GlobalVariable(self.read_identifier_body())
            } else {
                TokenKind::Variable(self.read_identifier_body())
            }
        } else if is_identifier_start(character) {
            TokenKind::Word(self.read_identifier_body())
        } else if let Some(symbol) = self.read_symbol() {
            TokenKind::Symbol(symbol)
        } else {
            return Err(EngineError::syntax(
                format!("unexpected character '{character}'"),
                line,
            ));
        };

        Ok(Some(Token {
            kind,
            line,
            start,
            end: self.byte_pos(),
            quoted,
        }))
    }

    fn skip_trivia(&mut self) -> Result<(), EngineError> {
        loop {
            match self.peek() {
                Some(character) if character.is_whitespace() => {
                    self.bump();
                }
                Some('-') if self.peek_at(1) == Some('-') => {
                    while let Some(character) = self.peek() {
                        self.bump();
                        if character == '\n' {
                            break;
                        }
                    }
                }
                Some('/') if self.peek_at(1) == Some('*') => {
                    let start_line = self.line;
                    self.bump();
                    self.bump();
                    let mut depth = 1_u32;
                    while depth > 0 {
                        match self.bump() {
                            Some('*') if self.peek() == Some('/') => {
                                self.bump();
                                depth -= 1;
                            }
                            Some('/') if self.peek() == Some('*') => {
                                self.bump();
                                depth += 1;
                            }
                            Some(_) => {}
                            None => {
                                return Err(EngineError::syntax(
                                    "unterminated block comment",
                                    start_line,
                                ));
                            }
                        }
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    fn read_string(&mut self) -> Result<String, EngineError> {
        let start_line = self.line;
        self.bump(); // opening quote
        let mut out = String::new();
        loop {
            match self.bump() {
                Some('\'') => {
                    if self.peek() == Some('\'') {
                        self.bump();
                        out.push('\'');
                    } else {
                        return Ok(out);
                    }
                }
                Some(character) => out.push(character),
                None => {
                    return Err(EngineError::syntax(
                        "unclosed quotation mark after the character string",
                        start_line,
                    ));
                }
            }
        }
    }

    fn read_bracketed(&mut self) -> Result<String, EngineError> {
        let start_line = self.line;
        let mut out = String::new();
        loop {
            match self.bump() {
                Some(']') => {
                    if self.peek() == Some(']') {
                        self.bump();
                        out.push(']');
                    } else {
                        return Ok(out);
                    }
                }
                Some(character) => out.push(character),
                None => {
                    return Err(EngineError::syntax(
                        "unclosed bracketed identifier",
                        start_line,
                    ));
                }
            }
        }
    }

    fn read_quoted(&mut self) -> Result<String, EngineError> {
        let start_line = self.line;
        let mut out = String::new();
        loop {
            match self.bump() {
                Some('"') => {
                    if self.peek() == Some('"') {
                        self.bump();
                        out.push('"');
                    } else {
                        return Ok(out);
                    }
                }
                Some(character) => out.push(character),
                None => {
                    return Err(EngineError::syntax(
                        "unclosed quoted identifier",
                        start_line,
                    ));
                }
            }
        }
    }

    fn read_number(&mut self, line: u32) -> Result<TokenKind, EngineError> {
        if self.peek() == Some('0') && matches!(self.peek_at(1), Some('x' | 'X')) {
            self.bump();
            self.bump();
            let mut digits = String::new();
            while let Some(character) = self.peek() {
                if character.is_ascii_hexdigit() {
                    digits.push(character);
                    self.bump();
                } else {
                    break;
                }
            }
            let bytes = decode_hex(&digits)
                .ok_or_else(|| EngineError::syntax("malformed binary literal", line))?;
            return Ok(TokenKind::Binary(bytes));
        }

        let mut text = String::new();
        while let Some(character) = self.peek() {
            if character.is_ascii_digit() || character == '.' {
                text.push(character);
                self.bump();
            } else {
                break;
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            text.push(self.bump().expect("peeked"));
            if matches!(self.peek(), Some('+' | '-')) {
                text.push(self.bump().expect("peeked"));
            }
            while let Some(character) = self.peek() {
                if character.is_ascii_digit() {
                    text.push(character);
                    self.bump();
                } else {
                    break;
                }
            }
        }
        Ok(TokenKind::Number(text))
    }

    fn read_identifier_body(&mut self) -> String {
        let mut out = String::new();
        while let Some(character) = self.peek() {
            if character.is_alphanumeric() || matches!(character, '_' | '#' | '$') {
                out.push(character);
                self.bump();
            } else {
                break;
            }
        }
        out
    }

    fn read_symbol(&mut self) -> Option<String> {
        for symbol in [
            "<=", ">=", "<>", "!=", "!<", "!>", "+=", "-=", "*=", "/=", "%=", "::",
        ] {
            if symbol
                .chars()
                .enumerate()
                .all(|(offset, expected)| self.peek_at(offset) == Some(expected))
            {
                for _ in 0..symbol.len() {
                    self.bump();
                }
                return Some(symbol.to_owned());
            }
        }
        let character = self.peek()?;
        if "(),;.+-*/%=<>".contains(character) {
            self.bump();
            return Some(character.to_string());
        }
        None
    }
}

fn is_identifier_start(character: char) -> bool {
    character.is_alphabetic() || matches!(character, '_' | '#' | '$')
}

fn decode_hex(digits: &str) -> Option<Vec<u8>> {
    if !digits.len().is_multiple_of(2) {
        return None;
    }
    (0..digits.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&digits[index..index + 2], 16).ok())
        .collect()
}

// ---------------------------------------------------------------------------
// Batch splitting
// ---------------------------------------------------------------------------

/// Returns the token ranges of each batch. `GO` must be the only token on its
/// line (optionally followed by a repeat count), matching `sqlcmd`.
fn split_batches(tokens: &[Token]) -> Result<Vec<(usize, usize)>, EngineError> {
    let mut ranges = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < tokens.len() {
        if is_go_line(tokens, index) {
            ranges.push((start, index));
            let mut next = index + 1;
            if let Some(token) = tokens.get(next)
                && token.line == tokens[index].line
            {
                if let TokenKind::Number(count) = &token.kind {
                    match count.parse::<u32>() {
                        Ok(1) => {}
                        Ok(_) => {
                            return Err(EngineError::unsupported(
                                format!("GO repeat count {count}"),
                                token.line,
                            ));
                        }
                        Err(_) => {
                            return Err(EngineError::syntax("invalid GO count", token.line));
                        }
                    }
                }
                next += 1;
            }
            start = next;
            index = next;
        } else {
            index += 1;
        }
    }
    ranges.push((start, tokens.len()));
    Ok(ranges)
}

fn is_go_line(tokens: &[Token], index: usize) -> bool {
    let token = &tokens[index];
    if !token.is_word("GO") {
        return false;
    }
    let first_on_line = index == 0 || tokens[index - 1].line != token.line;
    if !first_on_line {
        return false;
    }
    match tokens.get(index + 1) {
        None => true,
        Some(next) if next.line != token.line => true,
        Some(next) => {
            matches!(next.kind, TokenKind::Number(_))
                && tokens
                    .get(index + 2)
                    .is_none_or(|after| after.line != token.line)
        }
    }
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

struct Parser<'a> {
    tokens: &'a [Token],
    source: &'a str,
    pos: usize,
}

impl Parser<'_> {
    fn current(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn peek(&self, offset: usize) -> Option<&Token> {
        self.tokens.get(self.pos + offset)
    }

    fn at_end(&self) -> bool {
        self.pos >= self.tokens.len()
    }

    fn line(&self) -> u32 {
        self.current().map_or(1, |token| token.line)
    }

    fn current_word(&self) -> Option<String> {
        self.current()?.word().map(str::to_uppercase)
    }

    fn current_is_word(&self, expected: &str) -> bool {
        self.current().is_some_and(|token| token.is_word(expected))
    }

    fn peek_is_word(&self, offset: usize, expected: &str) -> bool {
        self.peek(offset)
            .is_some_and(|token| token.is_word(expected))
    }

    fn eat_word(&mut self, expected: &str) -> bool {
        if self.current_is_word(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_word(&mut self, expected: &str) -> Result<(), EngineError> {
        if self.eat_word(expected) {
            Ok(())
        } else {
            Err(EngineError::syntax_near(expected, self.line()))
        }
    }

    fn eat_symbol(&mut self, expected: &str) -> bool {
        if self
            .current()
            .is_some_and(|token| token.is_symbol(expected))
        {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_symbol(&mut self, expected: &str) -> Result<(), EngineError> {
        if self.eat_symbol(expected) {
            Ok(())
        } else {
            Err(EngineError::syntax_near(expected, self.line()))
        }
    }

    fn token_text(&self) -> String {
        match self.current().map(|token| &token.kind) {
            Some(TokenKind::Word(word)) => word.clone(),
            Some(TokenKind::Variable(name)) => format!("@{name}"),
            Some(TokenKind::GlobalVariable(name)) => format!("@@{name}"),
            Some(TokenKind::Number(number)) => number.clone(),
            Some(TokenKind::String(_)) => "string".to_owned(),
            Some(TokenKind::Binary(_)) => "binary".to_owned(),
            Some(TokenKind::Symbol(symbol)) => symbol.clone(),
            None => "end of file".to_owned(),
        }
    }

    fn slice(&self, start: usize, end: usize) -> &str {
        if start >= end {
            return "";
        }
        let begin = self.tokens[start].start;
        let finish = self.tokens[end - 1].end;
        &self.source[begin..finish]
    }

    fn parse_statements_until(
        &mut self,
        terminators: &[&str],
    ) -> Result<Vec<ir::Statement>, EngineError> {
        let mut statements = Vec::new();
        loop {
            while self.eat_symbol(";") {}
            if self.at_end() {
                break;
            }
            if self
                .current_word()
                .is_some_and(|word| terminators.iter().any(|term| *term == word))
            {
                break;
            }
            let before = self.pos;
            let statement = self.parse_statement()?;
            if self.pos == before {
                return Err(EngineError::syntax_near(&self.token_text(), self.line()));
            }
            statements.push(statement);
        }
        Ok(statements)
    }

    fn parse_statement(&mut self) -> Result<ir::Statement, EngineError> {
        let line = self.line();
        let Some(word) = self.current_word() else {
            return Err(EngineError::syntax_near(&self.token_text(), line));
        };
        match word.as_str() {
            "IF" => self.parse_if(),
            "WHILE" => self.parse_while(),
            "BEGIN" => self.parse_begin(),
            "BREAK" => {
                self.pos += 1;
                Ok(ir::Statement::Break)
            }
            "CONTINUE" => {
                self.pos += 1;
                Ok(ir::Statement::Continue)
            }
            "WAITFOR" => self.parse_waitfor(),
            "KILL" => self.parse_kill(),
            "RETURN" => self.parse_return(),
            "PRINT" => self.parse_print(),
            "RAISERROR" => self.parse_raiserror(),
            "THROW" => self.parse_throw(),
            "DECLARE" => self.parse_declare(),
            "EXEC" | "EXECUTE" => self.parse_exec(),
            "OPEN" => self.parse_cursor_open(),
            "CLOSE" => self.parse_cursor_close(),
            "DEALLOCATE" => self.parse_cursor_deallocate(),
            "FETCH" => self.parse_fetch(),
            "SET" => self.parse_set(),
            "USE" => self.parse_use(),
            "BACKUP" => self.parse_backup(),
            "RESTORE" => self.parse_restore(),
            "COMMIT" => self.parse_commit(),
            "ROLLBACK" => self.parse_rollback(),
            "SAVE" => self.parse_save(),
            "ENABLE" | "DISABLE" => self.parse_set_trigger(),
            "DBCC" => self.parse_dbcc(),
            "CREATE" => self.parse_create_or_general(),
            "ALTER" => self.parse_alter(),
            "DROP" => self.parse_drop(),
            // `RECONFIGURE [WITH OVERRIDE]`: accepted and ignored.
            "RECONFIGURE" => {
                self.pos = self.statement_end(self.pos);
                Ok(ir::Statement::NoOp)
            }
            // `UPDATE STATISTICS`: there is no optimiser to feed.
            "UPDATE"
                if self
                    .tokens
                    .get(self.pos + 1)
                    .is_some_and(|token| token.is_word("STATISTICS")) =>
            {
                self.pos = self.statement_end(self.pos);
                Ok(ir::Statement::NoOp)
            }
            "SELECT" | "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "TRUNCATE" | "WITH" => {
                self.parse_general()
            }
            "END" | "ELSE" => Err(EngineError::syntax_near(&word, line)),
            _ => Err(EngineError::unsupported(word, line)),
        }
    }

    /// `DBCC CHECKIDENT (<table>[, RESEED[, <value>]])`.
    fn parse_dbcc(&mut self) -> Result<ir::Statement, EngineError> {
        let line = self.line();
        self.pos += 1;
        if !self.eat_word("CHECKIDENT") {
            return Err(EngineError::unsupported(
                format!("DBCC {}", self.token_text().to_uppercase()),
                line,
            ));
        }
        if !self.eat_symbol("(") {
            return Err(EngineError::syntax_near(&self.token_text(), line));
        }
        let close = self.matching_paren(self.pos - 1).ok_or_else(|| {
            EngineError::syntax("DBCC CHECKIDENT is missing its closing parenthesis", line)
        })?;
        // Both `DBCC CHECKIDENT ('dbo.t', …)` and the unquoted spelling occur.
        let table = match self.current().map(|token| &token.kind) {
            Some(TokenKind::String(name)) => {
                let name = name.clone();
                self.pos += 1;
                name
            }
            _ => self.parse_object_name()?,
        };
        let mut reseed = None;
        if self.eat_symbol(",") {
            if !self.eat_word("RESEED") {
                return Err(EngineError::unsupported("DBCC CHECKIDENT option", line));
            }
            let mut value = None;
            if self.eat_symbol(",") {
                let start = self.pos;
                if start >= close {
                    return Err(EngineError::syntax_near("reseed value", line));
                }
                value = Some(self.parse_expression(start, close, line)?);
                self.pos = close;
            }
            reseed = Some(value);
        }
        if self.pos != close {
            return Err(EngineError::syntax_near(&self.token_text(), line));
        }
        self.pos = close + 1;
        // `WITH NO_INFOMSGS` only suppresses the report.
        if self.eat_word("WITH") {
            let _ = self.eat_word("NO_INFOMSGS");
        }
        Ok(ir::Statement::CheckIdent { table, reseed })
    }

    /// `DROP TRIGGER <name>[, …]`, which `sqlparser` does not model.
    fn parse_drop(&mut self) -> Result<ir::Statement, EngineError> {
        if self.peek(1).is_some_and(|token| token.is_word("DATABASE")) {
            self.pos += 2;
            let name = self.parse_object_name()?;
            self.skip_to_statement_end();
            return Ok(ir::Statement::DropDatabase(name));
        }
        let start = self.pos;
        self.expect_word("DROP")?;
        let object = if self.eat_word("TRIGGER") {
            ir::DropObject::Trigger
        } else if self.eat_word("SEQUENCE") {
            ir::DropObject::Sequence
        } else {
            self.pos = start;
            return self.parse_general();
        };
        let if_exists = self.eat_word("IF") && self.eat_word("EXISTS");
        let mut names = Vec::new();
        loop {
            names.push(self.parse_object_name()?);
            if !self.eat_symbol(",") {
                break;
            }
        }
        Ok(ir::Statement::Drop(ir::Drop {
            object,
            if_exists,
            names,
        }))
    }

    /// The `AS` that starts a procedure body: the first top-level `AS` that is
    /// not the `AS` of `WITH EXECUTE AS …`.
    fn procedure_body_as(&self, start: usize) -> Option<usize> {
        let mut depth = 0_i32;
        for index in start..self.tokens.len() {
            let token = &self.tokens[index];
            if token.is_symbol("(") {
                depth += 1;
            } else if token.is_symbol(")") {
                depth = (depth - 1).max(0);
            } else if depth == 0 && token.is_word("AS") {
                let follows_execute = index > start && self.tokens[index - 1].is_word("EXECUTE");
                if !follows_execute {
                    return Some(index);
                }
            }
        }
        None
    }

    /// Where a procedure's options begin: the last top-level `WITH …` (or
    /// `EXECUTE AS …`) before `AS`.
    ///
    /// T-SQL puts `WITH ENCRYPTION`, `WITH RECOMPILE`, `WITH EXECUTE AS …` and
    /// their like between the parameter list and the body. `WITH` never occurs
    /// inside a parameter list, so the last one at depth zero marks the split.
    fn procedure_options_start(&self, start: usize, as_index: usize) -> usize {
        let mut depth = 0_i32;
        let mut with = None;
        let mut execute_as = None;
        for index in start..as_index {
            let token = &self.tokens[index];
            if token.is_symbol("(") {
                depth += 1;
            } else if token.is_symbol(")") {
                depth = (depth - 1).max(0);
            } else if depth == 0 {
                if token.is_word("WITH") {
                    with = Some(index);
                } else if token.is_word("EXECUTE")
                    && self
                        .tokens
                        .get(index + 1)
                        .is_some_and(|next| next.is_word("AS"))
                {
                    execute_as = Some(index);
                }
            }
        }
        // `WITH EXECUTE AS …` opens at its `WITH`; a bare `EXECUTE AS …` is the
        // only form without one.
        with.or(execute_as).unwrap_or(as_index)
    }

    /// `ENABLE|DISABLE TRIGGER <name|ALL> ON <table>`.
    fn parse_set_trigger(&mut self) -> Result<ir::Statement, EngineError> {
        let enable = self.current_is_word("ENABLE");
        self.pos += 1;
        self.expect_word("TRIGGER")?;
        let name = if self.eat_word("ALL") {
            None
        } else {
            Some(self.parse_object_name()?)
        };
        self.expect_word("ON")?;
        let table = self.parse_object_name()?;
        Ok(ir::Statement::SetTrigger {
            table,
            name,
            enable,
        })
    }

    fn parse_if(&mut self) -> Result<ir::Statement, EngineError> {
        let line = self.line();
        self.expect_word("IF")?;
        let condition = self.take_condition(line)?;
        let then_branch = self.parse_branch()?;
        // `IF … <statement>; ELSE …` is legal: the semicolon ends the branch,
        // not the whole IF.
        while self.eat_symbol(";") {}
        let else_branch = if self.eat_word("ELSE") {
            self.parse_branch()?
        } else {
            Vec::new()
        };
        Ok(ir::Statement::If {
            condition,
            then_branch,
            else_branch,
        })
    }

    fn parse_while(&mut self) -> Result<ir::Statement, EngineError> {
        let line = self.line();
        self.expect_word("WHILE")?;
        let condition = self.take_condition(line)?;
        let body = self.parse_branch()?;
        Ok(ir::Statement::While { condition, body })
    }

    /// Parses one statement; a `BEGIN … END` block contributes its contents.
    fn parse_branch(&mut self) -> Result<Vec<ir::Statement>, EngineError> {
        let statement = self.parse_statement()?;
        Ok(match statement {
            ir::Statement::Block(inner) => inner,
            other => vec![other],
        })
    }

    fn parse_begin(&mut self) -> Result<ir::Statement, EngineError> {
        let line = self.line();
        self.expect_word("BEGIN")?;
        if self.eat_word("TRAN") || self.eat_word("TRANSACTION") || self.eat_word("WORK") {
            let _ = self.take_savepoint_name();
            return Ok(ir::Statement::BeginTransaction);
        }
        if self.eat_word("TRY") {
            return self.parse_try_block();
        }
        if self.current_is_word("CATCH") {
            return Err(EngineError::syntax_near("CATCH", line));
        }
        if let Some(word) = self.current_word()
            && matches!(word.as_str(), "DISTRIBUTED" | "DIALOG" | "CONVERSATION")
        {
            return Err(EngineError::unsupported(format!("BEGIN {word}"), line));
        }
        let body = self.parse_statements_until(&["END"])?;
        self.expect_word("END")?;
        Ok(ir::Statement::Block(body))
    }

    fn parse_try_block(&mut self) -> Result<ir::Statement, EngineError> {
        let try_block = self.parse_statements_until(&["END"])?;
        self.expect_word("END")?;
        self.expect_word("TRY")?;
        self.expect_word("BEGIN")?;
        self.expect_word("CATCH")?;
        let catch_block = self.parse_statements_until(&["END"])?;
        self.expect_word("END")?;
        self.expect_word("CATCH")?;
        Ok(ir::Statement::TryCatch {
            try_block,
            catch_block,
        })
    }

    fn take_savepoint_name(&mut self) -> Option<String> {
        if self.current().is_some_and(|token| token.word().is_some())
            && !self.at_statement_boundary()
        {
            let name = self.token_text();
            self.pos += 1;
            return Some(name);
        }
        None
    }

    fn parse_commit(&mut self) -> Result<ir::Statement, EngineError> {
        self.expect_word("COMMIT")?;
        let _ = self.eat_word("TRAN") || self.eat_word("TRANSACTION") || self.eat_word("WORK");
        let _ = self.take_savepoint_name();
        Ok(ir::Statement::CommitTransaction)
    }

    fn parse_rollback(&mut self) -> Result<ir::Statement, EngineError> {
        self.expect_word("ROLLBACK")?;
        let _ = self.eat_word("TRAN") || self.eat_word("TRANSACTION") || self.eat_word("WORK");
        Ok(match self.take_savepoint_name() {
            Some(name) => ir::Statement::RollbackSavepoint(name),
            None => ir::Statement::RollbackTransaction,
        })
    }

    /// `SAVE TRANSACTION <name>`.
    fn parse_save(&mut self) -> Result<ir::Statement, EngineError> {
        self.expect_word("SAVE")?;
        let _ = self.eat_word("TRAN") || self.eat_word("TRANSACTION");
        let Some(name) = self.take_savepoint_name() else {
            return Err(EngineError::syntax(
                "SAVE TRANSACTION requires a name",
                self.line(),
            ));
        };
        Ok(ir::Statement::SaveTransaction(name))
    }

    /// `BACKUP DATABASE <name> TO DISK = '<path>' WITH …`.
    fn parse_backup(&mut self) -> Result<ir::Statement, EngineError> {
        self.expect_word("BACKUP")?;
        self.expect_word("DATABASE")?;
        let database = self.parse_object_name()?;
        self.expect_word("TO")?;
        self.expect_word("DISK")?;
        let Some(path) = self.take_string_literal() else {
            return Err(EngineError::syntax(
                "BACKUP requires a DISK path",
                self.line(),
            ));
        };
        self.skip_to_statement_end();
        Ok(ir::Statement::BackupDatabase { database, path })
    }

    /// `RESTORE DATABASE <name> FROM DISK = '<path>' WITH …` or
    /// `RESTORE FILELISTONLY FROM DISK = '<path>'`; `MOVE` clauses name files
    /// the simulator does not keep.
    fn parse_restore(&mut self) -> Result<ir::Statement, EngineError> {
        self.expect_word("RESTORE")?;
        if self.eat_word("FILELISTONLY") {
            self.expect_word("FROM")?;
            self.expect_word("DISK")?;
            let Some(path) = self.take_string_literal() else {
                return Err(EngineError::syntax(
                    "RESTORE FILELISTONLY requires a DISK path",
                    self.line(),
                ));
            };
            self.skip_to_statement_end();
            return Ok(ir::Statement::RestoreFileListOnly { path });
        }
        self.expect_word("DATABASE")?;
        let database = self.parse_object_name()?;
        self.expect_word("FROM")?;
        self.expect_word("DISK")?;
        let Some(path) = self.take_string_literal() else {
            return Err(EngineError::syntax(
                "RESTORE requires a DISK path",
                self.line(),
            ));
        };
        let mut replace = false;
        let mut moves = Vec::new();
        if self.eat_word("WITH") {
            loop {
                if self.eat_word("REPLACE") && !replace {
                    replace = true;
                } else if self.eat_word("MOVE") {
                    let logical = self.take_string_literal().ok_or_else(|| {
                        EngineError::syntax("MOVE requires a logical name", self.line())
                    })?;
                    self.expect_word("TO")?;
                    let destination = self.take_string_literal().ok_or_else(|| {
                        EngineError::syntax("MOVE requires a destination", self.line())
                    })?;
                    moves.push((logical, destination));
                } else {
                    return Err(EngineError::unsupported("RESTORE option", self.line()));
                }
                if !self.eat_symbol(",") {
                    break;
                }
            }
        }
        Ok(ir::Statement::RestoreDatabase {
            database,
            path,
            replace,
            moves,
        })
    }

    fn take_string_literal(&mut self) -> Option<String> {
        let _ = self.eat_symbol("=");
        let value = match self.current().map(|token| &token.kind) {
            Some(TokenKind::String(value)) => value.clone(),
            _ => return None,
        };
        self.pos += 1;
        Some(value)
    }

    fn skip_to_statement_end(&mut self) {
        while let Some(token) = self.current() {
            if token.is_symbol(";") || self.at_statement_boundary() {
                break;
            }
            self.pos += 1;
        }
    }

    fn parse_return(&mut self) -> Result<ir::Statement, EngineError> {
        let line = self.line();
        self.expect_word("RETURN")?;
        let start = self.pos;
        let end = self.expression_end(start, false);
        if end == start {
            return Ok(ir::Statement::Return(None));
        }
        let value = self.parse_expression(start, end, line)?;
        self.pos = end;
        Ok(ir::Statement::Return(Some(value)))
    }

    /// `KILL <spid>`: accepted and ignored; the cancelled request has already
    /// been stopped by its ATTENTION packet.
    fn parse_kill(&mut self) -> Result<ir::Statement, EngineError> {
        let line = self.line();
        self.expect_word("KILL")?;
        let Some(Token {
            kind: TokenKind::Number(spid),
            ..
        }) = self.current()
        else {
            return Err(EngineError::syntax_near("a session id", line));
        };
        let spid = spid
            .parse::<i32>()
            .map_err(|_| EngineError::syntax("session id out of range", line))?;
        self.pos += 1;
        Ok(ir::Statement::Kill(spid))
    }

    /// `WAITFOR DELAY 'hh:mm:ss'` and `WAITFOR TIME 'hh:mm:ss'`.
    fn parse_waitfor(&mut self) -> Result<ir::Statement, EngineError> {
        let line = self.line();
        self.expect_word("WAITFOR")?;
        if self.eat_word("TIME") {
            let start = self.pos;
            let end = self.expression_end(start, false);
            if end == start {
                return Err(EngineError::syntax_near("WAITFOR value", line));
            }
            self.pos = end;
            return Ok(ir::Statement::WaitFor { delay: None });
        }
        if !self.eat_word("DELAY") {
            return Err(EngineError::unsupported("this WAITFOR form", line));
        }
        let start = self.pos;
        let end = self.expression_end(start, false);
        let delay = match self.tokens.get(start).map(|token| &token.kind) {
            Some(TokenKind::String(text)) if end == start + 1 => parse_waitfor_delay(text)
                .ok_or_else(|| EngineError::syntax("WAITFOR DELAY is not a time", line))?,
            _ => {
                return Err(EngineError::unsupported(
                    "WAITFOR DELAY with a non-literal value",
                    line,
                ));
            }
        };
        self.pos = end;
        Ok(ir::Statement::WaitFor { delay: Some(delay) })
    }

    fn parse_print(&mut self) -> Result<ir::Statement, EngineError> {
        let line = self.line();
        self.expect_word("PRINT")?;
        let start = self.pos;
        let end = self.expression_end(start, false);
        if end == start {
            return Err(EngineError::syntax_near("end of statement", line));
        }
        let value = self.parse_expression(start, end, line)?;
        self.pos = end;
        Ok(ir::Statement::Print(value))
    }

    fn parse_raiserror(&mut self) -> Result<ir::Statement, EngineError> {
        let line = self.line();
        self.expect_word("RAISERROR")?;
        self.expect_symbol("(")?;
        let close = self.matching_paren(self.pos - 1).ok_or_else(|| {
            EngineError::syntax("RAISERROR is missing its closing parenthesis", line)
        })?;
        let argument_ranges = self.split_arguments(self.pos, close);
        if argument_ranges.is_empty() {
            return Err(EngineError::syntax("RAISERROR requires a message", line));
        }
        let message = self.parse_expression(argument_ranges[0].0, argument_ranges[0].1, line)?;
        let severity = match argument_ranges.get(1) {
            Some((start, end)) => self.parse_expression(*start, *end, line)?,
            None => ir::Expr::Literal(noelle_types::SqlValue::Int(16)),
        };
        let state = match argument_ranges.get(2) {
            Some((start, end)) => self.parse_expression(*start, *end, line)?,
            None => ir::Expr::Literal(noelle_types::SqlValue::Int(1)),
        };
        self.pos = close + 1;
        if self.eat_word("WITH") && !self.eat_word("NOWAIT") {
            return Err(EngineError::unsupported("RAISERROR WITH option", line));
        }
        Ok(ir::Statement::Raiserror {
            message,
            severity,
            state,
        })
    }

    /// `THROW <number>, <message>, <state>` or a bare `THROW;`.
    fn parse_throw(&mut self) -> Result<ir::Statement, EngineError> {
        let line = self.line();
        self.expect_word("THROW")?;
        if self.current().is_none_or(|token| {
            token.is_symbol(";") || token.is_word("END") || self.at_statement_boundary()
        }) {
            return Ok(ir::Statement::Throw(None));
        }
        let mut arguments = Vec::new();
        for _ in 0..3 {
            let start = self.pos;
            let end = self.expression_end(start, true);
            if end == start {
                return Err(EngineError::syntax("THROW requires three arguments", line));
            }
            arguments.push(self.parse_expression(start, end, line)?);
            self.pos = end;
            if arguments.len() < 3 && !self.eat_symbol(",") {
                return Err(EngineError::syntax("THROW requires three arguments", line));
            }
        }
        let mut arguments = arguments.into_iter();
        let number = arguments.next().expect("three arguments");
        let message = arguments.next().expect("three arguments");
        let state = arguments.next().expect("three arguments");
        Ok(ir::Statement::Throw(Some((number, message, state))))
    }

    fn parse_declare(&mut self) -> Result<ir::Statement, EngineError> {
        let line = self.line();
        self.expect_word("DECLARE")?;
        if self.current().is_some_and(|token| token.word().is_some()) {
            return self.parse_declare_cursor(line);
        }
        let mut declarations = Vec::new();
        loop {
            let name = self.take_variable()?;
            if self.current_is_word("TABLE") {
                if !declarations.is_empty() {
                    return Err(EngineError::syntax(
                        "a table variable cannot share a DECLARE list",
                        line,
                    ));
                }
                return self.parse_table_variable(name, line);
            }
            let type_start = self.pos;
            let type_end = self.data_type_end(type_start);
            if type_end == type_start {
                return Err(EngineError::syntax_near(&self.token_text(), line));
            }
            let data_type = match sqlparser_adapter::parse_data_type_text(
                self.slice(type_start, type_end),
                line,
            ) {
                Ok(data_type) => data_type,
                Err(error)
                    if type_end - type_start == 1 && self.tokens[type_start].word().is_some() =>
                {
                    // `DECLARE @t table_planejtrilho` names a table type whose
                    // `CREATE TYPE` the export does not carry. The table is
                    // created from the columns the following INSERT supplies.
                    let _ = error;
                    self.pos = type_end;
                    if self.eat_symbol("=") {
                        let start = self.pos;
                        let end = self.expression_end(start, true);
                        self.pos = end;
                    }
                    if self.eat_symbol(",") {
                        continue;
                    }
                    break;
                }
                Err(error) => return Err(error),
            };
            self.pos = type_end;
            let initial = if self.eat_symbol("=") {
                let start = self.pos;
                let end = self.expression_end(start, true);
                if end == start {
                    return Err(EngineError::syntax_near("end of expression", line));
                }
                let value = self.parse_expression(start, end, line)?;
                self.pos = end;
                Some(value)
            } else {
                None
            };
            declarations.push(ir::VariableDeclaration {
                name,
                data_type,
                initial,
            });
            if self.eat_symbol(",") {
                continue;
            }
            break;
        }
        Ok(ir::Statement::Declare { declarations })
    }

    /// `DECLARE @t TABLE (…)`, whose column list follows `CREATE TABLE`.
    fn parse_table_variable(
        &mut self,
        name: String,
        line: u32,
    ) -> Result<ir::Statement, EngineError> {
        self.expect_word("TABLE")?;
        let open = self.pos;
        if !self.current().is_some_and(|token| token.is_symbol("(")) {
            return Err(EngineError::syntax(
                "DECLARE @t TABLE requires a column list",
                line,
            ));
        }
        let close = self.matching_paren(open).ok_or_else(|| {
            EngineError::syntax("DECLARE @t TABLE is missing its closing parenthesis", line)
        })?;
        let definition = self.slice(open, close + 1).to_owned();
        let (columns, constraints) =
            sqlparser_adapter::parse_table_definition(&name, &definition, line)?;
        self.pos = close + 1;
        Ok(ir::Statement::DeclareTable(ir::TableVariable {
            name,
            columns,
            constraints,
        }))
    }

    /// `DECLARE <cursor> [LOCAL|GLOBAL] [FORWARD_ONLY|SCROLL] [STATIC|…] FOR <query>`.
    fn parse_declare_cursor(&mut self, line: u32) -> Result<ir::Statement, EngineError> {
        let name = match self.current().and_then(Token::word) {
            Some(name) => name.to_owned(),
            None => return Err(EngineError::syntax_near(&self.token_text(), line)),
        };
        self.pos += 1;

        let mut local = false;
        loop {
            if self.eat_word("FOR") {
                break;
            }
            let Some(word) = self.current_word() else {
                return Err(EngineError::syntax_near(&self.token_text(), line));
            };
            if word == "LOCAL" {
                local = true;
            }
            match word.as_str() {
                "CURSOR" | "LOCAL" | "GLOBAL" | "FORWARD_ONLY" | "SCROLL" | "STATIC" | "KEYSET"
                | "DYNAMIC" | "FAST_FORWARD" | "READ_ONLY" | "SCROLL_LOCKS" | "OPTIMISTIC"
                | "TYPE_WARNING" | "INSENSITIVE" => self.pos += 1,
                _ => {
                    return Err(EngineError::unsupported(
                        format!("cursor option {word}"),
                        line,
                    ));
                }
            }
        }

        let start = self.pos;
        // `DECLARE c CURSOR FOR <query> [FOR UPDATE [OF col]]`; the trailing
        // cursor clause is not part of the query. Search the whole tail for
        // it first: `statement_end` stops at the clause's `UPDATE`.
        let clause = self.cursor_query_end(start, self.tokens.len());
        let mut raw_end = self.statement_end(start);
        let end = if clause < raw_end {
            raw_end = self.cursor_clause_end(clause);
            clause
        } else {
            raw_end
        };
        if end == start {
            return Err(EngineError::syntax("DECLARE CURSOR requires a query", line));
        }
        let end = self.trim_option_clause(start, end)?;
        let text = self.slice(start, end);
        let statement = sqlparser_adapter::parse_statement_text(text, line)?;
        let ir::Statement::Select(mut query) = statement else {
            return Err(EngineError::unsupported(
                "cursor FOR statement other than SELECT",
                line,
            ));
        };
        // `CURSOR FOR ( SELECT … )` wraps the query once more.
        while let ir::SetExpr::Query(inner) = query.body {
            query = *inner;
        }
        self.pos = raw_end;
        Ok(ir::Statement::DeclareCursor {
            name,
            query: Box::new(query),
            local,
        })
    }

    fn parse_cursor_open(&mut self) -> Result<ir::Statement, EngineError> {
        self.expect_word("OPEN")?;
        let name = self.cursor_name()?;
        Ok(ir::Statement::OpenCursor { name })
    }

    fn parse_cursor_close(&mut self) -> Result<ir::Statement, EngineError> {
        self.expect_word("CLOSE")?;
        let name = self.cursor_name()?;
        Ok(ir::Statement::CloseCursor { name })
    }

    fn parse_cursor_deallocate(&mut self) -> Result<ir::Statement, EngineError> {
        self.expect_word("DEALLOCATE")?;
        let name = self.cursor_name()?;
        Ok(ir::Statement::DeallocateCursor { name })
    }

    fn cursor_name(&mut self) -> Result<String, EngineError> {
        let _ = self.eat_word("GLOBAL");
        match self.current().and_then(Token::word) {
            Some(name) => {
                let name = name.to_owned();
                self.pos += 1;
                Ok(name)
            }
            None => Err(EngineError::syntax_near(&self.token_text(), self.line())),
        }
    }

    /// `FETCH [NEXT] [FROM] <cursor> [INTO @a, @b]`.
    fn parse_fetch(&mut self) -> Result<ir::Statement, EngineError> {
        let line = self.line();
        self.expect_word("FETCH")?;
        if self.eat_word("NEXT") {
            // The only orientation wave 1 needs.
        } else if self.current_word().is_some_and(|word| {
            matches!(
                word.as_str(),
                "PRIOR" | "FIRST" | "LAST" | "ABSOLUTE" | "RELATIVE"
            )
        }) {
            return Err(EngineError::unsupported(
                format!("FETCH {}", self.current_word().unwrap_or_default()),
                line,
            ));
        }
        let _ = self.eat_word("FROM");
        let cursor = self.cursor_name()?;
        let mut into = Vec::new();
        if self.eat_word("INTO") {
            loop {
                into.push(self.take_variable()?);
                if !self.eat_symbol(",") {
                    break;
                }
            }
        }
        Ok(ir::Statement::Fetch { cursor, into })
    }

    fn take_variable(&mut self) -> Result<String, EngineError> {
        match self.current().map(|token| &token.kind) {
            Some(TokenKind::Variable(name)) => {
                let name = name.clone();
                self.pos += 1;
                Ok(name)
            }
            _ => Err(EngineError::syntax_near(&self.token_text(), self.line())),
        }
    }

    fn parse_exec(&mut self) -> Result<ir::Statement, EngineError> {
        let line = self.line();
        self.pos += 1; // EXEC / EXECUTE
        let return_variable = if matches!(
            self.current().map(|token| &token.kind),
            Some(TokenKind::Variable(_))
        ) && self.peek(1).is_some_and(|token| token.is_symbol("="))
        {
            let name = self.take_variable()?;
            self.expect_symbol("=")?;
            Some(name)
        } else {
            None
        };

        if self.current().is_some_and(|token| token.is_symbol("(")) {
            let open = self.pos;
            let close = self.matching_paren(open).ok_or_else(|| {
                EngineError::syntax("EXEC() is missing its closing parenthesis", line)
            })?;
            let ranges = self.split_arguments(open + 1, close);
            let mut arguments = Vec::with_capacity(ranges.len());
            for (start, end) in ranges {
                let value = self.parse_expression(start, end, line)?;
                arguments.push(ir::ExecArgument {
                    name: None,
                    value: ir::ExecArgumentValue::Expr(value),
                    output: false,
                });
            }
            self.pos = close + 1;
            return Ok(ir::Statement::ExecDynamic { arguments });
        }
        if matches!(
            self.current().map(|token| &token.kind),
            Some(TokenKind::String(_))
        ) {
            return Err(EngineError::syntax_near(&self.token_text(), line));
        }
        if matches!(
            self.current().map(|token| &token.kind),
            Some(TokenKind::Variable(_))
        ) {
            return Err(EngineError::unsupported("EXEC @variable", line));
        }

        let procedure = self.parse_object_name()?;
        let mut arguments = Vec::new();
        loop {
            if self.at_end()
                || self.current().is_some_and(|token| token.is_symbol(";"))
                || self.at_statement_boundary()
            {
                break;
            }
            let (name, value) = if matches!(
                self.current().map(|token| &token.kind),
                Some(TokenKind::Variable(_))
            ) && self.peek(1).is_some_and(|token| token.is_symbol("="))
            {
                let name = self.take_variable()?;
                self.expect_symbol("=")?;
                let value = if self.eat_word("DEFAULT") {
                    ir::ExecArgumentValue::Default
                } else {
                    self.take_argument(line)?
                };
                (Some(name), value)
            } else if self.current_is_word("DEFAULT") {
                self.pos += 1;
                (None, ir::ExecArgumentValue::Default)
            } else {
                (None, self.take_argument(line)?)
            };
            let output = self.eat_word("OUTPUT") || self.eat_word("OUT");
            arguments.push(ir::ExecArgument {
                name,
                value,
                output,
            });
            if self.eat_symbol(",") {
                continue;
            }
            break;
        }
        if !self.at_end()
            && !self.current().is_some_and(|token| token.is_symbol(";"))
            && !self.at_statement_boundary()
        {
            return Err(EngineError::syntax_near(&self.token_text(), line));
        }
        Ok(ir::Statement::Exec(ir::ExecStatement {
            procedure,
            return_variable,
            arguments,
        }))
    }

    fn take_argument(&mut self, line: u32) -> Result<ir::ExecArgumentValue, EngineError> {
        let start = self.pos;
        let end = self.argument_end(start);
        if end == start {
            return Err(EngineError::syntax_near(&self.token_text(), line));
        }
        let value = self.parse_expression(start, end, line)?;
        self.pos = end;
        Ok(ir::ExecArgumentValue::Expr(value))
    }

    fn parse_set(&mut self) -> Result<ir::Statement, EngineError> {
        let line = self.line();
        self.expect_word("SET")?;
        if matches!(
            self.current().map(|token| &token.kind),
            Some(TokenKind::Variable(_))
        ) {
            let name = self.take_variable()?;
            if self.eat_symbol("=") {
                let start = self.pos;
                let end = self.expression_end(start, false);
                if end == start {
                    return Err(EngineError::syntax_near("end of expression", line));
                }
                let value = self.parse_expression(start, end, line)?;
                self.pos = end;
                return Ok(ir::Statement::SetVariable { name, value });
            }
            let compound = self.current().and_then(|token| match &token.kind {
                TokenKind::Symbol(symbol) if symbol.len() == 2 && symbol.ends_with('=') => {
                    Some(symbol.as_str())
                }
                _ => None,
            });
            if let Some(symbol) = compound {
                let op = match symbol {
                    "+=" => ir::BinaryOp::Add,
                    "-=" => ir::BinaryOp::Subtract,
                    "*=" => ir::BinaryOp::Multiply,
                    "/=" => ir::BinaryOp::Divide,
                    "%=" => ir::BinaryOp::Modulo,
                    _ => return Err(EngineError::unsupported("compound assignment", line)),
                };
                self.pos += 1;
                let start = self.pos;
                let end = self.expression_end(start, false);
                if end == start {
                    return Err(EngineError::syntax_near("end of expression", line));
                }
                let right = self.parse_expression(start, end, line)?;
                self.pos = end;
                return Ok(ir::Statement::SetVariable {
                    name: name.clone(),
                    value: ir::Expr::Binary {
                        op,
                        left: Box::new(ir::Expr::Variable(name)),
                        right: Box::new(right),
                    },
                });
            }
            return Err(EngineError::syntax_near(&self.token_text(), line));
        }

        let Some(option) = self.current_word() else {
            return Err(EngineError::syntax_near(&self.token_text(), line));
        };
        if option == "TRANSACTION" {
            // `SET TRANSACTION ISOLATION LEVEL …` becomes the session option
            // `sys.dm_exec_sessions.transaction_isolation_level` reports.
            self.pos += 1;
            if self.eat_word("ISOLATION") && self.eat_word("LEVEL") {
                let Some(first) = self.current_word() else {
                    return Err(EngineError::syntax_near("isolation level", line));
                };
                self.pos += 1;
                // `READ COMMITTED`, `READ UNCOMMITTED` and `REPEATABLE READ`
                // are two words.
                let second = self.current_word().filter(|word| !starts_statement(word));
                if second.is_some() {
                    self.pos += 1;
                }
                let level = match (first.as_str(), second.as_deref()) {
                    ("READ", Some("UNCOMMITTED")) => 1,
                    ("READ", Some("COMMITTED")) => 2,
                    ("REPEATABLE", Some("READ")) => 3,
                    ("SERIALIZABLE", _) => 4,
                    ("SNAPSHOT", _) => 5,
                    _ => return Err(EngineError::syntax_near(&first, line)),
                };
                return Ok(ir::Statement::SetOption {
                    name: "transaction_isolation_level".to_owned(),
                    value: ir::Expr::Literal(noelle_types::SqlValue::Int(level)),
                });
            }
            return Err(EngineError::unsupported("SET TRANSACTION", line));
        }
        if option.eq_ignore_ascii_case("IDENTITY_INSERT") {
            self.pos += 1;
            let table = self.parse_object_name()?;
            let on = if self.eat_word("ON") {
                true
            } else if self.eat_word("OFF") {
                false
            } else {
                return Err(EngineError::syntax_near(&self.token_text(), line));
            };
            return Ok(ir::Statement::SetIdentityInsert { table, on });
        }
        self.pos += 1;
        let value = if self.eat_word("ON") {
            ir::Expr::Literal(noelle_types::SqlValue::Bit(true))
        } else if self.eat_word("OFF") {
            ir::Expr::Literal(noelle_types::SqlValue::Bit(false))
        } else {
            // `SET DATEFORMAT mdy` and `SET LANGUAGE us_english` carry a bare
            // word as their value, not a column reference.
            let bare_word = self.current_word().is_some_and(|_| {
                self.tokens.get(self.pos + 1).is_none_or(|next| {
                    next.is_symbol(";")
                        || next
                            .word()
                            .is_some_and(|word| starts_statement(&word.to_uppercase()))
                })
            });
            if bare_word {
                let word = self.current_word().unwrap_or_default();
                self.pos += 1;
                ir::Expr::Literal(noelle_types::SqlValue::String(word))
            } else {
                let start = self.pos;
                let end = self.expression_end(start, false);
                if end == start {
                    return Err(EngineError::syntax_near("end of statement", line));
                }
                let value = self.parse_expression(start, end, line)?;
                self.pos = end;
                value
            }
        };
        Ok(ir::Statement::SetOption {
            name: option,
            value,
        })
    }

    fn parse_use(&mut self) -> Result<ir::Statement, EngineError> {
        self.expect_word("USE")?;
        let name = self.parse_object_name()?;
        Ok(ir::Statement::Use(name))
    }

    fn parse_create_or_general(&mut self) -> Result<ir::Statement, EngineError> {
        let start = self.pos;
        let line = self.line();
        self.expect_word("CREATE")?;
        let mut alter = false;
        if self.current_is_word("OR") && self.peek_is_word(1, "ALTER") {
            self.pos += 2;
            alter = true;
        }
        if self.current_is_word("PROC") || self.current_is_word("PROCEDURE") {
            self.pos += 1;
            let procedure = self.parse_procedure(alter, line)?;
            return Ok(if alter {
                ir::Statement::AlterProcedure(procedure)
            } else {
                ir::Statement::CreateProcedure(procedure)
            });
        }
        if self.current_is_word("FUNCTION") {
            self.pos += 1;
            return Ok(ir::Statement::CreateFunction(self.parse_function(line)?));
        }
        if self.current_is_word("TRIGGER") {
            self.pos += 1;
            let trigger = self.parse_trigger(line)?;
            return Ok(if alter {
                ir::Statement::AlterTrigger(trigger)
            } else {
                ir::Statement::CreateTrigger(trigger)
            });
        }
        if self.current_is_word("SEQUENCE") && !alter {
            self.pos += 1;
            return Ok(ir::Statement::CreateSequence(
                self.parse_create_sequence(line)?,
            ));
        }
        if alter {
            return Err(EngineError::unsupported("CREATE OR ALTER", line));
        }
        self.pos = start;
        self.parse_general()
    }

    fn parse_alter(&mut self) -> Result<ir::Statement, EngineError> {
        let line = self.line();
        let start = self.pos;
        self.expect_word("ALTER")?;
        // `ALTER DATABASE SCOPED CONFIGURATION SET …` tunes client-visible
        // diagnostics; noelle has one behaviour, so it is accepted and left
        // without effect.
        if self.current_is_word("DATABASE")
            && self.peek(1).is_some_and(|token| token.is_word("SCOPED"))
        {
            self.pos += 2; // DATABASE SCOPED
            let _ = self.eat_word("CONFIGURATION");
            let configured = if self.eat_word("SET") && self.eat_word("VERBOSE_TRUNCATION_WARNINGS")
            {
                let _ = self.eat_symbol("=");
                if self.eat_word("OFF") {
                    Some(false)
                } else if self.eat_word("ON") {
                    Some(true)
                } else {
                    None
                }
            } else {
                None
            };
            while !self.at_end() && !self.current().is_some_and(|token| token.is_symbol(";")) {
                self.pos += 1;
            }
            return Ok(configured.map_or(ir::Statement::NoOp, ir::Statement::SetTruncationWarnings));
        }
        if self.current_is_word("DATABASE") {
            self.pos += 1;
            let database = self.parse_object_name()?;
            let mut option = ir::AlterDatabaseOption::Other;
            if self.eat_word("SET") {
                if self.eat_word("ALLOW_SNAPSHOT_ISOLATION") {
                    if self.eat_word("ON") {
                        option = ir::AlterDatabaseOption::AllowSnapshotIsolation(true);
                    } else if self.eat_word("OFF") {
                        option = ir::AlterDatabaseOption::AllowSnapshotIsolation(false);
                    } else {
                        return Err(EngineError::syntax_near("ALLOW_SNAPSHOT_ISOLATION", line));
                    }
                } else if self.eat_word("READ_COMMITTED_SNAPSHOT") {
                    if self.eat_word("ON") {
                        option = ir::AlterDatabaseOption::ReadCommittedSnapshot(true);
                    } else if self.eat_word("OFF") {
                        option = ir::AlterDatabaseOption::ReadCommittedSnapshot(false);
                    } else {
                        return Err(EngineError::syntax_near("READ_COMMITTED_SNAPSHOT", line));
                    }
                }
            }
            // `WITH ROLLBACK IMMEDIATE` contains a statement keyword, so this
            // option list is skipped to the semicolon rather than to a word.
            while let Some(token) = self.current() {
                if token.is_symbol(";") || token.is_word("END") || token.is_word("ELSE") {
                    break;
                }
                self.pos += 1;
            }
            return Ok(ir::Statement::AlterDatabase { database, option });
        }
        if self.current_is_word("PROC") || self.current_is_word("PROCEDURE") {
            self.pos += 1;
            let procedure = self.parse_procedure(true, line)?;
            return Ok(ir::Statement::AlterProcedure(procedure));
        }
        if self.current_is_word("FUNCTION") {
            self.pos += 1;
            return Ok(ir::Statement::CreateFunction(self.parse_function(line)?));
        }
        if self.current_is_word("TRIGGER") {
            self.pos += 1;
            return Ok(ir::Statement::AlterTrigger(self.parse_trigger(line)?));
        }
        if self.current_is_word("SEQUENCE") {
            self.pos += 1;
            return Ok(ir::Statement::AlterSequence(
                self.parse_alter_sequence(line)?,
            ));
        }
        // `ALTER TABLE … ADD CONSTRAINT <name> DEFAULT <value> FOR <column>`
        // is not in `sqlparser`'s grammar, so it is read here.
        if self.current_is_word("TABLE")
            && let Some(statement) = self.try_parse_alter_table_default(start, line)?
        {
            return Ok(statement);
        }
        // `ALTER TABLE <t> ENABLE|DISABLE TRIGGER ALL|name`.
        if let Some(statement) = self.try_parse_alter_table_trigger(start, line)? {
            return Ok(statement);
        }
        // `ALTER TABLE <t> ALTER COLUMN <col> <type> [NULL | NOT NULL]`.
        if let Some(statement) = self.try_parse_alter_table_alter_column(start, line)? {
            return Ok(statement);
        }
        // `ALTER TABLE <t> DROP COLUMN [IF EXISTS] col1, col2, …`.
        if let Some(statement) = self.try_parse_alter_table_drop_column(start, line)? {
            return Ok(statement);
        }
        // `sqlparser` does not read `ALTER TABLE … WITH CHECK ADD CONSTRAINT`,
        // which migrations use; the trusted prefix carries no meaning here.
        if let Some(statement) = self.try_parse_alter_table_with_check(start, line)? {
            return Ok(statement);
        }
        // `sqlparser` does not accept SQL Server's trailing `WITH VALUES` on
        // `ALTER TABLE … ADD <col> … DEFAULT (…) WITH VALUES`; strip it when
        // present (`ddl::add_columns` already backfills existing rows from the
        // column's default).
        let end = self.statement_end(start);
        if end >= start + 2
            && self.tokens[end - 2].is_word("WITH")
            && self.tokens[end - 1].is_word("VALUES")
        {
            let statement =
                sqlparser_adapter::parse_statement_text(self.slice(start, end - 2), line)?;
            self.pos = end;
            return Ok(statement);
        }
        // Every other `ALTER TABLE` is ordinary SQL: the adapter lowers it, and
        // anything it does not model is reported as Msg 51000 by name.
        self.pos = start;
        self.parse_general()
    }

    /// Reads `ALTER TABLE <t> ENABLE|DISABLE TRIGGER ALL|name`.
    fn try_parse_alter_table_trigger(
        &mut self,
        start: usize,
        _line: u32,
    ) -> Result<Option<ir::Statement>, EngineError> {
        let saved = self.pos;
        self.pos = start;
        self.expect_word("ALTER")?;
        if !self.eat_word("TABLE") {
            self.pos = saved;
            return Ok(None);
        }
        let table = self.parse_object_name()?;
        let enable = if self.eat_word("ENABLE") {
            true
        } else if self.eat_word("DISABLE") {
            false
        } else {
            self.pos = saved;
            return Ok(None);
        };
        if !self.eat_word("TRIGGER") {
            self.pos = saved;
            return Ok(None);
        }
        let name = if self.eat_word("ALL") {
            None
        } else {
            Some(self.parse_object_name()?)
        };
        while self.eat_symbol(";") {}
        Ok(Some(ir::Statement::SetTrigger {
            table,
            name,
            enable,
        }))
    }

    /// Reads `ALTER TABLE <t> WITH CHECK|NOCHECK <rest>` by dropping the
    /// trusted prefix and lowering `<rest>` with the normal adapter.
    fn try_parse_alter_table_with_check(
        &mut self,
        start: usize,
        line: u32,
    ) -> Result<Option<ir::Statement>, EngineError> {
        self.pos = start;
        self.expect_word("ALTER")?;
        self.expect_word("TABLE")?;
        let table = self.parse_object_name()?;
        let after_table = self.pos;
        // `[WITH CHECK|NOCHECK] CHECK|NOCHECK CONSTRAINT`: the WITH form says
        // whether existing rows are validated; the inner word says whether the
        // constraint is enforced.
        let with_check = if self.eat_word("WITH") {
            if self.eat_word("CHECK") {
                Some(true)
            } else if self.eat_word("NOCHECK") {
                Some(false)
            } else {
                self.pos = after_table;
                None
            }
        } else {
            None
        };
        let enforced = if self.eat_word("NOCHECK") {
            Some(false)
        } else if self.eat_word("CHECK") {
            Some(true)
        } else {
            None
        };
        if let Some(enabled) = enforced
            && self.eat_word("CONSTRAINT")
        {
            let name = if self.eat_word("ALL") {
                None
            } else {
                Some(self.parse_object_name()?)
            };
            let end = self.statement_end(start);
            self.pos = end;
            return Ok(Some(ir::Statement::SetConstraints {
                table,
                name,
                enabled,
                with_check: with_check == Some(true),
            }));
        }
        // Not a constraint toggle: re-read the statement the legacy way, which
        // strips the `WITH CHECK|NOCHECK` prefix before lowering the real ALTER
        // TABLE and preserves whether existing rows should be validated.
        self.pos = after_table;
        let with_check = if self.eat_word("WITH") {
            if self.eat_word("CHECK") {
                true
            } else if self.eat_word("NOCHECK") {
                false
            } else {
                self.pos = start;
                return Ok(None);
            }
        } else if self.eat_word("NOCHECK") {
            false
        } else if self.eat_word("CHECK") {
            true
        } else {
            self.pos = start;
            return Ok(None);
        };
        let _ = self.eat_word("CHECK");
        let rest_start = self.pos;
        let end = self.statement_end(start);
        let rest = self.slice(rest_start, end);
        let text = format!("ALTER TABLE {table} {rest}");
        let mut statement = sqlparser_adapter::parse_statement_text(&text, line)?;
        if let ir::Statement::AlterTable(alter) = &mut statement {
            alter.with_check = with_check;
        }
        self.pos = end;
        Ok(Some(statement))
    }

    /// Reads `ALTER TABLE <t> ADD CONSTRAINT <n> DEFAULT <expr> FOR <column>`.
    /// Returns `None` when the statement is a different `ALTER TABLE` form.
    fn try_parse_alter_table_default(
        &mut self,
        start: usize,
        line: u32,
    ) -> Result<Option<ir::Statement>, EngineError> {
        // Speculatively read the shape and rewind when it does not match.
        self.pos = start;
        self.expect_word("ALTER")?;
        self.expect_word("TABLE")?;
        let table = self.parse_object_name()?;
        if !self.eat_word("ADD") || !self.eat_word("CONSTRAINT") {
            self.pos = start;
            return Ok(None);
        }
        let Some(name) = self.current_word() else {
            self.pos = start;
            return Ok(None);
        };
        let name = name.to_owned();
        self.pos += 1;
        if !self.eat_word("DEFAULT") {
            self.pos = start;
            return Ok(None);
        }
        let value_start = self.pos;
        let Some(for_index) = self.find_word_at_depth("FOR", value_start) else {
            self.pos = start;
            return Ok(None);
        };
        let value = self.parse_expression(value_start, for_index, line)?;
        self.pos = for_index + 1;
        let column = self.parse_object_name()?;
        Ok(Some(ir::Statement::AlterTable(ir::AlterTable {
            table,
            columns: Vec::new(),
            alter_columns: Vec::new(),
            constraints: Vec::new(),
            defaults: vec![ir::DefaultConstraint {
                name,
                column,
                value,
            }],
            drops: Vec::new(),
            with_check: true,
        })))
    }

    /// Reads `ALTER TABLE <t> ALTER COLUMN <col> <type> [NULL | NOT NULL]`.
    fn try_parse_alter_table_alter_column(
        &mut self,
        start: usize,
        line: u32,
    ) -> Result<Option<ir::Statement>, EngineError> {
        let saved = self.pos;
        self.pos = start;
        self.expect_word("ALTER")?;
        if !self.eat_word("TABLE") {
            self.pos = saved;
            return Ok(None);
        }
        let table = self.parse_object_name()?;
        if !self.eat_word("ALTER") || !self.eat_word("COLUMN") {
            self.pos = saved;
            return Ok(None);
        }
        let column = self.parse_object_name()?;
        let end = self.statement_end(start);
        // Strip optional trailing `NOT NULL` / `NULL` (and `COLLATE <name>` if present).
        let mut type_end = end;
        let nullable = if type_end >= self.pos + 2
            && self.tokens[type_end - 2].is_word("NOT")
            && self.tokens[type_end - 1].is_word("NULL")
        {
            type_end -= 2;
            Some(false)
        } else if type_end > self.pos && self.tokens[type_end - 1].is_word("NULL") {
            type_end -= 1;
            Some(true)
        } else {
            None
        };
        if type_end >= self.pos + 2 && self.tokens[type_end - 2].is_word("COLLATE") {
            type_end -= 2;
        }
        let data_type =
            sqlparser_adapter::parse_data_type_text(self.slice(self.pos, type_end), line)?;
        self.pos = end;
        Ok(Some(ir::Statement::AlterTable(ir::AlterTable {
            table,
            columns: Vec::new(),
            alter_columns: vec![ir::AlterColumn {
                name: column,
                data_type,
                nullable,
            }],
            constraints: Vec::new(),
            defaults: Vec::new(),
            drops: Vec::new(),
            with_check: true,
        })))
    }

    /// Reads `ALTER TABLE <t> DROP COLUMN [IF EXISTS] col1 [, col2, …]`.
    fn try_parse_alter_table_drop_column(
        &mut self,
        start: usize,
        _line: u32,
    ) -> Result<Option<ir::Statement>, EngineError> {
        let saved = self.pos;
        self.pos = start;
        self.expect_word("ALTER")?;
        if !self.eat_word("TABLE") {
            self.pos = saved;
            return Ok(None);
        }
        let table = self.parse_object_name()?;
        if !self.eat_word("DROP") || !self.eat_word("COLUMN") {
            self.pos = saved;
            return Ok(None);
        }
        let if_exists = self.eat_word("IF") && self.eat_word("EXISTS");
        let end = self.statement_end(start);
        let mut drops = Vec::new();
        while self.pos < end {
            let name = self.parse_object_name()?;
            drops.push(ir::AlterTableDrop::Column { name, if_exists });
            if !self.eat_symbol(",") {
                break;
            }
        }
        if drops.is_empty() || self.pos < end {
            self.pos = saved;
            return Ok(None);
        }
        self.pos = end;
        Ok(Some(ir::Statement::AlterTable(ir::AlterTable {
            table,
            columns: Vec::new(),
            alter_columns: Vec::new(),
            constraints: Vec::new(),
            defaults: Vec::new(),
            drops,
            with_check: true,
        })))
    }

    fn parse_procedure(&mut self, _alter: bool, line: u32) -> Result<ir::Procedure, EngineError> {
        let qualified = self.parse_object_name()?;
        let (schema, name) = match qualified.rsplit_once('.') {
            Some((schema, name)) => (Some(schema.to_owned()), name.to_owned()),
            None => (None, qualified),
        };

        let body_start = self
            .procedure_body_as(self.pos)
            .ok_or_else(|| EngineError::syntax("CREATE PROCEDURE is missing AS", line))?;
        // `WITH ENCRYPTION`, `WITH RECOMPILE` and `EXECUTE AS …` sit between the
        // parameter list and `AS`; they have no meaning for the simulator.
        let parameters_end = self.procedure_options_start(self.pos, body_start);
        let parameters = self.parse_parameters(self.pos, parameters_end)?;
        self.pos = body_start + 1;

        let mut body = if self.current_is_word("BEGIN") {
            self.pos += 1;
            let body = self.parse_statements_until(&["END"])?;
            self.expect_word("END")?;
            while self.eat_symbol(";") {}
            body
        } else {
            self.parse_statements_until(&[])?
        };
        if !self.at_end() {
            body.extend(self.parse_statements_until(&[])?);
        }
        if body.is_empty() {
            return Err(EngineError::syntax(
                "CREATE PROCEDURE requires a body",
                line,
            ));
        }
        Ok(ir::Procedure {
            schema,
            name,
            parameters,
            body,
        })
    }

    /// Parses `CREATE FUNCTION schema.name (@p type, …) RETURNS type AS body`.
    ///
    /// Scalar functions keep the same body shape as procedures; the
    /// interpreter is a later slice, so the body is stored as IR.
    fn parse_function(&mut self, line: u32) -> Result<ir::Function, EngineError> {
        let qualified = self.parse_object_name()?;
        let (schema, name) = match qualified.rsplit_once('.') {
            Some((schema, name)) => (Some(schema.to_owned()), name.to_owned()),
            None => (None, qualified),
        };

        let returns_at = self
            .find_word_at_depth("RETURNS", self.pos)
            .ok_or_else(|| EngineError::syntax("CREATE FUNCTION is missing RETURNS", line))?;
        let mut parameter_start = self.pos;
        let mut parameter_end = returns_at;
        if self
            .tokens
            .get(parameter_start)
            .is_some_and(|token| token.is_symbol("("))
        {
            parameter_start += 1;
        }
        if parameter_end > parameter_start && self.tokens[parameter_end - 1].is_symbol(")") {
            parameter_end -= 1;
        }
        let parameters = self.parse_parameters(parameter_start, parameter_end)?;
        let as_at = self
            .find_word_at_depth("AS", returns_at + 1)
            .ok_or_else(|| EngineError::syntax("CREATE FUNCTION is missing AS", line))?;
        if as_at == returns_at + 1 {
            return Err(EngineError::syntax(
                "CREATE FUNCTION is missing its return type",
                line,
            ));
        }
        let returns = sqlparser_adapter::parse_data_type_text(
            self.slice(returns_at + 1, as_at),
            self.tokens[returns_at].line,
        )?;
        self.pos = as_at + 1;

        let body = if self.current_is_word("BEGIN") {
            self.pos += 1;
            let body = self.parse_statements_until(&["END"])?;
            self.expect_word("END")?;
            body
        } else {
            self.parse_statements_until(&[])?
        };
        if !self.at_end() {
            return Err(EngineError::syntax(
                "CREATE FUNCTION must be the only statement in a batch",
                line,
            ));
        }
        if body.is_empty() {
            return Err(EngineError::syntax("CREATE FUNCTION requires a body", line));
        }
        Ok(ir::Function {
            schema,
            name,
            parameters,
            returns,
            body,
        })
    }

    /// Parses `CREATE TRIGGER <name> ON <table> [WITH …]
    /// {AFTER|FOR|INSTEAD OF} {INSERT|UPDATE|DELETE}[, …] AS <body>`.
    ///
    /// The body keeps the same statement shape as a procedure body: a
    /// `BEGIN … END` block or a single statement, ending at the batch boundary.
    fn parse_trigger(&mut self, line: u32) -> Result<ir::Trigger, EngineError> {
        let qualified = self.parse_object_name()?;
        let (schema, name) = match qualified.rsplit_once('.') {
            Some((schema, name)) => (Some(schema.to_owned()), name.to_owned()),
            None => (None, qualified),
        };

        if !self.eat_word("ON") {
            return Err(EngineError::syntax("CREATE TRIGGER is missing ON", line));
        }
        let table = self.parse_object_name()?;

        // `WITH ENCRYPTION`, `WITH EXECUTE AS …` and similar options are
        // accepted and discarded, as procedures accept them.
        if self.eat_word("WITH") {
            let mut depth = 0_i32;
            while !self.at_end() {
                if depth == 0
                    && (self.current_is_word("AFTER")
                        || self.current_is_word("FOR")
                        || self.current_is_word("INSTEAD")
                        || self.current_is_word("AS"))
                {
                    break;
                }
                if self.current().is_some_and(|token| token.is_symbol("(")) {
                    depth += 1;
                } else if self.current().is_some_and(|token| token.is_symbol(")")) {
                    depth = (depth - 1).max(0);
                }
                self.pos += 1;
            }
        }

        let timing = if self.eat_word("AFTER") || self.eat_word("FOR") {
            ir::TriggerTiming::After
        } else if self.eat_word("INSTEAD") {
            self.expect_word("OF")?;
            ir::TriggerTiming::InsteadOf
        } else {
            return Err(EngineError::syntax(
                "CREATE TRIGGER is missing AFTER, FOR or INSTEAD OF",
                line,
            ));
        };

        let mut insert = false;
        let mut update = false;
        let mut delete = false;
        let mut any_event = false;
        loop {
            if self.eat_word("INSERT") {
                insert = true;
                any_event = true;
                continue;
            }
            if self.eat_word("UPDATE") {
                update = true;
                any_event = true;
                continue;
            }
            if self.eat_word("DELETE") {
                delete = true;
                any_event = true;
                continue;
            }
            if self.eat_word("NOT") {
                // `NOT FOR REPLICATION` does not change noelle's firing.
                self.expect_word("FOR")?;
                self.expect_word("REPLICATION")?;
                continue;
            }
            // A comma separates events; anything else ends the list.
            if self.eat_symbol(",") {
                continue;
            }
            break;
        }
        if !any_event {
            return Err(EngineError::syntax(
                "CREATE TRIGGER is missing INSERT, UPDATE or DELETE",
                line,
            ));
        }
        if !self.eat_word("AS") {
            return Err(EngineError::syntax("CREATE TRIGGER is missing AS", line));
        }

        let body = if self.current_is_word("BEGIN") {
            self.pos += 1;
            let body = self.parse_statements_until(&["END"])?;
            self.expect_word("END")?;
            body
        } else {
            self.parse_statements_until(&[])?
        };
        if !self.at_end() {
            return Err(EngineError::syntax(
                "CREATE TRIGGER must be the only statement in a batch",
                line,
            ));
        }
        if body.is_empty() {
            return Err(EngineError::syntax("CREATE TRIGGER requires a body", line));
        }
        Ok(ir::Trigger {
            schema,
            name,
            table,
            timing,
            insert,
            update,
            delete,
            body,
        })
    }

    /// Parses `CREATE SEQUENCE [schema.]name [AS <int_type>] [START WITH n]
    /// [INCREMENT BY n] [MINVALUE n | NO MINVALUE] [MAXVALUE n | NO MAXVALUE]
    /// [CYCLE | NO CYCLE] [CACHE [n] | NO CACHE]`.
    fn parse_create_sequence(&mut self, line: u32) -> Result<ir::CreateSequence, EngineError> {
        let name = self.parse_object_name()?;
        let mut data_type = None;
        let mut start_with = None;
        let mut increment_by = None;
        let mut min_value = None;
        let mut max_value = None;
        let mut cycle = None;
        let mut cache = None;

        while !self.at_end() {
            if self.current().is_some_and(|token| token.is_symbol(";")) {
                break;
            }
            if self.eat_word("AS") {
                let type_start = self.pos;
                if self.at_end() {
                    return Err(EngineError::syntax(
                        "CREATE SEQUENCE AS requires a data type",
                        line,
                    ));
                }
                self.pos += 1;
                // Handle optional type precision e.g. `DECIMAL(10, 0)`.
                if self.current().is_some_and(|token| token.is_symbol("(")) {
                    let mut depth = 0_i32;
                    while let Some(token) = self.current() {
                        if token.is_symbol("(") {
                            depth += 1;
                        } else if token.is_symbol(")") {
                            depth -= 1;
                            self.pos += 1;
                            if depth == 0 {
                                break;
                            }
                            continue;
                        }
                        self.pos += 1;
                    }
                }
                data_type = Some(sqlparser_adapter::parse_data_type_text(
                    self.slice(type_start, self.pos),
                    line,
                )?);
            } else if self.eat_word("START") {
                let _ = self.eat_word("WITH");
                start_with = Some(self.parse_signed_i128(line)?);
            } else if self.eat_word("INCREMENT") {
                let _ = self.eat_word("BY");
                increment_by = Some(self.parse_signed_i128(line)?);
            } else if self.eat_word("MINVALUE") {
                min_value = Some(Some(self.parse_signed_i128(line)?));
            } else if self.eat_word("MAXVALUE") {
                max_value = Some(Some(self.parse_signed_i128(line)?));
            } else if self.eat_word("CYCLE") {
                cycle = Some(true);
            } else if self.eat_word("CACHE") {
                cache = Some(true);
                if self.current_is_signed_integer() {
                    let _ = self.parse_signed_i128(line)?;
                }
            } else if self.eat_word("NO") {
                if self.eat_word("MINVALUE") {
                    min_value = Some(None);
                } else if self.eat_word("MAXVALUE") {
                    max_value = Some(None);
                } else if self.eat_word("CYCLE") {
                    cycle = Some(false);
                } else if self.eat_word("CACHE") {
                    cache = Some(false);
                } else {
                    return Err(EngineError::syntax(
                        "Invalid NO option in CREATE SEQUENCE",
                        self.line(),
                    ));
                }
            } else {
                break;
            }
        }

        Ok(ir::CreateSequence {
            name,
            data_type,
            start_with,
            increment_by,
            min_value,
            max_value,
            cycle,
            cache,
        })
    }

    /// Parses `ALTER SEQUENCE [schema.]name [RESTART [WITH n]] [INCREMENT BY n]
    /// [MINVALUE n | NO MINVALUE] [MAXVALUE n | NO MAXVALUE] [CYCLE | NO CYCLE]
    /// [CACHE [n] | NO CACHE]`.
    fn parse_alter_sequence(&mut self, line: u32) -> Result<ir::AlterSequence, EngineError> {
        let name = self.parse_object_name()?;
        let mut restart = None;
        let mut increment_by = None;
        let mut min_value = None;
        let mut max_value = None;
        let mut cycle = None;
        let mut cache = None;

        while !self.at_end() {
            if self.current().is_some_and(|token| token.is_symbol(";")) {
                break;
            }
            if self.eat_word("RESTART") {
                if self.eat_word("WITH") {
                    restart = Some(Some(self.parse_signed_i128(line)?));
                } else {
                    restart = Some(None);
                }
            } else if self.eat_word("INCREMENT") {
                let _ = self.eat_word("BY");
                increment_by = Some(self.parse_signed_i128(line)?);
            } else if self.eat_word("MINVALUE") {
                min_value = Some(Some(self.parse_signed_i128(line)?));
            } else if self.eat_word("MAXVALUE") {
                max_value = Some(Some(self.parse_signed_i128(line)?));
            } else if self.eat_word("CYCLE") {
                cycle = Some(true);
            } else if self.eat_word("CACHE") {
                cache = Some(true);
                if self.current_is_signed_integer() {
                    let _ = self.parse_signed_i128(line)?;
                }
            } else if self.eat_word("NO") {
                if self.eat_word("MINVALUE") {
                    min_value = Some(None);
                } else if self.eat_word("MAXVALUE") {
                    max_value = Some(None);
                } else if self.eat_word("CYCLE") {
                    cycle = Some(false);
                } else if self.eat_word("CACHE") {
                    cache = Some(false);
                } else {
                    return Err(EngineError::syntax(
                        "Invalid NO option in ALTER SEQUENCE",
                        self.line(),
                    ));
                }
            } else {
                break;
            }
        }

        Ok(ir::AlterSequence {
            name,
            restart,
            increment_by,
            min_value,
            max_value,
            cycle,
            cache,
        })
    }

    fn current_is_signed_integer(&self) -> bool {
        let mut idx = self.pos;
        if self
            .tokens
            .get(idx)
            .is_some_and(|token| token.is_symbol("-") || token.is_symbol("+"))
        {
            idx += 1;
        }
        self.tokens.get(idx).is_some_and(|token| {
            let text = &self.source[token.start..token.end];
            !text.is_empty() && text.chars().all(|c| c.is_ascii_digit())
        })
    }

    fn parse_signed_i128(&mut self, line: u32) -> Result<i128, EngineError> {
        let negative = if self.eat_symbol("-") {
            true
        } else {
            let _ = self.eat_symbol("+");
            false
        };
        let Some(token) = self.current() else {
            return Err(EngineError::syntax("Expected integer literal", line));
        };
        let text = self.source[token.start..token.end].to_owned();
        self.pos += 1;
        let signed = if negative { format!("-{text}") } else { text };
        signed
            .parse::<i128>()
            .map_err(|_| EngineError::syntax(format!("Invalid integer literal '{signed}'"), line))
    }

    fn parse_parameters(
        &self,
        start: usize,
        end: usize,
    ) -> Result<Vec<ir::Parameter>, EngineError> {
        let mut params = Parser {
            tokens: &self.tokens[start..end],
            source: self.source,
            pos: 0,
        };
        let mut parameters = Vec::new();
        while !params.at_end() {
            if params.eat_symbol(",") {
                continue;
            }
            if params.current_is_word("WITH") {
                break;
            }
            let line = params.line();
            let name = params.take_variable()?;
            let type_start = params.pos;
            let type_end = params.parameter_type_end(type_start);
            if type_end == type_start {
                return Err(EngineError::syntax_near(&params.token_text(), line));
            }
            // `@x <table type> READONLY` names a table-valued parameter. The
            // type's column list lives in `sys.table_types`, which the export
            // does not carry; the caller supplies the table, so the parameter
            // itself needs no column metadata.
            let table = params
                .tokens
                .get(type_end)
                .is_some_and(|token| token.is_word("READONLY"));
            let data_type = if table {
                params.pos = type_end;
                params.eat_word("READONLY");
                SqlType::Int
            } else {
                let data_type = sqlparser_adapter::parse_data_type_text(
                    params.slice(type_start, type_end),
                    line,
                )?;
                params.pos = type_end;
                data_type
            };
            let default = if params.eat_symbol("=") {
                let start = params.pos;
                let end = params.argument_end(start);
                if end == start {
                    return Err(EngineError::syntax_near("end of expression", line));
                }
                let value = params.parse_expression(start, end, line)?;
                params.pos = end;
                Some(value)
            } else {
                None
            };
            let output = params.eat_word("OUTPUT") || params.eat_word("OUT");
            parameters.push(ir::Parameter {
                name,
                data_type,
                output,
                default,
                table,
            });
            if params.at_end() {
                break;
            }
            if !params.eat_symbol(",") {
                return Err(EngineError::syntax_near(&params.token_text(), line));
            }
        }
        if params.current_is_word("WITH") {
            return Err(EngineError::unsupported(
                "procedure WITH option",
                params.line(),
            ));
        }
        Ok(parameters)
    }

    fn parse_general(&mut self) -> Result<ir::Statement, EngineError> {
        let start = self.pos;
        let line = self.line();
        let raw_end = self.statement_end(start);
        let end = self.trim_option_clause(start, raw_end)?;
        if end == start {
            return Err(EngineError::syntax_near(&self.token_text(), line));
        }
        // `WITH cte AS (…) DELETE|UPDATE|MERGE …`: sqlparser cannot parse a
        // data-modifying CTE, so the CTE list and the statement are lowered
        // apart.
        if self.tokens[start].is_word("WITH")
            && let Some(body) = self.cte_list_end(start)
            && self.tokens.get(body).is_some_and(|token| {
                token.is_word("DELETE") || token.is_word("UPDATE") || token.is_word("MERGE")
            })
        {
            let cte_text = format!("{} SELECT 1", self.slice(start, body));
            let cte_statement = sqlparser_adapter::parse_statement_text(&cte_text, line)?;
            let ir::Statement::Select(cte_query) = cte_statement else {
                return Err(EngineError::unsupported("WITH … statement", line));
            };
            if self.tokens[body].is_word("MERGE") {
                let statement = self.parse_merge(body, end, cte_query.with, line)?;
                self.pos = raw_end;
                return Ok(statement);
            }
            if self.tokens[body].is_word("DELETE") {
                let delete = match self.parse_delete_from(body, end, line) {
                    Some(result) => result?,
                    None => sqlparser_adapter::parse_statement_text(self.slice(body, end), line)?,
                };
                let ir::Statement::Delete(mut delete) = delete else {
                    return Err(EngineError::unsupported("WITH … DELETE", line));
                };
                delete.with = cte_query.with;
                self.pos = raw_end;
                return Ok(ir::Statement::Delete(delete));
            }
            let statement = sqlparser_adapter::parse_statement_text(self.slice(body, end), line)?;
            let ir::Statement::Update(mut update) = statement else {
                return Err(EngineError::unsupported("WITH … UPDATE", line));
            };
            update.with = cte_query.with;
            self.pos = raw_end;
            return Ok(ir::Statement::Update(update));
        }
        if self.tokens[start].is_word("MERGE") {
            let statement = self.parse_merge(start, end, Vec::new(), line)?;
            self.pos = raw_end;
            return Ok(statement);
        }
        // `DELETE [alias] FROM <target> FROM <sources>`: sqlparser does not
        // know the second FROM, so the sources are parsed as a SELECT.
        if let Some(result) = self.parse_delete_from(start, end, line) {
            self.pos = raw_end;
            return result;
        }
        // `DELETE TOP (n) FROM …` and `UPDATE TOP (n) …`: sqlparser only
        // understands `TOP` in a SELECT, so the clause is split off here.
        let first_word = self.tokens[start]
            .word()
            .map(str::to_uppercase)
            .unwrap_or_default();
        if matches!(first_word.as_str(), "DELETE" | "UPDATE")
            && self
                .tokens
                .get(start + 1)
                .is_some_and(|token| token.is_word("TOP"))
        {
            let (limit, rest) = self.split_top(start + 1, end, line)?;
            let text = if first_word == "DELETE" {
                self.delete_text(rest, end)
            } else {
                format!("{first_word} {}", self.slice(rest, end))
            };
            let statement = sqlparser_adapter::parse_statement_text(&text, line)?;
            self.pos = raw_end;
            return match statement {
                ir::Statement::Delete(mut delete) => {
                    delete.limit = Some(limit);
                    Ok(ir::Statement::Delete(delete))
                }
                ir::Statement::Update(mut update) => {
                    update.limit = Some(limit);
                    Ok(ir::Statement::Update(update))
                }
                _ => Err(EngineError::unsupported(
                    format!("TOP on a statement that is not {first_word}"),
                    line,
                )),
            };
        }
        // `INSERT … EXEC <procedure>`: sqlparser cannot read an EXEC in a query
        // body, so the prefix and the call are parsed here.
        if self.tokens[start].is_word("INSERT")
            && let Some(exec_index) = self.top_level_word(start, end, &["EXEC", "EXECUTE"])
            && exec_index > start + 1
        {
            return self.parse_insert_exec(start, exec_index, raw_end, line);
        }
        // `OFFSET @n ROWS FETCH NEXT @m ROWS ONLY`: sqlparser wants a literal
        // there, so the suffix is read here and attached to the parsed query.
        if let Some((pagination_start, offset, fetch)) = self.read_pagination(start, end)? {
            let text = self.query_text(start, pagination_start);
            let statement = sqlparser_adapter::parse_statement_text(&text, line)?;
            let statement = match statement {
                ir::Statement::Select(mut query) => {
                    query.offset = Some(offset);
                    query.fetch = fetch;
                    ir::Statement::Select(query)
                }
                ir::Statement::Insert(mut insert) => {
                    let ir::InsertSource::Query(query) = &mut insert.source else {
                        return Err(EngineError::unsupported(
                            "OFFSET on a statement that is not a query",
                            line,
                        ));
                    };
                    query.offset = Some(offset);
                    query.fetch = fetch;
                    ir::Statement::Insert(insert)
                }
                _ => {
                    return Err(EngineError::unsupported(
                        "OFFSET on a statement that is not a query",
                        line,
                    ));
                }
            };
            self.pos = raw_end;
            return Ok(statement);
        }
        let text = if self.tokens[start].is_word("DELETE") {
            self.delete_text(start + 1, end)
        } else {
            self.query_text(start, end)
        };
        let statement = sqlparser_adapter::parse_statement_text(&text, line)?;
        self.pos = raw_end;
        Ok(statement)
    }

    /// The index just past a cursor's `FOR UPDATE|SHARE|READ …` clause: the
    /// clause ends at the next statement keyword.
    fn cursor_clause_end(&self, clause: usize) -> usize {
        // Skip `FOR UPDATE`/`FOR SHARE`/`FOR READ` themselves.
        let mut index = clause + 2;
        while index < self.tokens.len() {
            let token = &self.tokens[index];
            if token.is_symbol(";") {
                break;
            }
            if token
                .word()
                .is_some_and(|word| starts_statement(&word.to_uppercase()))
            {
                break;
            }
            index += 1;
        }
        index
    }

    /// Where a cursor's query ends: a top-level `FOR UPDATE`, `FOR SHARE` or
    /// `FOR READ ONLY` suffix is the cursor clause, not part of the query.
    fn cursor_query_end(&self, start: usize, end: usize) -> usize {
        let mut depth = 0_i32;
        for (index, token) in self.tokens.iter().enumerate().take(end).skip(start) {
            if token.is_symbol("(") {
                depth += 1;
            } else if token.is_symbol(")") {
                depth = (depth - 1).max(0);
            } else if depth == 0
                && token.is_word("FOR")
                && self.tokens.get(index + 1).is_some_and(|next| {
                    next.is_word("UPDATE") || next.is_word("SHARE") || next.is_word("READ")
                })
            {
                return index;
            }
        }
        end
    }

    /// `DELETE [TOP (n)] FROM <target> FROM <sources> [WHERE …]` and
    /// `DELETE <alias> FROM <target> <alias> [JOIN …] [WHERE …]`.
    ///
    /// Returns `None` for an ordinary `DELETE FROM <table>`, which sqlparser
    /// reads unchanged.
    fn parse_delete_from(
        &self,
        start: usize,
        end: usize,
        line: u32,
    ) -> Option<Result<ir::Statement, EngineError>> {
        if !self.tokens.get(start)?.is_word("DELETE") {
            return None;
        }
        let mut index = start + 1;
        let mut limit = None;
        if self.tokens.get(index)?.is_word("TOP") {
            match self.split_top(index, end, line) {
                Ok((expr, rest)) => {
                    limit = Some(expr);
                    index = rest;
                }
                Err(error) => return Some(Err(error)),
            }
        }
        let (target, sources_from) = if self.tokens.get(index)?.is_word("FROM") {
            let name_start = index + 1;
            let name_end = self.object_reference_end(name_start)?;
            if !self.tokens.get(name_end)?.is_word("FROM") {
                return None;
            }
            (self.slice(name_start, name_end).to_owned(), name_end)
        } else {
            let alias = self.tokens.get(index)?.word()?.to_owned();
            let from_index = index + 1;
            if !self.tokens.get(from_index)?.is_word("FROM") {
                return None;
            }
            (alias, from_index)
        };

        let mut text = format!("SELECT * {}", self.slice(sources_from, end));
        let mut parsed = match self.parse_sources(&text, line) {
            Ok(parsed) => parsed,
            Err(error) => return Some(Err(error)),
        };
        let (table, qualifier) = match self.delete_target(&parsed.0, &target, true) {
            Some(found) => found,
            None => {
                // The target is implicit in `DELETE FROM t FROM <sources>`.
                text = format!(
                    "SELECT * FROM {target}, {}",
                    self.slice(sources_from + 1, end)
                );
                parsed = match self.parse_sources(&text, line) {
                    Ok(parsed) => parsed,
                    Err(error) => return Some(Err(error)),
                };
                match self.delete_target(&parsed.0, &target, false) {
                    Some(found) => found,
                    None => {
                        return Some(Err(EngineError::unsupported(
                            format!("DELETE … FROM without the target '{target}' in the sources"),
                            line,
                        )));
                    }
                }
            }
        };
        let (from, selection) = parsed;
        Some(Ok(ir::Statement::Delete(ir::Delete {
            table,
            selection,
            output: Vec::new(),
            limit,
            from,
            qualifier: Some(qualifier),
            with: Vec::new(),
        })))
    }

    /// Parses T-SQL `MERGE [TOP (n)] [INTO] <target> [[AS] t] USING <source> [[AS] s]
    /// ON <condition> WHEN ... [OUTPUT ... [INTO ...]]`.
    fn parse_merge(
        &self,
        start: usize,
        end: usize,
        with: Vec<ir::Cte>,
        line: u32,
    ) -> Result<ir::Statement, EngineError> {
        let mut idx = start + 1; // past MERGE
        let limit = if idx < end && self.tokens[idx].is_word("TOP") {
            let (expr, next) = self.split_top(idx, end, line)?;
            idx = next;
            if idx < end && self.tokens[idx].is_word("PERCENT") {
                return Err(EngineError::unsupported("MERGE TOP … PERCENT", line));
            }
            Some(expr)
        } else {
            None
        };
        if idx < end && self.tokens[idx].is_word("INTO") {
            idx += 1;
        }
        let (target, next_idx) = self.parse_merge_table_ref(idx, end, line)?;
        idx = next_idx;
        // Skip an inline `WITH (...)` table hint if `hints.rs` left one.
        if idx < end
            && self.tokens[idx].is_word("WITH")
            && self
                .tokens
                .get(idx + 1)
                .is_some_and(|token| token.is_symbol("("))
            && let Some(close) = self.matching_paren(idx + 1).filter(|&c| c < end)
        {
            idx = close + 1;
        }
        let target_alias = if idx < end && self.tokens[idx].is_word("AS") {
            idx += 1;
            let alias = self
                .tokens
                .get(idx)
                .and_then(Token::word)
                .ok_or_else(|| EngineError::syntax_near("AS", line))?
                .to_owned();
            idx += 1;
            Some(alias)
        } else if idx < end
            && !self.tokens[idx].is_word("USING")
            && let Some(word) = self.tokens[idx].word()
        {
            idx += 1;
            Some(word.to_owned())
        } else {
            None
        };
        if idx >= end || !self.tokens[idx].is_word("USING") {
            return Err(EngineError::syntax_near("MERGE", line));
        }
        idx += 1; // past USING
        let on_pos = self
            .top_level_word(idx, end, &["ON"])
            .ok_or_else(|| EngineError::syntax_near("USING", line))?;
        let source_text = self.slice(idx, on_pos).trim();
        if source_text.is_empty() {
            return Err(EngineError::syntax_near("USING", line));
        }
        let (mut sources, _) = self.parse_sources(&format!("SELECT * FROM {source_text}"), line)?;
        if sources.len() != 1 {
            return Err(EngineError::syntax_near("USING", line));
        }
        let source = sources.remove(0);
        idx = on_pos + 1; // past ON

        let first_when = self
            .top_level_word(idx, end, &["WHEN"])
            .ok_or_else(|| EngineError::syntax_near("ON", line))?;
        let on_text = self.slice(idx, first_when).trim();
        let on = sqlparser_adapter::parse_expression_text(on_text, line)?;
        idx = first_when;

        let clauses_end = self.top_level_word(idx, end, &["OUTPUT"]).unwrap_or(end);
        let mut clauses = Vec::new();
        while idx < clauses_end {
            if !self.tokens[idx].is_word("WHEN") {
                return Err(EngineError::syntax_near("WHEN", line));
            }
            idx += 1;
            let kind = if idx < clauses_end && self.tokens[idx].is_word("MATCHED") {
                idx += 1;
                ir::MergeClauseKind::Matched
            } else if idx + 1 < clauses_end
                && self.tokens[idx].is_word("NOT")
                && self.tokens[idx + 1].is_word("MATCHED")
            {
                idx += 2;
                if idx + 1 < clauses_end
                    && self.tokens[idx].is_word("BY")
                    && self.tokens[idx + 1].is_word("SOURCE")
                {
                    idx += 2;
                    ir::MergeClauseKind::NotMatchedBySource
                } else if idx + 1 < clauses_end
                    && self.tokens[idx].is_word("BY")
                    && self.tokens[idx + 1].is_word("TARGET")
                {
                    idx += 2;
                    ir::MergeClauseKind::NotMatchedByTarget
                } else {
                    ir::MergeClauseKind::NotMatchedByTarget
                }
            } else {
                return Err(EngineError::syntax_near("WHEN", line));
            };

            let then_pos = self
                .top_level_word(idx, clauses_end, &["THEN"])
                .ok_or_else(|| EngineError::syntax_near("WHEN", line))?;
            let predicate = if idx < then_pos {
                if !self.tokens[idx].is_word("AND") {
                    return Err(EngineError::syntax_near("WHEN", line));
                }
                let pred_text = self.slice(idx + 1, then_pos).trim();
                Some(sqlparser_adapter::parse_expression_text(pred_text, line)?)
            } else {
                None
            };
            idx = then_pos + 1; // past THEN

            let action_end = self
                .top_level_word(idx, clauses_end, &["WHEN"])
                .unwrap_or(clauses_end);
            let action = self.parse_merge_action(idx, action_end, kind, line)?;
            clauses.push(ir::MergeClause {
                kind,
                predicate,
                action,
            });
            idx = action_end;
        }

        let parsed_output = if clauses_end < end {
            self.parse_merge_output(clauses_end + 1, end, line)?
        } else {
            ParsedMergeOutput::default()
        };

        Ok(ir::Statement::Merge(Box::new(ir::Merge {
            with,
            limit,
            target,
            target_alias,
            source,
            on,
            clauses,
            output: parsed_output.items,
            output_into: parsed_output.into,
            output_into_columns: parsed_output.into_columns,
        })))
    }

    /// Parses a target table reference (base table, `#temp`, or `@table_var`).
    fn parse_merge_table_ref(
        &self,
        start: usize,
        end: usize,
        line: u32,
    ) -> Result<(String, usize), EngineError> {
        if start >= end {
            return Err(EngineError::syntax_near("MERGE", line));
        }
        if let TokenKind::Variable(name) = &self.tokens[start].kind {
            return Ok((format!("@{name}"), start + 1));
        }
        let ref_end = self
            .object_reference_end(start)
            .ok_or_else(|| EngineError::syntax_near("MERGE", line))?;
        let text = self.slice(start, ref_end).trim().to_owned();
        Ok((text, ref_end))
    }

    fn parse_merge_action(
        &self,
        start: usize,
        end: usize,
        kind: ir::MergeClauseKind,
        line: u32,
    ) -> Result<ir::MergeAction, EngineError> {
        if start >= end {
            return Err(EngineError::syntax_near("THEN", line));
        }
        if self.tokens[start].is_word("DELETE") {
            if kind == ir::MergeClauseKind::NotMatchedByTarget {
                return Err(EngineError::syntax_near("DELETE", line));
            }
            return Ok(ir::MergeAction::Delete);
        }
        if self.tokens[start].is_word("UPDATE") {
            if kind == ir::MergeClauseKind::NotMatchedByTarget {
                return Err(EngineError::syntax_near("UPDATE", line));
            }
            if start + 1 >= end || !self.tokens[start + 1].is_word("SET") {
                return Err(EngineError::syntax_near("UPDATE", line));
            }
            let assignments = self.parse_merge_assignments(start + 2, end, line)?;
            return Ok(ir::MergeAction::Update(assignments));
        }
        if self.tokens[start].is_word("INSERT") {
            if kind != ir::MergeClauseKind::NotMatchedByTarget {
                return Err(EngineError::syntax_near("INSERT", line));
            }
            return self.parse_merge_insert(start + 1, end, line);
        }
        Err(EngineError::syntax_near("THEN", line))
    }

    fn parse_merge_assignments(
        &self,
        start: usize,
        end: usize,
        line: u32,
    ) -> Result<Vec<ir::Assignment>, EngineError> {
        let mut assignments = Vec::new();
        let segments = self.split_top_level_commas(start, end);
        if segments.is_empty() {
            return Err(EngineError::syntax_near("SET", line));
        }
        for (seg_start, seg_end) in segments {
            let mut depth = 0_i32;
            let mut eq_idx = None;
            let mut compound_op = None;
            for (i, token) in self.tokens.iter().enumerate().take(seg_end).skip(seg_start) {
                if token.is_symbol("(") {
                    depth += 1;
                } else if token.is_symbol(")") {
                    depth = (depth - 1).max(0);
                } else if depth == 0 {
                    if token.is_symbol("=") {
                        eq_idx = Some(i);
                        break;
                    }
                    let op = if token.is_symbol("+=") {
                        Some(ir::BinaryOp::Add)
                    } else if token.is_symbol("-=") {
                        Some(ir::BinaryOp::Subtract)
                    } else if token.is_symbol("*=") {
                        Some(ir::BinaryOp::Multiply)
                    } else if token.is_symbol("/=") {
                        Some(ir::BinaryOp::Divide)
                    } else {
                        None
                    };
                    if let Some(op) = op {
                        eq_idx = Some(i);
                        compound_op = Some(op);
                        break;
                    }
                }
            }
            let eq = eq_idx.ok_or_else(|| EngineError::syntax_near("SET", line))?;
            let lhs_text = self.slice(seg_start, eq).trim();
            let rhs_text = self.slice(eq + 1, seg_end).trim();
            if lhs_text.is_empty() || rhs_text.is_empty() {
                return Err(EngineError::syntax_near("SET", line));
            }
            // Strip optional target qualifier (`t.col` -> `col`) and brackets.
            let target = lhs_text
                .rsplit('.')
                .next()
                .unwrap_or(lhs_text)
                .trim()
                .trim_matches(|ch: char| ch == '[' || ch == ']')
                .to_owned();
            let rhs_expr = sqlparser_adapter::parse_expression_text(rhs_text, line)?;
            let value = if let Some(op) = compound_op {
                let lhs_expr = sqlparser_adapter::parse_expression_text(lhs_text, line)?;
                ir::Expr::Binary {
                    op,
                    left: Box::new(lhs_expr),
                    right: Box::new(rhs_expr),
                }
            } else {
                rhs_expr
            };
            assignments.push(ir::Assignment { target, value });
        }
        Ok(assignments)
    }

    fn parse_merge_insert(
        &self,
        start: usize,
        end: usize,
        line: u32,
    ) -> Result<ir::MergeAction, EngineError> {
        let mut idx = start;
        let mut columns = Vec::new();
        if idx < end && self.tokens[idx].is_symbol("(") {
            let close = self
                .matching_paren(idx)
                .filter(|&c| c < end)
                .ok_or_else(|| EngineError::syntax_near("INSERT", line))?;
            for (c_start, c_end) in self.split_top_level_commas(idx + 1, close) {
                let col = self
                    .slice(c_start, c_end)
                    .trim()
                    .trim_matches(|ch: char| ch == '[' || ch == ']')
                    .to_owned();
                if col.is_empty() {
                    return Err(EngineError::syntax_near("INSERT", line));
                }
                columns.push(col);
            }
            idx = close + 1;
        }
        if idx + 1 < end
            && self.tokens[idx].is_word("DEFAULT")
            && self.tokens[idx + 1].is_word("VALUES")
        {
            return Ok(ir::MergeAction::Insert {
                columns,
                values: None,
            });
        }
        if idx >= end || !self.tokens[idx].is_word("VALUES") {
            return Err(EngineError::syntax_near("INSERT", line));
        }
        idx += 1;
        if idx >= end || !self.tokens[idx].is_symbol("(") {
            return Err(EngineError::syntax_near("VALUES", line));
        }
        let close = self
            .matching_paren(idx)
            .filter(|&c| c < end)
            .ok_or_else(|| EngineError::syntax_near("VALUES", line))?;
        let mut values = Vec::new();
        for (v_start, v_end) in self.split_top_level_commas(idx + 1, close) {
            let text = self.slice(v_start, v_end).trim();
            if text.eq_ignore_ascii_case("DEFAULT") {
                values.push(ir::Expr::Identifier("DEFAULT".to_owned()));
            } else {
                values.push(sqlparser_adapter::parse_expression_text(text, line)?);
            }
        }
        Ok(ir::MergeAction::Insert {
            columns,
            values: Some(values),
        })
    }

    fn parse_merge_output(
        &self,
        start: usize,
        end: usize,
        line: u32,
    ) -> Result<ParsedMergeOutput, EngineError> {
        let into_pos = self.top_level_word(start, end, &["INTO"]);
        let expr_end = into_pos.unwrap_or(end);
        let output_text = self.slice(start, expr_end).trim();
        if output_text.is_empty() {
            return Err(EngineError::syntax_near("OUTPUT", line));
        }
        let select_stmt =
            sqlparser_adapter::parse_statement_text(&format!("SELECT {output_text}"), line)?;
        let ir::Statement::Select(query) = select_stmt else {
            return Err(EngineError::syntax_near("OUTPUT", line));
        };
        let ir::SetExpr::Select(select) = query.body else {
            return Err(EngineError::syntax_near("OUTPUT", line));
        };
        let mut output_into = None;
        let mut output_into_columns = Vec::new();
        if let Some(into_idx) = into_pos {
            let (target, mut next) = self.parse_merge_table_ref(into_idx + 1, end, line)?;
            output_into = Some(target);
            if next < end && self.tokens[next].is_symbol("(") {
                let close = self
                    .matching_paren(next)
                    .filter(|&c| c < end)
                    .ok_or_else(|| EngineError::syntax_near("INTO", line))?;
                for (c_start, c_end) in self.split_top_level_commas(next + 1, close) {
                    let col = self
                        .slice(c_start, c_end)
                        .trim()
                        .trim_matches(|ch: char| ch == '[' || ch == ']')
                        .to_owned();
                    output_into_columns.push(col);
                }
                next = close + 1;
            }
            let _ = next;
        }
        Ok(ParsedMergeOutput {
            items: select.projection,
            into: output_into,
            into_columns: output_into_columns,
        })
    }

    fn split_top_level_commas(&self, start: usize, end: usize) -> Vec<(usize, usize)> {
        let mut result = Vec::new();
        let mut depth = 0_i32;
        let mut seg_start = start;
        for (i, token) in self.tokens.iter().enumerate().take(end).skip(start) {
            if token.is_symbol("(") {
                depth += 1;
            } else if token.is_symbol(")") {
                depth = (depth - 1).max(0);
            } else if depth == 0 && token.is_symbol(",") {
                result.push((seg_start, i));
                seg_start = i + 1;
            }
        }
        if seg_start < end {
            result.push((seg_start, end));
        }
        result
    }

    /// Lowers `SELECT * <from clause>` and returns its sources and predicate.
    fn parse_sources(
        &self,
        text: &str,
        line: u32,
    ) -> Result<(Vec<ir::TableWithJoins>, Option<ir::Expr>), EngineError> {
        let statement = sqlparser_adapter::parse_statement_text(text, line)?;
        let ir::Statement::Select(query) = statement else {
            return Err(EngineError::unsupported("DELETE … FROM sources", line));
        };
        let ir::SetExpr::Select(select) = query.body else {
            return Err(EngineError::unsupported("DELETE … FROM sources", line));
        };
        Ok((select.from, select.selection))
    }

    /// The target table and its qualifier among the sources.
    fn delete_target(
        &self,
        from: &[ir::TableWithJoins],
        target: &str,
        match_alias: bool,
    ) -> Option<(String, String)> {
        for item in from {
            let ir::TableFactor::Table { name, alias, .. } = &item.relation else {
                continue;
            };
            let bare = name.rsplit('.').next().unwrap_or(name);
            let matches = if match_alias {
                alias
                    .as_deref()
                    .is_some_and(|alias| alias.eq_ignore_ascii_case(target))
                    || name.eq_ignore_ascii_case(target)
            } else {
                name.eq_ignore_ascii_case(target) || bare.eq_ignore_ascii_case(target)
            };
            if matches {
                let qualifier = alias.clone().unwrap_or_else(|| bare.to_owned());
                return Some((name.clone(), qualifier));
            }
        }
        None
    }

    /// The end of a dotted object reference (`dbo.name`).
    fn object_reference_end(&self, start: usize) -> Option<usize> {
        let mut index = start;
        loop {
            self.tokens.get(index)?.word()?;
            index += 1;
            if self
                .tokens
                .get(index)
                .is_some_and(|token| token.is_symbol("."))
            {
                index += 1;
                continue;
            }
            return Some(index);
        }
    }

    /// A `DELETE` statement with the optional `FROM` supplied.
    ///
    /// T-SQL accepts `DELETE t WHERE …` as well as `DELETE FROM t WHERE …`;
    /// sqlparser only accepts the latter.
    fn delete_text(&self, start: usize, end: usize) -> String {
        if self
            .tokens
            .get(start)
            .is_some_and(|token| token.is_word("FROM"))
        {
            format!("DELETE {}", self.slice(start, end))
        } else {
            format!("DELETE FROM {}", self.slice(start, end))
        }
    }

    /// Splits `TOP (<expr>)` at `top` from the statement it prefixes, returning
    /// the limit and the index where the rest of the statement begins.
    fn split_top(
        &self,
        top: usize,
        end: usize,
        line: u32,
    ) -> Result<(ir::Expr, usize), EngineError> {
        let open = top + 1;
        if !self
            .tokens
            .get(open)
            .is_some_and(|token| token.is_symbol("("))
        {
            return Err(EngineError::syntax_near("TOP (", line));
        }
        let close = self
            .matching_paren(open)
            .filter(|close| *close < end)
            .ok_or_else(|| EngineError::syntax("TOP is missing its closing parenthesis", line))?;
        let limit = self.parse_expression(open + 1, close, line)?;
        let rest = close + 1;
        if self
            .tokens
            .get(rest)
            .is_some_and(|token| token.is_word("PERCENT"))
        {
            return Err(EngineError::unsupported("DELETE/UPDATE TOP PERCENT", line));
        }
        Ok((limit, rest))
    }

    /// The index of the first `word` at parenthesis depth 0 in `start..end`.
    fn top_level_word(&self, start: usize, end: usize, words: &[&str]) -> Option<usize> {
        let mut depth = 0_i32;
        for (index, token) in self.tokens.iter().enumerate().take(end).skip(start) {
            if token.is_symbol("(") {
                depth += 1;
            } else if token.is_symbol(")") {
                depth = (depth - 1).max(0);
            } else if depth == 0
                && words.iter().any(|word| {
                    token
                        .word()
                        .is_some_and(|token| token.eq_ignore_ascii_case(word))
                })
            {
                return Some(index);
            }
        }
        None
    }

    /// `INSERT [INTO] <table> [(<columns>)] EXEC <procedure> …`.
    fn parse_insert_exec(
        &mut self,
        start: usize,
        exec_index: usize,
        raw_end: usize,
        line: u32,
    ) -> Result<ir::Statement, EngineError> {
        self.pos = start + 1; // INSERT
        let _ = self.eat_word("INTO");
        let table = self.parse_object_name()?;
        let mut columns = Vec::new();
        if self.eat_symbol("(") {
            loop {
                let name = self.parse_object_name()?;
                columns.push(name);
                if self.eat_symbol(",") {
                    continue;
                }
                break;
            }
            self.expect_symbol(")")?;
        }
        if self.pos != exec_index {
            return Err(EngineError::syntax_near(&self.token_text(), line));
        }
        let source = match self.parse_exec()? {
            ir::Statement::Exec(exec) => ir::InsertSource::Exec(Box::new(exec)),
            ir::Statement::ExecDynamic { arguments } => ir::InsertSource::ExecDynamic(arguments),
            _ => {
                return Err(EngineError::syntax(
                    "INSERT … EXEC is missing its call",
                    line,
                ));
            }
        };
        self.pos = raw_end;
        Ok(ir::Statement::Insert(ir::Insert {
            table,
            columns,
            source,
            output: Vec::new(),
            output_into: None,
        }))
    }

    /// sqlparser treats the alias in `(VALUES ...) offset(n)` as pagination.
    /// Quote only that token, leaving strings, comments and real clauses alone.
    fn query_text(&self, start: usize, end: usize) -> String {
        let mut text = self.slice(start, end).to_owned();
        for tokens in self.tokens[start..end].windows(3).rev() {
            if tokens[0].is_symbol(")")
                && !tokens[1].quoted
                && tokens[1].is_word("OFFSET")
                && tokens[2].is_symbol("(")
            {
                let base = self.tokens[start].start;
                text.insert(tokens[1].end - base, ']');
                text.insert(tokens[1].start - base, '[');
            }
        }
        text
    }

    /// Reads a trailing `OFFSET <expr> ROWS [FETCH NEXT <expr> ROWS ONLY]`.
    ///
    /// Returns the token index the query ends at, plus the two expressions, or
    /// `None` when the statement has no pagination suffix.
    #[allow(clippy::type_complexity)]
    fn read_pagination(
        &self,
        start: usize,
        end: usize,
    ) -> Result<Option<(usize, ir::Expr, Option<ir::Fetch>)>, EngineError> {
        let mut depth = 0_i32;
        let mut offset_index = None;
        let mut ordered = false;
        for (index, token) in self.tokens.iter().enumerate().take(end).skip(start) {
            if token.is_symbol("(") {
                depth += 1;
            } else if token.is_symbol(")") {
                depth = (depth - 1).max(0);
            } else if depth == 0
                && token.is_word("ORDER")
                && self.tokens.get(index + 1).is_some_and(|t| t.is_word("BY"))
            {
                ordered = true;
            } else if depth == 0
                && ordered
                && !token.quoted
                && token.is_word("OFFSET")
                && !self.tokens.get(index + 1).is_some_and(|t| t.is_symbol("."))
            {
                offset_index = Some(index);
            }
        }
        let Some(offset_index) = offset_index else {
            return Ok(None);
        };
        // `OFFSET <expr> ROWS`
        let mut cursor = offset_index + 1;
        let value_end = self
            .find_word_at_depth("ROWS", cursor)
            .or_else(|| self.find_word_at_depth("ROW", cursor))
            .filter(|index| *index < end)
            .ok_or_else(|| EngineError::syntax("OFFSET is missing ROWS", self.line()))?;
        let offset = self.parse_expression(cursor, value_end, self.line())?;
        cursor = value_end + 1;
        let mut fetch = None;
        if cursor < end && self.tokens[cursor].is_word("FETCH") {
            cursor += 1;
            if cursor < end
                && (self.tokens[cursor].is_word("NEXT") || self.tokens[cursor].is_word("FIRST"))
            {
                cursor += 1;
            }
            let quantity_end = self
                .find_word_at_depth("ROWS", cursor)
                .or_else(|| self.find_word_at_depth("ROW", cursor))
                .filter(|index| *index < end)
                .ok_or_else(|| EngineError::syntax("FETCH is missing ROWS", self.line()))?;
            let quantity = self.parse_expression(cursor, quantity_end, self.line())?;
            cursor = quantity_end + 1;
            let mut with_ties = false;
            if cursor < end && self.tokens[cursor].is_word("ONLY") {
                cursor += 1;
            } else if cursor + 1 < end
                && self.tokens[cursor].is_word("WITH")
                && self.tokens[cursor + 1].is_word("TIES")
            {
                with_ties = true;
                cursor += 2;
            }
            let _ = cursor;
            fetch = Some(ir::Fetch {
                quantity: Some(quantity),
                percent: false,
                with_ties,
            });
        }
        Ok(Some((offset_index, offset, fetch)))
    }

    /// Removes a trailing `OPTION (...)` suffix. `RECOMPILE` is accepted and
    /// discarded; every other hint is reported as unsupported.
    fn trim_option_clause(&self, start: usize, end: usize) -> Result<usize, EngineError> {
        let mut index = start;
        while index < end {
            if self.tokens[index].is_word("OPTION") {
                if index + 1 >= end || !self.tokens[index + 1].is_symbol("(") {
                    return Err(EngineError::unsupported(
                        "OPTION clause",
                        self.tokens[index].line,
                    ));
                }
                let close = self
                    .matching_paren(index + 1)
                    .filter(|close| *close < end)
                    .ok_or_else(|| {
                        EngineError::syntax(
                            "OPTION is missing its closing parenthesis",
                            self.tokens[index].line,
                        )
                    })?;
                if close + 1 != end {
                    return Err(EngineError::unsupported(
                        "OPTION clause",
                        self.tokens[index].line,
                    ));
                }
                self.validate_hints(index + 2, close)?;
                return Ok(index);
            }
            index += 1;
        }
        Ok(end)
    }

    fn validate_hints(&self, start: usize, end: usize) -> Result<(), EngineError> {
        let mut index = start;
        while index < end {
            if self.tokens[index].is_symbol(",") {
                index += 1;
                continue;
            }
            match self.tokens[index].word() {
                Some(word) if word.eq_ignore_ascii_case("RECOMPILE") => index += 1,
                // `OPTION (MAXRECURSION 0)`: the query executor bounds a
                // recursive CTE at SQL Server's default of 100 iterations.
                Some(word) if word.eq_ignore_ascii_case("MAXRECURSION") => {
                    index += 1;
                    if self
                        .tokens
                        .get(index)
                        .is_some_and(|token| token.is_symbol("("))
                    {
                        index += 1;
                        while index < end && !self.tokens[index].is_symbol(")") {
                            index += 1;
                        }
                        index += 1;
                    } else if index < end {
                        // `MAXRECURSION 0`: the value follows directly.
                        index += 1;
                    }
                }
                Some(word) => {
                    return Err(EngineError::unsupported(
                        format!("query hint {}", word.to_uppercase()),
                        self.tokens[index].line,
                    ));
                }
                None => {
                    return Err(EngineError::unsupported(
                        "OPTION clause",
                        self.tokens[index].line,
                    ));
                }
            }
        }
        Ok(())
    }

    fn parse_object_name(&mut self) -> Result<String, EngineError> {
        let mut name = String::new();
        loop {
            match self.current().map(|token| &token.kind) {
                Some(TokenKind::Word(word)) => {
                    name.push_str(word);
                    self.pos += 1;
                }
                // A leading variable names a table variable: `INSERT INTO
                // @rows EXEC …`. Its `@` is part of the name the executor
                // resolves, so keep it.
                Some(TokenKind::Variable(variable)) if name.is_empty() => {
                    name.push('@');
                    name.push_str(variable);
                    self.pos += 1;
                }
                _ => return Err(EngineError::syntax_near(&self.token_text(), self.line())),
            }
            if !self.eat_symbol(".") {
                break;
            }
            name.push('.');
            // `master..xp_cmdshell` leaves the middle part empty.
            if self.current().is_some_and(|token| token.is_symbol(".")) {
                name.push('.');
                self.pos += 1;
            }
        }
        Ok(name)
    }

    fn take_condition(&mut self, line: u32) -> Result<ir::Expr, EngineError> {
        let start = self.pos;
        let end = self.condition_end(start);
        if end == start {
            return Err(EngineError::syntax_near("end of condition", line));
        }
        let condition = self.parse_expression(start, end, line)?;
        self.pos = end;
        Ok(condition)
    }

    fn parse_expression(
        &self,
        start: usize,
        end: usize,
        line: u32,
    ) -> Result<ir::Expr, EngineError> {
        sqlparser_adapter::parse_expression_text(self.slice(start, end), line)
    }

    // ---- Extent scanning ------------------------------------------------

    fn condition_end(&self, start: usize) -> usize {
        let mut depth = 0_i32;
        let mut case_depth = 0_i32;
        let mut index = start;
        while index < self.tokens.len() {
            let token = &self.tokens[index];
            if token.is_symbol("(") {
                depth += 1;
            } else if token.is_symbol(")") {
                depth = (depth - 1).max(0);
            } else if depth == 0 {
                if token.is_symbol(";") {
                    return index;
                }
                if let Some(word) = token.bare_word().map(str::to_uppercase) {
                    if word == "CASE" {
                        case_depth += 1;
                    } else if word == "END" {
                        if case_depth > 0 {
                            case_depth -= 1;
                        } else {
                            return index;
                        }
                    } else if case_depth == 0
                        && (word == "ELSE"
                            || (starts_statement(&word)
                                && !is_function_call(&word, self.tokens.get(index + 1))))
                    {
                        return index;
                    }
                }
            }
            index += 1;
        }
        self.tokens.len()
    }

    fn statement_end(&self, start: usize) -> usize {
        let first = self.tokens[start]
            .word()
            .map(str::to_uppercase)
            .unwrap_or_default();
        if first == "CREATE" && self.create_view_statement(start) {
            // `CREATE VIEW … AS WITH …` is one statement: the CTE's `WITH`
            // must not be mistaken for a new statement.
            return self.tokens.len();
        }
        if first == "WITH" {
            // A CTE list is followed by exactly one statement. Scanning the
            // whole `WITH … SELECT … INSERT …` would take the next statement
            // for part of the CTE's body.
            if let Some(body) = self.cte_list_end(start) {
                return self.statement_end(body);
            }
        }
        // A cursor query may begin with `(`; count it so its inner keywords
        // are not mistaken for new statements.
        let mut depth = i32::from(self.tokens[start].is_symbol("("));
        let mut case_depth = 0_i32;
        // `INSERT … SELECT …` and `UPDATE … SET …` each own exactly one of
        // their clause keywords; a second one at depth 0 is the next statement.
        let mut clause_seen = false;
        let mut index = start + 1;
        while index < self.tokens.len() {
            let token = &self.tokens[index];
            if token.is_symbol("(") {
                depth += 1;
            } else if token.is_symbol(")") {
                depth = (depth - 1).max(0);
            } else if depth == 0 {
                if token.is_symbol(";") {
                    return index;
                }
                if let Some(word) = token.bare_word().map(str::to_uppercase) {
                    let executed = self.tokens[start..index].iter().any(|token| {
                        token.word().is_some_and(|word| {
                            word.eq_ignore_ascii_case("EXEC")
                                || word.eq_ignore_ascii_case("EXECUTE")
                        })
                    });
                    let leads_clause = (first == "INSERT"
                        && word == "SELECT"
                        // `INSERT … VALUES …` owns no SELECT, and after an
                        // `INSERT … EXEC` a SELECT is the next statement.
                        && !executed
                        && !self.insert_values_completed(start, &first, &word, index))
                        || (first == "UPDATE" && word == "SET");
                    if leads_clause && !clause_seen {
                        clause_seen = true;
                        index += 1;
                        continue;
                    }
                    if word == "CASE" {
                        case_depth += 1;
                    } else if word == "END" {
                        if case_depth > 0 {
                            case_depth -= 1;
                        } else {
                            return index;
                        }
                    } else if case_depth == 0
                        && (word == "ELSE"
                            || (!is_function_call(&word, self.tokens.get(index + 1))
                                && starts_statement(&word)
                                // `ORDER BY … OFFSET n ROWS FETCH NEXT m ROWS
                                // ONLY` paginates the query; elsewhere FETCH
                                // is the cursor statement and starts a new one.
                                && !(word == "FETCH"
                                    && matches!(first.as_str(), "SELECT" | "WITH" | "INSERT")
                                    && self.tokens[start..index]
                                        .iter()
                                        .any(|token| token.is_word("OFFSET")))
                                && !self.continues_set_operation(index)
                                && (!self.continues_statement_at(index, &first, &word)
                                    || self.insert_values_completed(start, &first, &word, index))))
                    {
                        return index;
                    }
                }
            }
            index += 1;
        }
        self.tokens.len()
    }

    /// Whether `word` at `index` continues the statement that starts with
    /// `first`. The referential actions `ON DELETE SET NULL` and
    /// `ON UPDATE SET NULL` are the only `SET`/`UPDATE` that continue an
    /// `ALTER TABLE`, so the check looks at the word before them.
    fn continues_statement_at(&self, index: usize, first: &str, word: &str) -> bool {
        if continues_statement(first, word) {
            return true;
        }
        // `DROP TABLE IF EXISTS` and its siblings: the `IF` belongs to the
        // DROP, not to a new conditional statement.
        if first == "DROP"
            && word == "IF"
            && self
                .tokens
                .get(index + 1)
                .is_some_and(|token| token.is_word("EXISTS"))
        {
            return true;
        }
        if first == "MERGE" {
            let previous = self
                .tokens
                .get(index.wrapping_sub(1))
                .and_then(|token| token.word().map(str::to_uppercase));
            return match word {
                "UPDATE" | "DELETE" | "INSERT" => previous.as_deref() == Some("THEN"),
                "SET" => previous.as_deref() == Some("UPDATE"),
                _ => false,
            };
        }
        if first != "ALTER" {
            return false;
        }
        let previous = self.tokens[..index]
            .iter()
            .rev()
            .find_map(|token| token.word().map(str::to_uppercase));
        match word {
            "ALTER" => self
                .tokens
                .get(index + 1)
                .is_some_and(|token| token.is_word("COLUMN")),
            "IF" => self
                .tokens
                .get(index + 1)
                .is_some_and(|token| token.is_word("EXISTS")),
            "SET" => matches!(previous.as_deref(), Some("DELETE" | "UPDATE")),
            "UPDATE" | "DELETE" => previous.as_deref() == Some("ON"),
            _ => false,
        }
    }

    /// `INSERT … VALUES (…)` followed by `SELECT` starts a new statement: the
    /// `INSERT … SELECT` continuation only applies while the insert has no
    /// `VALUES` clause of its own.
    fn insert_values_completed(&self, start: usize, first: &str, word: &str, index: usize) -> bool {
        if first != "INSERT" || !matches!(word, "SELECT" | "EXEC" | "EXECUTE") {
            return false;
        }
        self.tokens[start + 1..index].iter().any(|token| {
            token
                .word()
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case("VALUES"))
        })
    }

    /// The index of the statement after a CTE list, or `None` when the tokens
    /// are not a plain `WITH name [(cols)] AS ( query ) [, …]` list.
    fn cte_list_end(&self, start: usize) -> Option<usize> {
        let mut index = start + 1;
        loop {
            self.tokens.get(index)?.word()?;
            index += 1;
            if self.tokens.get(index)?.is_symbol("(") {
                index = self.matching_paren(index)? + 1;
            }
            if !self.tokens.get(index)?.is_word("AS") {
                return None;
            }
            index += 1;
            if !self.tokens.get(index)?.is_symbol("(") {
                return None;
            }
            index = self.matching_paren(index)? + 1;
            if self
                .tokens
                .get(index)
                .is_some_and(|token| token.is_symbol(","))
            {
                index += 1;
                continue;
            }
            return Some(index);
        }
    }

    /// `CREATE [OR ALTER] VIEW` covers the rest of its batch.
    fn create_view_statement(&self, start: usize) -> bool {
        let mut index = start + 1;
        if self
            .tokens
            .get(index)
            .is_some_and(|token| token.is_word("OR"))
            && self
                .tokens
                .get(index + 1)
                .is_some_and(|token| token.is_word("ALTER"))
        {
            index += 2;
        }
        self.tokens
            .get(index)
            .is_some_and(|token| token.is_word("VIEW"))
    }

    /// A `SELECT` after `UNION`, `INTERSECT`, `EXCEPT` or `UNION ALL` is the
    /// right-hand side of a set operation, not a new statement.
    fn continues_set_operation(&self, index: usize) -> bool {
        let mut previous = index;
        while previous > 0 {
            previous -= 1;
            if let Some(word) = self.tokens[previous].word() {
                return match word.to_uppercase().as_str() {
                    "UNION" | "INTERSECT" | "EXCEPT" => true,
                    // `UNION ALL SELECT` continues; `… CONSTRAINT ALL INSERT`
                    // ends the statement.
                    "ALL" => self.tokens[..previous]
                        .iter()
                        .rev()
                        .find_map(|token| token.word())
                        .is_some_and(|word| {
                            matches!(
                                word.to_uppercase().as_str(),
                                "UNION" | "INTERSECT" | "EXCEPT"
                            )
                        }),
                    _ => false,
                };
            }
        }
        false
    }

    fn expression_end(&self, start: usize, stop_at_comma: bool) -> usize {
        let mut depth = 0_i32;
        let mut case_depth = 0_i32;
        let mut index = start;
        while index < self.tokens.len() {
            let token = &self.tokens[index];
            if token.is_symbol("(") {
                depth += 1;
            } else if token.is_symbol(")") {
                depth = (depth - 1).max(0);
            } else if depth == 0 {
                if token.is_symbol(";") || (stop_at_comma && token.is_symbol(",")) {
                    return index;
                }
                if let Some(word) = token.word().map(str::to_uppercase) {
                    if word == "CASE" {
                        case_depth += 1;
                    } else if word == "END" {
                        if case_depth > 0 {
                            case_depth -= 1;
                        } else {
                            return index;
                        }
                    } else if case_depth == 0
                        && (word == "ELSE"
                            || (starts_statement(&word)
                                && !is_function_call(&word, self.tokens.get(index + 1))))
                    {
                        return index;
                    }
                }
            }
            index += 1;
        }
        self.tokens.len()
    }

    fn argument_end(&self, start: usize) -> usize {
        let mut depth = 0_i32;
        let mut case_depth = 0_i32;
        let mut index = start;
        while index < self.tokens.len() {
            let token = &self.tokens[index];
            if token.is_symbol("(") {
                depth += 1;
            } else if token.is_symbol(")") {
                depth = (depth - 1).max(0);
            } else if depth == 0 {
                if token.is_symbol(",") || token.is_symbol(";") {
                    return index;
                }
                if token.is_word("OUTPUT") || token.is_word("OUT") || token.is_word("READONLY") {
                    return index;
                }
                if let Some(word) = token.word().map(str::to_uppercase) {
                    if word == "CASE" {
                        case_depth += 1;
                    } else if word == "END" {
                        if case_depth > 0 {
                            case_depth -= 1;
                        } else {
                            return index;
                        }
                    } else if case_depth == 0 && (word == "ELSE" || starts_statement(&word)) {
                        return index;
                    }
                }
            }
            index += 1;
        }
        self.tokens.len()
    }

    fn data_type_end(&self, start: usize) -> usize {
        let mut depth = 0_i32;
        let mut index = start;
        while index < self.tokens.len() {
            let token = &self.tokens[index];
            if token.is_symbol("(") {
                depth += 1;
            } else if token.is_symbol(")") {
                depth = (depth - 1).max(0);
            } else if depth == 0 {
                if token.is_symbol(";") || token.is_symbol(",") || token.is_symbol("=") {
                    return index;
                }
                if let Some(word) = token.word().map(str::to_uppercase)
                    && starts_statement(&word)
                {
                    return index;
                }
            }
            index += 1;
        }
        self.tokens.len()
    }

    fn parameter_type_end(&self, start: usize) -> usize {
        let mut depth = 0_i32;
        let mut index = start;
        while index < self.tokens.len() {
            let token = &self.tokens[index];
            if token.is_symbol("(") {
                depth += 1;
            } else if token.is_symbol(")") {
                depth = (depth - 1).max(0);
            } else if depth == 0 {
                if token.is_symbol(",") || token.is_symbol("=") || token.is_symbol(";") {
                    return index;
                }
                if token.is_word("OUTPUT") || token.is_word("OUT") || token.is_word("READONLY") {
                    return index;
                }
            }
            index += 1;
        }
        self.tokens.len()
    }

    fn find_word_at_depth(&self, expected: &str, start: usize) -> Option<usize> {
        let mut depth = 0_i32;
        let mut index = start;
        while index < self.tokens.len() {
            let token = &self.tokens[index];
            if token.is_symbol("(") {
                depth += 1;
            } else if token.is_symbol(")") {
                depth = (depth - 1).max(0);
            } else if depth == 0 && token.is_word(expected) {
                return Some(index);
            }
            index += 1;
        }
        None
    }

    fn matching_paren(&self, open: usize) -> Option<usize> {
        let mut depth = 0_i32;
        let mut index = open;
        while index < self.tokens.len() {
            let token = &self.tokens[index];
            if token.is_symbol("(") {
                depth += 1;
            } else if token.is_symbol(")") {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            index += 1;
        }
        None
    }

    fn split_arguments(&self, start: usize, end: usize) -> Vec<(usize, usize)> {
        let mut ranges = Vec::new();
        let mut depth = 0_i32;
        let mut argument_start = start;
        let mut index = start;
        while index < end {
            let token = &self.tokens[index];
            if token.is_symbol("(") {
                depth += 1;
            } else if token.is_symbol(")") {
                depth = (depth - 1).max(0);
            } else if depth == 0 && token.is_symbol(",") {
                if argument_start < index {
                    ranges.push((argument_start, index));
                }
                argument_start = index + 1;
            }
            index += 1;
        }
        if argument_start < end {
            ranges.push((argument_start, end));
        }
        ranges
    }

    fn at_statement_boundary(&self) -> bool {
        self.current_word()
            .is_some_and(|word| starts_statement(&word) || word == "END" || word == "ELSE")
    }
}

/// Words that can begin a T-SQL statement. Used only to find statement
/// boundaries when the source omits semicolons.
/// `UPDATE(<column>)` is the trigger predicate, not the start of a statement.
/// Every other statement keyword keeps its meaning even when followed by a
/// parenthesis (`INSERT (a, b) VALUES …`).
fn is_function_call(word: &str, next: Option<&Token>) -> bool {
    word == "UPDATE" && next.is_some_and(|token| token.is_symbol("("))
}

/// `hh:mm:ss[.fff]`, the form `WAITFOR DELAY` takes.
#[derive(Default)]
struct ParsedMergeOutput {
    items: Vec<ir::SelectItem>,
    into: Option<String>,
    into_columns: Vec<String>,
}

fn parse_waitfor_delay(text: &str) -> Option<std::time::Duration> {
    let mut parts = text.split(':');
    let hours: u64 = parts.next()?.trim().parse().ok()?;
    let minutes: u64 = parts.next()?.trim().parse().ok()?;
    let seconds: f64 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() || minutes > 59 || !(0.0..60.0).contains(&seconds) {
        return None;
    }
    let millis = (hours * 3_600_000) + (minutes * 60_000) + (seconds * 1000.0) as u64;
    Some(std::time::Duration::from_millis(millis))
}

fn starts_statement(word: &str) -> bool {
    matches!(
        word,
        "SELECT"
            | "INSERT"
            | "UPDATE"
            | "DELETE"
            | "MERGE"
            | "CREATE"
            | "ALTER"
            | "DROP"
            | "TRUNCATE"
            | "SET"
            | "DECLARE"
            | "PRINT"
            | "EXEC"
            | "EXECUTE"
            | "IF"
            | "WHILE"
            | "BEGIN"
            | "RETURN"
            | "RAISERROR"
            | "THROW"
            | "BREAK"
            | "CONTINUE"
            | "USE"
            | "COMMIT"
            | "ROLLBACK"
            | "SAVE"
            // `WITH` is not a statement boundary: `OPENJSON(…) WITH (…)` and
            // a CTE that follows a terminated statement both own it. A CTE is
            // parsed by `parse_general` when it is the statement's first word.
            | "GRANT"
            | "DENY"
            | "REVOKE"
            | "DBCC"
            | "WAITFOR"
            | "GOTO"
            | "OPEN"
            | "CLOSE"
            | "FETCH"
            | "DEALLOCATE"
            | "KILL"
            | "ENABLE"
            | "DISABLE"
    )
}

/// Keywords that belong to the statement being scanned rather than starting a
/// new one.
fn continues_statement(first: &str, word: &str) -> bool {
    // The `SELECT` of `INSERT … SELECT` and the `SET` of `UPDATE` are consumed
    // by the scan itself, so a second one is the next statement.
    (first == "INSERT" && matches!(word, "EXEC" | "EXECUTE"))
        || (first == "WITH" && matches!(word, "SELECT" | "INSERT" | "UPDATE" | "DELETE" | "MERGE"))
        || (first == "CREATE" && word == "SELECT")
        // `ALTER TABLE … DROP COLUMN|CONSTRAINT` is one statement, and the
        // `DROP` must not be mistaken for a new one. `DELETE` joins only the
        // `ON DELETE CASCADE` action; `continues_statement_at` checks that.
        || (first == "ALTER" && matches!(word, "DROP" | "WITH" | "NO"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizes_strings_comments_and_brackets() {
        let tokens =
            tokenize("-- comment\nSELECT [my col], N'olá''s', 1.5e2, 0x0A /* block */ FROM #tmp")
                .unwrap();
        let kinds: Vec<&TokenKind> = tokens.iter().map(|token| &token.kind).collect();
        assert!(matches!(kinds[0], TokenKind::Word(word) if word == "SELECT"));
        assert!(matches!(kinds[1], TokenKind::Word(name) if name == "my col"));
        assert!(matches!(kinds[3], TokenKind::String(text) if text == "olá's"));
        assert!(matches!(kinds[5], TokenKind::Number(text) if text == "1.5e2"));
        assert!(matches!(kinds[7], TokenKind::Binary(bytes) if bytes == &[0x0A]));
        assert!(matches!(kinds[9], TokenKind::Word(name) if name == "#tmp"));
    }

    #[test]
    fn tracks_line_numbers_across_multiline_strings() {
        let tokens = tokenize("SELECT 'a\nb'\nSELECT 1").unwrap();
        assert_eq!(tokens[0].line, 1);
        assert_eq!(tokens[3].line, 3);
    }
}
