use crate::sql::SqlError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    End,
    Word,
    QuotedName,
    String,
    Integer,
    Decimal,
    Double,
    Parameter,
    Symbol,
}

#[derive(Debug, Clone)]
pub struct Token {
    pub kind: TokenKind,
    pub text: String,
    pub line: usize,
    pub col: usize,
}

impl Token {
    pub fn is_word(&self, kw: &str) -> bool {
        self.kind == TokenKind::Word && self.text.eq_ignore_ascii_case(kw)
    }

    pub fn is_sym(&self, sym: &str) -> bool {
        self.kind == TokenKind::Symbol && self.text == sym
    }
}

/// Reserved SQL keywords that require quoting when used as an identifier (PLAN-045 §8).
pub fn is_reserved(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "ALL"
            | "ANALYSE"
            | "ANALYZE"
            | "AND"
            | "ANY"
            | "ARRAY"
            | "AS"
            | "ASC"
            | "ASYMMETRIC"
            | "AUTHORIZATION"
            | "BINARY"
            | "BOTH"
            | "CASE"
            | "CAST"
            | "CHECK"
            | "COLLATE"
            | "COLLATION"
            | "COLUMN"
            | "CONCURRENTLY"
            | "CONSTRAINT"
            | "CREATE"
            | "CROSS"
            | "CURRENT_CATALOG"
            | "CURRENT_DATE"
            | "CURRENT_ROLE"
            | "CURRENT_SCHEMA"
            | "CURRENT_TIME"
            | "CURRENT_TIMESTAMP"
            | "CURRENT_USER"
            | "DEFAULT"
            | "DEFERRABLE"
            | "DESC"
            | "DISTINCT"
            | "DO"
            | "ELSE"
            | "END"
            | "EXCEPT"
            | "FALSE"
            | "FETCH"
            | "FOR"
            | "FOREIGN"
            | "FREEZE"
            | "FROM"
            | "FULL"
            | "GRANT"
            | "GROUP"
            | "HAVING"
            | "ILIKE"
            | "IN"
            | "INITIALLY"
            | "INNER"
            | "INTERSECT"
            | "INTO"
            | "IS"
            | "ISNULL"
            | "JOIN"
            | "LATERAL"
            | "LEADING"
            | "LEFT"
            | "LIKE"
            | "LIMIT"
            | "LOCALTIME"
            | "LOCALTIMESTAMP"
            | "NATURAL"
            | "NOT"
            | "NOTNULL"
            | "NULL"
            | "OFFSET"
            | "ON"
            | "ONLY"
            | "OR"
            | "ORDER"
            | "OUTER"
            | "OVERLAPS"
            | "PLACING"
            | "PRIMARY"
            | "REFERENCES"
            | "RETURNING"
            | "RIGHT"
            | "SELECT"
            | "SESSION_USER"
            | "SIMILAR"
            | "SOME"
            | "SYMMETRIC"
            | "TABLE"
            | "TABLESAMPLE"
            | "THEN"
            | "TO"
            | "TRAILING"
            | "TRUE"
            | "UNION"
            | "UNIQUE"
            | "USER"
            | "USING"
            | "VARIADIC"
            | "VERBOSE"
            | "WHEN"
            | "WHERE"
            | "WINDOW"
            | "WITH"
    )
}

