//! Rewrites SQL Server's nested-join syntax into a parenthesised form that
//! `sqlparser` accepts.
//!
//! T-SQL lets a join clause omit its `ON` and leave the constraint to a later
//! clause:
//!
//! ```sql
//! FROM a LEFT JOIN b INNER JOIN c ON b.id = c.id ON a.id = b.id
//! ```
//!
//! means `a LEFT JOIN (b INNER JOIN c ON b.id = c.id) ON a.id = b.id`.
//! `sqlparser` treats joins as flat and stops at the second `ON`. This module
//! is a token-level shift/reduce pass: relations and join operators are
//! pushed, and each `ON`/`USING` reduces the most recent pending join. A
//! reduced join used as the right operand is wrapped in parentheses.
//!
//! The same pass also parenthesises the branches of a set operation when every
//! branch carries its own `ORDER BY`. SQL Server scopes such an `ORDER BY` to
//! its branch; `sqlparser` reads the first one as the whole set's and stops at
//! the next `SELECT`.
//!
//! Every rewrite only inserts parentheses; it never removes or rewrites
//! existing text, so line numbers are unchanged. When it cannot make sense of
//! a chain it leaves the statement untouched and the parser reports the error.

/// Returns the rewritten SQL, or `None` when no parentheses were needed (or
/// the text could not be tokenised).
pub(crate) fn rewrite(sql: &str) -> Option<String> {
    let base = parenthesize_set_branches(sql).unwrap_or_else(|| sql.to_owned());
    let tokens = tokenize(&base)?;
    let mut rewriter = Rewriter {
        tokens: &tokens,
        edits: Vec::new(),
    };
    rewriter.rewrite_range(0, tokens.len());
    if rewriter.edits.is_empty() {
        return (base != sql).then_some(base);
    }
    let mut edits = rewriter.edits;
    edits.sort_by_key(|(position, _)| std::cmp::Reverse(*position));
    let mut output = base;
    for (position, text) in edits {
        output.insert_str(position, &text);
    }
    Some(output)
}

/// Parenthesises the branches of a set operation whose members each carry
/// their own `ORDER BY`.
///
/// SQL Server accepts
/// `( SELECT TOP 1 … ORDER BY a UNION SELECT TOP 1 … ORDER BY b )` and applies
/// each `ORDER BY` to its branch. Only complete branch sets are rewritten: a
/// branch without its own `ORDER BY` means a trailing `ORDER BY` for the whole
/// union, which must stay where it is.
fn parenthesize_set_branches(sql: &str) -> Option<String> {
    let tokens = tokenize(sql)?;
    let mut depth = Vec::with_capacity(tokens.len());
    let mut current = 0_i32;
    for token in &tokens {
        depth.push(current);
        match token.symbol() {
            Some('(') => current += 1,
            Some(')') => current -= 1,
            _ => {}
        }
    }
    let mut edits: Vec<(usize, String)> = Vec::new();
    let mut handled: Vec<usize> = Vec::new();
    for index in 0..tokens.len() {
        let level = depth[index];
        if level <= 0 || !is_set_operator(&tokens, index) {
            continue;
        }
        let Some(open) = enclosing_open(&tokens, &depth, index) else {
            continue;
        };
        if handled.contains(&open) {
            continue;
        }
        let Some(close) = matching_paren(&tokens, open) else {
            continue;
        };
        handled.push(open);
        let branches = set_branches(&tokens, &depth, open, close, level);
        if branches.len() < 2
            || branches
                .iter()
                .any(|&(start, end)| end < start || start >= tokens.len())
            || !branches
                .iter()
                .all(|&(start, end)| branch_has_order_by(&tokens, &depth, start, end, level))
        {
            continue;
        }
        for (start, end) in branches {
            if tokens[start].symbol() == Some('(') && matching_paren(&tokens, start) == Some(end) {
                continue;
            }
            edits.push((tokens[start].start, "(".to_owned()));
            edits.push((tokens[end].end, ")".to_owned()));
        }
    }
    if edits.is_empty() {
        return None;
    }
    edits.sort_by_key(|(position, _)| std::cmp::Reverse(*position));
    let mut output = sql.to_owned();
    for (position, text) in edits {
        output.insert_str(position, &text);
    }
    Some(output)
}