pub fn tokenize(sql: &str) -> Result<Vec<Token>, SqlError> {
    let bytes = sql.as_bytes();
    let mut tokens: Vec<Token> = Vec::new();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut line_start = 0usize;

    loop {
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'\n' {
                i += 1;
                line += 1;
                line_start = i;
            } else if b.is_ascii_whitespace() {
                i += 1;
            } else if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                let sl = line;
                let sc = i - line_start + 1;
                i += 2;
                let mut closed = false;
                while i + 1 < bytes.len() {
                    if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    if bytes[i] == b'\n' {
                        line += 1;
                        line_start = i + 1;
                    }
                    i += 1;
                }
                if !closed {
                    return Err(SqlError::syntax("a comment isn't closed", sl, sc));
                }
            } else {
                break;
            }
        }

        let col = i - line_start + 1;
        if i >= bytes.len() {
            tokens.push(Token {
                kind: TokenKind::End,
                text: String::new(),
                line,
                col,
            });
            return Ok(tokens);
        }

        let b = bytes[i];

        // Single-quoted string literal
        if b == b'\'' {
            let sl = line;
            let sc = col;
            i += 1;
            let mut s = String::new();
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        s.push('\'');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                let ch = sql[i..].chars().next().unwrap();
                if ch == '\n' {
                    line += 1;
                    line_start = i + 1;
                }
                s.push(ch);
                i += ch.len_utf8();
            }
            if !closed {
                return Err(SqlError::syntax("unterminated string literal", sl, sc));
            }
            tokens.push(Token {
                kind: TokenKind::String,
                text: s,
                line: sl,
                col: sc,
            });
            continue;
        }

        // Double-quoted identifier
        if b == b'"' {
            let sl = line;
            let sc = col;
            i += 1;
            let mut s = String::new();
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        s.push('"');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                let ch = sql[i..].chars().next().unwrap();
                s.push(ch);
                i += ch.len_utf8();
            }
            if !closed {
                return Err(SqlError::syntax("unterminated quoted identifier", sl, sc));
            }
            tokens.push(Token {
                kind: TokenKind::QuotedName,
                text: s,
                line: sl,
                col: sc,
            });
            continue;
        }

        // Bracketed identifier [Name] vs subscript [
        if b == b'[' {
            let is_subscript = tokens.last().is_some_and(|prev| {
                matches!(prev.kind, TokenKind::QuotedName | TokenKind::Parameter)
                    || (prev.kind == TokenKind::Word && !is_reserved(&prev.text))
                    || prev.is_sym(")")
                    || prev.is_sym("]")
            });
            if is_subscript {
                i += 1;
                tokens.push(Token {
                    kind: TokenKind::Symbol,
                    text: "[".to_string(),
                    line,
                    col,
                });
                continue;
            }
            let sl = line;
            let sc = col;
            i += 1;
            let mut s = String::new();
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b']' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b']' {
                        s.push(']');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                let ch = sql[i..].chars().next().unwrap();
                s.push(ch);
                i += ch.len_utf8();
            }
            if !closed {
                return Err(SqlError::syntax("unterminated bracketed identifier", sl, sc));
            }
            tokens.push(Token {
                kind: TokenKind::QuotedName,
                text: s,
                line: sl,
                col: sc,
            });
            continue;
        }

        // Parameter: ? or @name
        if b == b'?' {
            i += 1;
            tokens.push(Token {
                kind: TokenKind::Parameter,
                text: String::new(),
                line,
                col,
            });
            continue;
        }
        if b == b'@' {
            i += 1;
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if i == start {
                return Err(SqlError::syntax("expected parameter name after '@'", line, col));
            }
            tokens.push(Token {
                kind: TokenKind::Parameter,
                text: sql[start..i].to_string(),
                line,
                col,
            });
            continue;
        }

        // Number literal
        if b.is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let mut has_dot = false;
            let mut has_exp = false;
            if i < bytes.len()
                && bytes[i] == b'.'
                && i + 1 < bytes.len()
                && bytes[i + 1].is_ascii_digit()
            {
                has_dot = true;
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
                has_exp = true;
                i += 1;
                if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
                    i += 1;
                }
                let exp_start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i == exp_start {
                    return Err(SqlError::syntax("invalid exponent in number literal", line, col));
                }
            }
            let text = sql[start..i].to_string();
            let kind = if has_exp {
                TokenKind::Double
            } else if has_dot {
                TokenKind::Decimal
            } else {
                TokenKind::Integer
            };
            tokens.push(Token {
                kind,
                text,
                line,
                col,
            });
            continue;
        }

        // Word (identifier or keyword)
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Word,
                text: sql[start..i].to_string(),
                line,
                col,
            });
            continue;
        }

        // Two-char symbols
        if i + 1 < bytes.len() {
            let pair = &sql[i..i + 2];
            if matches!(pair, "<>" | "!=" | "<=" | ">=" | "||") {
                i += 2;
                tokens.push(Token {
                    kind: TokenKind::Symbol,
                    text: pair.to_string(),
                    line,
                    col,
                });
                continue;
            }
        }

        // Single-char symbols
        if matches!(
            b,
            b'=' | b'<' | b'>' | b'+' | b'-' | b'*' | b'/' | b'%' | b'(' | b')' | b',' | b'.' | b';' | b']'
        ) {
            i += 1;
            tokens.push(Token {
                kind: TokenKind::Symbol,
                text: (b as char).to_string(),
                line,
                col,
            });
            continue;
        }

        return Err(SqlError::syntax(
            format!("unexpected character '{}'", sql[i..].chars().next().unwrap()),
            line,
            col,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds_and_texts(sql: &str) -> Vec<(TokenKind, String)> {
        tokenize(sql)
            .unwrap()
            .into_iter()
            .filter(|t| t.kind != TokenKind::End)
            .map(|t| (t.kind, t.text))
            .collect()
    }

    #[test]
    fn parameter_followed_by_bracket_lexes_as_subscript() {
        assert_eq!(
            kinds_and_texts("SELECT ?['key'] AS alias FROM T"),
            vec![
                (TokenKind::Word, "SELECT".to_string()),
                (TokenKind::Parameter, String::new()),
                (TokenKind::Symbol, "[".to_string()),
                (TokenKind::String, "key".to_string()),
                (TokenKind::Symbol, "]".to_string()),
                (TokenKind::Word, "AS".to_string()),
                (TokenKind::Word, "alias".to_string()),
                (TokenKind::Word, "FROM".to_string()),
                (TokenKind::Word, "T".to_string()),
            ]
        );

        assert_eq!(
            kinds_and_texts("SELECT @m['key'] FROM T"),
            vec![
                (TokenKind::Word, "SELECT".to_string()),
                (TokenKind::Parameter, "m".to_string()),
                (TokenKind::Symbol, "[".to_string()),
                (TokenKind::String, "key".to_string()),
                (TokenKind::Symbol, "]".to_string()),
                (TokenKind::Word, "FROM".to_string()),
                (TokenKind::Word, "T".to_string()),
            ]
        );
    }

    #[test]
    fn bracketed_identifiers_and_column_subscripts_remain_intact() {
        assert_eq!(
            kinds_and_texts("SELECT [Order], Props['color'] AS [My Color] FROM [Table]"),
            vec![
                (TokenKind::Word, "SELECT".to_string()),
                (TokenKind::QuotedName, "Order".to_string()),
                (TokenKind::Symbol, ",".to_string()),
                (TokenKind::Word, "Props".to_string()),
                (TokenKind::Symbol, "[".to_string()),
                (TokenKind::String, "color".to_string()),
                (TokenKind::Symbol, "]".to_string()),
                (TokenKind::Word, "AS".to_string()),
                (TokenKind::QuotedName, "My Color".to_string()),
                (TokenKind::Word, "FROM".to_string()),
                (TokenKind::QuotedName, "Table".to_string()),
            ]
        );
    }
}