/// True when the text contains a static method call on a CLR type, such as
/// `geography::Point(…)` or `hierarchyid::GetRoot()`.
///
/// The tokenizer skips strings, quoted identifiers and comments, so a `::`
/// inside a literal does not count.
pub(crate) fn has_static_method_call(sql: &str) -> bool {
    let Some(tokens) = tokenize(sql) else {
        return false;
    };
    tokens.windows(5).any(|window| {
        matches!(window[0].kind, Kind::Word(_))
            && window[1].symbol() == Some(':')
            && window[2].symbol() == Some(':')
            && matches!(window[3].kind, Kind::Word(_))
            && window[4].symbol() == Some('(')
    })
}

fn is_set_operator(tokens: &[Token], index: usize) -> bool {
    matches!(
        &tokens.get(index).map(|token| &token.kind),
        Some(Kind::Word(word))
            if word.eq_ignore_ascii_case("UNION")
                || word.eq_ignore_ascii_case("EXCEPT")
                || word.eq_ignore_ascii_case("INTERSECT")
    )
}

/// The `(` that opens the group containing `index`.
fn enclosing_open(tokens: &[Token], depth: &[i32], index: usize) -> Option<usize> {
    (0..index).rev().find(|&candidate| {
        tokens[candidate].symbol() == Some('(') && depth[candidate] == depth[index] - 1
    })
}

/// Splits `open … close` at its top-level set operators.
fn set_branches(
    tokens: &[Token],
    depth: &[i32],
    open: usize,
    close: usize,
    level: i32,
) -> Vec<(usize, usize)> {
    let mut branches = Vec::new();
    let mut start = open + 1;
    let mut index = start;
    while index < close {
        if depth[index] == level && is_set_operator(tokens, index) {
            branches.push((start, index - 1));
            index += 1;
            if matches!(
                &tokens.get(index).map(|token| &token.kind),
                Some(Kind::Word(word))
                    if word.eq_ignore_ascii_case("ALL") || word.eq_ignore_ascii_case("DISTINCT")
            ) {
                index += 1;
            }
            start = index;
            continue;
        }
        index += 1;
    }
    branches.push((start, close - 1));
    branches
}

fn branch_has_order_by(
    tokens: &[Token],
    depth: &[i32],
    start: usize,
    end: usize,
    level: i32,
) -> bool {
    (start..=end.min(tokens.len().saturating_sub(1))).any(|index| {
        depth[index] == level
            && matches!(&tokens[index].kind, Kind::Word(word) if word.eq_ignore_ascii_case("ORDER"))
            && matches!(
                &tokens.get(index + 1).map(|token| &token.kind),
                Some(Kind::Word(word)) if word.eq_ignore_ascii_case("BY")
            )
    })
}

#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Word(String),
    Quoted,
    Number,
    Symbol(char),
}

#[derive(Debug, Clone, PartialEq)]
struct Token {
    kind: Kind,
    start: usize,
    end: usize,
}

impl Token {
    fn symbol(&self) -> Option<char> {
        match self.kind {
            Kind::Symbol(symbol) => Some(symbol),
            _ => None,
        }
    }
}

fn matching_paren(tokens: &[Token], open: usize) -> Option<usize> {
    if tokens.get(open)?.symbol() != Some('(') {
        return None;
    }
    let mut depth = 0_usize;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        match token.symbol() {
            Some('(') => depth += 1,
            Some(')') => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

fn tokenize(sql: &str) -> Option<Vec<Token>> {
    let chars: Vec<(usize, char)> = sql.char_indices().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let (start, character) = chars[index];
        if character.is_whitespace() {
            index += 1;
            continue;
        }
        if character == '-' && chars.get(index + 1).is_some_and(|(_, c)| *c == '-') {
            while index < chars.len() && chars[index].1 != '\n' {
                index += 1;
            }
            continue;
        }
        if character == '/' && chars.get(index + 1).is_some_and(|(_, c)| *c == '*') {
            index += 2;
            while index < chars.len() {
                if chars[index].1 == '*' && chars.get(index + 1).is_some_and(|(_, c)| *c == '/') {
                    index += 2;
                    break;
                }
                index += 1;
            }
            continue;
        }
        let kind = if character == '\'' {
            index += 1;
            loop {
                let (_, current) = *chars.get(index)?;
                index += 1;
                if current == '\'' {
                    if chars.get(index).is_some_and(|(_, c)| *c == '\'') {
                        index += 1;
                    } else {
                        break;
                    }
                }
            }
            Kind::Quoted
        } else if character == '"' || character == '[' {
            let close = if character == '"' { '"' } else { ']' };
            index += 1;
            loop {
                let (_, current) = *chars.get(index)?;
                index += 1;
                if current == close {
                    if chars.get(index).is_some_and(|(_, c)| *c == close) {
                        index += 1;
                    } else {
                        break;
                    }
                }
            }
            Kind::Quoted
        } else if character.is_ascii_digit()
            || (character == '.'
                && chars
                    .get(index + 1)
                    .is_some_and(|(_, c)| c.is_ascii_digit()))
        {
            index += 1;
            while let Some((_, current)) = chars.get(index) {
                if current.is_ascii_alphanumeric() || matches!(current, '.' | '_') {
                    index += 1;
                } else {
                    break;
                }
            }
            Kind::Number
        } else if character.is_alphanumeric() || matches!(character, '_' | '@' | '#' | '$') {
            index += 1;
            while let Some((_, current)) = chars.get(index) {
                if current.is_alphanumeric() || matches!(current, '_' | '@' | '#' | '$') {
                    index += 1;
                } else {
                    break;
                }
            }
            Kind::Word(sql[start..chars[index - 1].0 + chars[index - 1].1.len_utf8()].to_owned())
        } else {
            index += 1;
            Kind::Symbol(character)
        };
        let end = chars.get(index).map_or(sql.len(), |(offset, _)| *offset);
        tokens.push(Token { kind, start, end });
    }
    Some(tokens)
}

#[derive(Debug, Clone, Copy)]
struct Operand {
    start: usize,
    end: usize,
    /// Result of a join reduction, not a plain table or derived table.
    joined: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum JoinKind {
    /// A join that waits for its `ON`/`USING`.
    Constrained,
    /// `CROSS JOIN` or `APPLY`, which reduce immediately.
    Immediate,
}

struct Rewriter<'a> {
    tokens: &'a [Token],
    edits: Vec<(usize, String)>,
}

impl Rewriter<'_> {
    fn word(&self, index: usize) -> Option<&str> {
        match &self.tokens.get(index)?.kind {
            Kind::Word(word) => Some(word),
            _ => None,
        }
    }

    fn is_word(&self, index: usize, expected: &str) -> bool {
        self.word(index)
            .is_some_and(|word| word.eq_ignore_ascii_case(expected))
    }

    fn is_symbol(&self, index: usize, expected: char) -> bool {
        self.tokens
            .get(index)
            .and_then(Token::symbol)
            .is_some_and(|symbol| symbol == expected)
    }

    fn insert(&mut self, token: usize, text: &str) {
        if let Some(token) = self.tokens.get(token) {
            self.edits.push((token.start, text.to_owned()));
        }
    }

    fn insert_end(&mut self, token: usize, text: &str) {
        if let Some(token) = self.tokens.get(token) {
            self.edits.push((token.end, text.to_owned()));
        }
    }

    fn matching_paren(&self, open: usize) -> Option<usize> {
        matching_paren(self.tokens, open)
    }

    fn rewrite_range(&mut self, start: usize, end: usize) {
        let mut index = start;
        while index < end {
            if self.is_word(index, "FROM") {
                let next = self.parse_from_list(index + 1, end);
                if next > index + 1 {
                    index = next;
                    continue;
                }
            } else if self.is_symbol(index, '(')
                && let Some(close) = self.matching_paren(index)
            {
                if close < end {
                    self.rewrite_range(index + 1, close);
                }
                index = close + 1;
                continue;
            }
            index += 1;
        }
    }

    fn parse_from_list(&mut self, start: usize, end: usize) -> usize {
        let mut position = start;
        loop {
            let next = self.parse_table_with_joins(position, end);
            if next <= position {
                break;
            }
            position = next;
            if self.is_symbol(position, ',') {
                position += 1;
                continue;
            }
            break;
        }
        position
    }

    fn parse_table_with_joins(&mut self, start: usize, end: usize) -> usize {
        let Some((operand, mut position)) = self.parse_relation(start, end) else {
            return start;
        };
        let edits_before = self.edits.len();
        let mut operands = vec![operand];
        let mut pending = 0_usize;

        loop {
            if let Some((kind, after)) = self.join_operator_at(position) {
                let Some((right, next)) = self.parse_relation(after, end) else {
                    break;
                };
                position = next;
                match kind {
                    JoinKind::Immediate => {
                        let left = operands.pop().expect("relation is on the stack");
                        operands.push(Operand {
                            start: left.start,
                            end: right.end,
                            joined: true,
                        });
                    }
                    JoinKind::Constrained => {
                        pending += 1;
                        operands.push(right);
                    }
                }
                continue;
            }
            if self.is_word(position, "ON") {
                if pending == 0 {
                    break;
                }
                pending -= 1;
                let right = operands.pop().expect("right relation");
                let left = operands.pop().expect("left relation");
                if right.joined {
                    self.insert(right.start, "(");
                    self.insert_end(right.end.saturating_sub(1), ")");
                }
                let expression_start = position + 1;
                let expression_end = self.expression_end(expression_start, end);
                self.rewrite_range(expression_start, expression_end);
                position = expression_end;
                operands.push(Operand {
                    start: left.start,
                    end: position,
                    joined: true,
                });
                continue;
            }
            if self.is_word(position, "USING") {
                if pending == 0 {
                    break;
                }
                pending -= 1;
                let right = operands.pop().expect("right relation");
                let left = operands.pop().expect("left relation");
                if right.joined {
                    self.insert(right.start, "(");
                    self.insert_end(right.end.saturating_sub(1), ")");
                }
                position += 1;
                if self.is_symbol(position, '(')
                    && let Some(close) = self.matching_paren(position)
                {
                    position = close + 1;
                }
                operands.push(Operand {
                    start: left.start,
                    end: position,
                    joined: true,
                });
                continue;
            }
            break;
        }

        if pending > 0 {
            // A join without its constraint: not a form this pass understands.
            self.edits.truncate(edits_before);
            return start;
        }
        position
    }

    fn join_operator_at(&self, position: usize) -> Option<(JoinKind, usize)> {
        if self.is_word(position, "JOIN") {
            return Some((JoinKind::Constrained, position + 1));
        }
        if self.is_word(position, "CROSS") {
            if self.is_word(position + 1, "JOIN") {
                return Some((JoinKind::Immediate, position + 2));
            }
            if self.is_word(position + 1, "APPLY") {
                return Some((JoinKind::Immediate, position + 2));
            }
            return None;
        }
        if self.is_word(position, "OUTER") {
            if self.is_word(position + 1, "APPLY") {
                return Some((JoinKind::Immediate, position + 2));
            }
            return None;
        }
        if self.is_word(position, "INNER")
            || self.is_word(position, "LEFT")
            || self.is_word(position, "RIGHT")
            || self.is_word(position, "FULL")
        {
            let mut next = position + 1;
            if self.is_word(next, "OUTER") {
                next += 1;
            }
            if self.is_word(next, "JOIN") {
                return Some((JoinKind::Constrained, next + 1));
            }
        }
        None
    }

    fn parse_relation(&mut self, start: usize, end: usize) -> Option<(Operand, usize)> {
        if start >= end {
            return None;
        }
        let mut position = start;
        let first = self.tokens[start].kind.clone();
        match &first {
            Kind::Symbol('(') => {
                let close = self.matching_paren(start)?;
                if close >= end {
                    return None;
                }
                self.rewrite_range(start + 1, close);
                position = close + 1;
            }
            Kind::Word(_) | Kind::Quoted => {
                position += 1;
                while self.is_symbol(position, '.') {
                    if !matches!(
                        self.tokens.get(position + 1).map(|token| &token.kind),
                        Some(Kind::Word(_) | Kind::Quoted)
                    ) {
                        break;
                    }
                    position += 2;
                }
                if self.is_symbol(position, '(') {
                    let close = self.matching_paren(position)?;
                    if close >= end {
                        return None;
                    }
                    self.rewrite_range(position + 1, close);
                    position = close + 1;
                }
                if self.is_word(position, "WITH") && self.is_symbol(position + 1, '(') {
                    let close = self.matching_paren(position + 1)?;
                    position = close + 1;
                }
            }
            _ => return None,
        }
        position = self.skip_alias(position, end);
        // `table alias WITH (NOLOCK)`: a table hint may follow the alias too.
        if self.is_word(position, "WITH")
            && self.is_symbol(position + 1, '(')
            && let Some(close) = self.matching_paren(position + 1)
            && close < end
        {
            position = close + 1;
        }
        Some((
            Operand {
                start,
                end: position,
                joined: false,
            },
            position,
        ))
    }

    fn skip_alias(&self, position: usize, end: usize) -> usize {
        if position >= end {
            return position;
        }
        if self.is_word(position, "AS") {
            if matches!(
                self.tokens.get(position + 1).map(|token| &token.kind),
                Some(Kind::Word(_) | Kind::Quoted)
            ) {
                return position + 2;
            }
            return position;
        }
        if matches!(
            self.tokens.get(position).map(|token| &token.kind),
            Some(Kind::Word(_) | Kind::Quoted)
        ) && !self.is_reserved(position)
        {
            return position + 1;
        }
        position
    }

    fn is_reserved(&self, index: usize) -> bool {
        let Some(word) = self.word(index) else {
            return false;
        };
        const RESERVED: &[&str] = &[
            "FROM",
            "WHERE",
            "GROUP",
            "ORDER",
            "HAVING",
            "UNION",
            "EXCEPT",
            "INTERSECT",
            "FOR",
            "OPTION",
            "LIMIT",
            "OFFSET",
            "FETCH",
            "WINDOW",
            "ON",
            "USING",
            "JOIN",
            "INNER",
            "LEFT",
            "RIGHT",
            "FULL",
            "CROSS",
            "OUTER",
            "APPLY",
            "AS",
            "SELECT",
            "SET",
            "WHEN",
            "THEN",
            "ELSE",
            "END",
            "AND",
            "OR",
            "NOT",
            "IS",
            "NULL",
            "IN",
            "BETWEEN",
            "LIKE",
            "EXISTS",
        ];
        RESERVED
            .iter()
            .any(|reserved| reserved.eq_ignore_ascii_case(word))
            || self.join_operator_at(index).is_some()
    }

    fn expression_end(&self, start: usize, end: usize) -> usize {
        let mut depth = 0_i32;
        let mut index = start;
        while index < end {
            let token = &self.tokens[index];
            match token.symbol() {
                Some('(') => depth += 1,
                Some(')') => {
                    if depth == 0 {
                        return index;
                    }
                    depth -= 1;
                }
                Some(';') | Some(',') if depth == 0 => return index,
                _ => {
                    if depth == 0 {
                        if self.is_word(index, "ON") || self.is_word(index, "USING") {
                            return index;
                        }
                        if self.join_operator_at(index).is_some() {
                            return index;
                        }
                        if let Some(word) = self.word(index)
                            && matches!(
                                word.to_uppercase().as_str(),
                                "WHERE"
                                    | "GROUP"
                                    | "ORDER"
                                    | "HAVING"
                                    | "UNION"
                                    | "EXCEPT"
                                    | "INTERSECT"
                                    | "FOR"
                                    | "OPTION"
                                    | "LIMIT"
                                    | "OFFSET"
                                    | "FETCH"
                                    | "WINDOW"
                            )
                        {
                            return index;
                        }
                    }
                }
            }
            index += 1;
        }
        end
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rewritten(sql: &str) -> String {
        rewrite(sql).unwrap_or_else(|| sql.to_owned())
    }

    #[test]
    fn parenthesizes_a_delayed_inner_join() {
        let sql = "SELECT * FROM a LEFT JOIN b INNER JOIN c ON b.id = c.id ON a.id = b.id";
        assert_eq!(
            rewritten(sql),
            "SELECT * FROM a LEFT JOIN (b INNER JOIN c ON b.id = c.id) ON a.id = b.id"
        );
    }

    #[test]
    fn parenthesizes_past_table_hints_after_an_alias() {
        let sql = rewritten(
            "SELECT * FROM a x WITH (NOLOCK) LEFT JOIN b WITH (NOLOCK) INNER JOIN c y WITH (NOLOCK) ON b.id = y.id ON x.id = b.id",
        );
        assert!(
            sql.contains(
                "LEFT JOIN (b WITH (NOLOCK) INNER JOIN c y WITH (NOLOCK) ON b.id = y.id) ON"
            ),
            "{sql}"
        );
    }

    #[test]
    fn leaves_left_associative_joins_alone() {
        let sql = "SELECT * FROM a JOIN b ON a.id = b.id JOIN c ON b.id = c.id";
        assert_eq!(rewrite(sql), None);
    }

    #[test]
    fn parenthesizes_inside_derived_tables() {
        let sql = "SELECT * FROM (SELECT * FROM a JOIN b JOIN c ON b.id = c.id ON a.id = b.id) x";
        let output = rewritten(sql);
        assert!(output.contains("(b JOIN c ON b.id = c.id) ON a.id = b.id"));
    }

    #[test]
    fn keeps_on_expressions_untouched() {
        let sql = "SELECT * FROM a JOIN b INNER JOIN c ON LEFT(b.code, 2) = c.code ON a.id = b.id";
        let output = rewritten(sql);
        assert!(output.contains("LEFT(b.code, 2)"));
        assert!(output.contains("(b INNER JOIN c"));
    }

    #[test]
    fn parenthesizes_set_branches_that_order_individually() {
        let sql = "SELECT * FROM ( SELECT TOP 1 a FROM t ORDER BY a \
                   UNION SELECT TOP 1 a FROM u ORDER BY a ) x";
        assert_eq!(
            rewritten(sql),
            "SELECT * FROM ( (SELECT TOP 1 a FROM t ORDER BY a) \
             UNION (SELECT TOP 1 a FROM u ORDER BY a) ) x"
        );
    }

    #[test]
    fn leaves_a_whole_union_order_by_alone() {
        // The single `ORDER BY` belongs to the union, not to the last branch.
        let sql = "SELECT * FROM ( SELECT a FROM t UNION SELECT a FROM u ORDER BY a ) x";
        assert_eq!(rewrite(sql), None);
        let sql = "SELECT a FROM t UNION SELECT a FROM u ORDER BY a";
        assert_eq!(rewrite(sql), None);
    }

    #[test]
    fn combines_both_rewrites() {
        let sql = "SELECT * FROM ( SELECT TOP 1 a FROM t JOIN u ON u.id = t.id \
                   ORDER BY a UNION SELECT TOP 1 a FROM v ORDER BY a ) x";
        let output = rewritten(sql);
        assert!(output.contains("(SELECT TOP 1 a FROM"), "{output}");
        assert!(
            output.contains(") UNION (SELECT TOP 1 a FROM v ORDER BY a)"),
            "{output}"
        );
    }

    #[test]
    fn recognises_static_method_calls() {
        assert!(has_static_method_call(
            "SELECT geography::Point(1, 2, 4326).STDistance(geography::Point(1, 2, 4326))"
        ));
        assert!(!has_static_method_call("SELECT 'a::b(' FROM t"));
        assert!(!has_static_method_call("SELECT a FROM t"));
    }
}
