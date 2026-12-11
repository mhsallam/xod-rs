use crate::sql::ast::*;
use crate::sql::lexer::{is_reserved, tokenize, Token, TokenKind};
use crate::sql::types::SqlType;
use crate::sql::SqlError;

pub fn parse_query(sql: &str) -> Result<Query, SqlError> {
    let tokens = tokenize(sql)?;
    let mut p = Parser {
        tokens,
        pos: 0,
        pos_params: 0,
    };
    let explain = if p.peek().is_word("EXPLAIN") {
        p.advance();
        true
    } else {
        false
    };
    let mut q = p.parse_select()?;
    q.explain = explain;
    q.positional_param_count = p.pos_params;
    if p.peek().is_sym(";") {
        p.advance();
    }
    if p.peek().kind != TokenKind::End {
        let t = p.peek();
        return Err(SqlError::syntax(
            format!("unexpected token '{}'", t.text),
            t.line,
            t.col,
        ));
    }
    Ok(q)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    pos_params: usize,
}

impl Parser {
    fn peek(&self) -> &Token {
        &self.tokens[self.pos]
    }

    fn peek_next(&self) -> Option<&Token> {
        self.tokens.get(self.pos + 1)
    }

    fn advance(&mut self) -> Token {
        let t = self.tokens[self.pos].clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        t
    }

    fn err(&self, msg: impl Into<String>) -> SqlError {
        let t = self.peek();
        SqlError::syntax(msg, t.line, t.col)
    }

    fn expect_word(&mut self, kw: &str) -> Result<(), SqlError> {
        if self.peek().is_word(kw) {
            self.advance();
            Ok(())
        } else {
            Err(self.err(format!("expected {kw}")))
        }
    }

    fn expect_sym(&mut self, sym: &str) -> Result<(), SqlError> {
        if self.peek().is_sym(sym) {
            self.advance();
            Ok(())
        } else {
            Err(self.err(format!("expected '{sym}'")))
        }
    }

    fn parse_name(&mut self) -> Result<String, SqlError> {
        let t = self.peek().clone();
        match t.kind {
            TokenKind::QuotedName => {
                self.advance();
                Ok(t.text)
            }
            TokenKind::Word if !is_reserved(&t.text) => {
                self.advance();
                Ok(t.text)
            }
            TokenKind::Word => Err(SqlError::syntax(
                format!("'{}' is a reserved word; quote it", t.text),
                t.line,
                t.col,
            )),
            _ => Err(self.err("expected identifier")),
        }
    }

    /// After a `.`, any word (even a reserved keyword like `Order`) is allowed as a name.
    fn parse_member_name(&mut self) -> Result<String, SqlError> {
        let t = self.peek().clone();
        match t.kind {
            TokenKind::QuotedName | TokenKind::Word => {
                self.advance();
                Ok(t.text)
            }
            _ => Err(self.err("expected member name after '.'")),
        }
    }

    fn parse_optional_alias(&mut self) -> Result<Option<String>, SqlError> {
        if self.peek().is_word("AS") {
            self.advance();
            return Ok(Some(self.parse_name()?));
        }
        let t = self.peek();
        if t.kind == TokenKind::QuotedName || (t.kind == TokenKind::Word && !is_reserved(&t.text)) {
            return Ok(Some(self.parse_name()?));
        }
        Ok(None)
    }

    fn parse_select(&mut self) -> Result<Query, SqlError> {
        self.expect_word("SELECT")?;
        let distinct = if self.peek().is_word("DISTINCT") {
            self.advance();
            true
        } else {
            if self.peek().is_word("ALL") {
                self.advance();
            }
            false
        };

        let mut items = Vec::new();
        loop {
            items.push(self.parse_select_item()?);
            if self.peek().is_sym(",") {
                self.advance();
            } else {
                break;
            }
        }

        self.expect_word("FROM")?;
        let from = self.parse_from_source()?;

        let mut joins = Vec::new();
        loop {
            let kind = if self.peek().is_word("JOIN") {
                self.advance();
                JoinKind::Inner
            } else if self.peek().is_word("INNER") {
                self.advance();
                self.expect_word("JOIN")?;
                JoinKind::Inner
            } else if self.peek().is_word("LEFT") {
                self.advance();
                if self.peek().is_word("OUTER") {
                    self.advance();
                }
                self.expect_word("JOIN")?;
                JoinKind::Left
            } else if self.peek().is_word("CROSS") {
                self.advance();
                self.expect_word("JOIN")?;
                JoinKind::Cross
            } else {
                break;
            };

            let source = self.parse_from_source()?;
            let on = match (&kind, &source) {
                (JoinKind::Cross, _) => None,
                (_, FromSource::Collection { .. }) => {
                    if self.peek().is_word("ON") {
                        self.advance();
                        Some(self.parse_expr()?)
                    } else {
                        None
                    }
                }
                _ => {
                    self.expect_word("ON")?;
                    Some(self.parse_expr()?)
                }
            };
            joins.push(Join { kind, source, on });
        }

        let where_clause = if self.peek().is_word("WHERE") {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };

        let mut group_by = Vec::new();
        if self.peek().is_word("GROUP") {
            self.advance();
            self.expect_word("BY")?;
            loop {
                group_by.push(self.parse_expr()?);
                if self.peek().is_sym(",") {
                    self.advance();
                } else {
                    break;
                }
            }
        }

        let having = if self.peek().is_word("HAVING") {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };

        let mut order_by = Vec::new();
        if self.peek().is_word("ORDER") {
            self.advance();
            self.expect_word("BY")?;
            loop {
                let expr = self.parse_expr()?;
                let mut desc = false;
                if self.peek().is_word("ASC") {
                    self.advance();
                } else if self.peek().is_word("DESC") {
                    self.advance();
                    desc = true;
                }
                let mut nulls_first = None;
                if self.peek().is_word("NULLS") {
                    self.advance();
                    if self.peek().is_word("FIRST") {
                        self.advance();
                        nulls_first = Some(true);
                    } else if self.peek().is_word("LAST") {
                        self.advance();
                        nulls_first = Some(false);
                    } else {
                        return Err(self.err("expected FIRST or LAST after NULLS"));
                    }
                }
                order_by.push(OrderItem {
                    expr,
                    desc,
                    nulls_first,
                });
                if self.peek().is_sym(",") {
                    self.advance();
                } else {
                    break;
                }
            }
        }

        let limit = if self.peek().is_word("LIMIT") {
            self.advance();
            Some(self.parse_nonneg_usize()?)
        } else {
            None
        };

        let offset = if self.peek().is_word("OFFSET") {
            self.advance();
            Some(self.parse_nonneg_usize()?)
        } else {
            None
        };

        Ok(Query {
            explain: false,
            distinct,
            items,
            from,
            joins,
            where_clause,
            group_by,
            having,
            order_by,
            limit,
            offset,
            positional_param_count: 0,
        })
    }

    fn parse_nonneg_usize(&mut self) -> Result<usize, SqlError> {
        let t = self.peek().clone();
        if t.kind != TokenKind::Integer {
            return Err(self.err("expected non-negative integer"));
        }
        self.advance();
        t.text
            .parse::<usize>()
            .map_err(|_| SqlError::syntax("integer out of range", t.line, t.col))
    }

    fn parse_select_item(&mut self) -> Result<SelectItem, SqlError> {
        if self.peek().is_sym("*") {
            self.advance();
            return Ok(SelectItem::Wildcard);
        }
        if matches!(self.peek().kind, TokenKind::Word | TokenKind::QuotedName)
            && self.peek_next().is_some_and(|t| t.is_sym("."))
            && self.tokens.get(self.pos + 2).is_some_and(|t| t.is_sym("*"))
        {
            let qual = self.parse_name()?;
            self.advance(); // .
            self.advance(); // *
            return Ok(SelectItem::QualifiedWildcard(qual));
        }
        let expr = self.parse_expr()?;
        let alias = self.parse_optional_alias()?;
        Ok(SelectItem::Expr { expr, alias })
    }

    fn parse_from_source(&mut self) -> Result<FromSource, SqlError> {
        if self.peek().is_sym("(") {
            self.advance();
            let q = self.parse_select()?;
            self.expect_sym(")")?;
            if self.peek().is_word("AS") {
                self.advance();
            }
            let alias = self.parse_name()?;
            return Ok(FromSource::Subquery {
                query: Box::new(q),
                alias,
            });
        }
        let first = self.parse_name()?;
        if self.peek().is_sym(".") {
            self.advance();
            let collection = self.parse_member_name()?;
            let alias = self.parse_optional_alias()?;
            return Ok(FromSource::Collection {
                qualifier: first,
                collection,
                alias,
            });
        }
        let alias = self.parse_optional_alias()?;
        Ok(FromSource::Table { name: first, alias })
    }

    fn parse_expr(&mut self) -> Result<Expr, SqlError> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> Result<Expr, SqlError> {
        let mut left = self.parse_and()?;
        while self.peek().is_word("OR") {
            self.advance();
            let right = self.parse_and()?;
            left = Expr::Binary {
                op: BinOp::Or,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr, SqlError> {
        let mut left = self.parse_not()?;
        while self.peek().is_word("AND") {
            self.advance();
            let right = self.parse_not()?;
            left = Expr::Binary {
                op: BinOp::And,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<Expr, SqlError> {
        if self.peek().is_word("NOT") {
            self.advance();
            if self.peek().is_word("EXISTS") {
                self.advance();
                self.expect_sym("(")?;
                let sub = self.parse_select()?;
                self.expect_sym(")")?;
                return Ok(Expr::Exists {
                    subquery: Box::new(sub),
                    negated: true,
                });
            }
            let inner = self.parse_not()?;
            return Ok(Expr::Unary {
                op: UnOp::Not,
                expr: Box::new(inner),
            });
        }
        self.parse_comparison()
    }

    fn parse_comparison(&mut self) -> Result<Expr, SqlError> {
        let mut left = self.parse_additive()?;

        // IS [NOT] NULL / TRUE / FALSE
        if self.peek().is_word("IS") {
            self.advance();
            let negated = if self.peek().is_word("NOT") {
                self.advance();
                true
            } else {
                false
            };
            if self.peek().is_word("NULL") {
                self.advance();
                return Ok(Expr::IsNull {
                    expr: Box::new(left),
                    negated,
                });
            }
            if self.peek().is_word("TRUE") {
                self.advance();
                return Ok(Expr::IsBool {
                    expr: Box::new(left),
                    expected: true,
                    negated,
                });
            }
            if self.peek().is_word("FALSE") {
                self.advance();
                return Ok(Expr::IsBool {
                    expr: Box::new(left),
                    expected: false,
                    negated,
                });
            }
            return Err(self.err("expected NULL, TRUE, or FALSE after IS"));
        }

        // [NOT] BETWEEN / IN / LIKE / ILIKE
        let mut negated = false;
        if self.peek().is_word("NOT") {
            if let Some(next) = self.peek_next() {
                if next.is_word("BETWEEN")
                    || next.is_word("IN")
                    || next.is_word("LIKE")
                    || next.is_word("ILIKE")
                {
                    self.advance();
                    negated = true;
                }
            }
        }

        if self.peek().is_word("BETWEEN") {
            self.advance();
            let low = self.parse_additive()?;
            self.expect_word("AND")?;
            let high = self.parse_additive()?;
            return Ok(Expr::Between {
                expr: Box::new(left),
                low: Box::new(low),
                high: Box::new(high),
                negated,
            });
        }

        if self.peek().is_word("IN") {
            self.advance();
            self.expect_sym("(")?;
            if self.peek().is_word("SELECT") {
                let sub = self.parse_select()?;
                self.expect_sym(")")?;
                return Ok(Expr::InSubquery {
                    expr: Box::new(left),
                    subquery: Box::new(sub),
                    negated,
                });
            }
            let mut list = Vec::new();
            loop {
                list.push(self.parse_expr()?);
                if self.peek().is_sym(",") {
                    self.advance();
                } else {
                    break;
                }
            }
            self.expect_sym(")")?;
            return Ok(Expr::InList {
                expr: Box::new(left),
                list,
                negated,
            });
        }

        if self.peek().is_word("LIKE") || self.peek().is_word("ILIKE") {
            let case_insensitive = self.peek().is_word("ILIKE");
            self.advance();
            let pattern = self.parse_additive()?;
            let escape = if self.peek().is_word("ESCAPE") {
                self.advance();
                Some(Box::new(self.parse_additive()?))
            } else {
                None
            };
            return Ok(Expr::Like {
                expr: Box::new(left),
                pattern: Box::new(pattern),
                escape,
                case_insensitive,
                negated,
            });
        }

        // Standard comparison operators (with optional ANY(array))
        let op = match self.peek().text.as_str() {
            "=" if self.peek().kind == TokenKind::Symbol => Some(BinOp::Eq),
            "<>" | "!=" if self.peek().kind == TokenKind::Symbol => Some(BinOp::Ne),
            "<" if self.peek().kind == TokenKind::Symbol => Some(BinOp::Lt),
            "<=" if self.peek().kind == TokenKind::Symbol => Some(BinOp::Le),
            ">" if self.peek().kind == TokenKind::Symbol => Some(BinOp::Gt),
            ">=" if self.peek().kind == TokenKind::Symbol => Some(BinOp::Ge),
            _ => None,
        };
        if let Some(op) = op {
            self.advance();
            if self.peek().is_word("ANY") || self.peek().is_word("SOME") {
                self.advance();
                self.expect_sym("(")?;
                let arr = self.parse_expr()?;
                self.expect_sym(")")?;
                return Ok(Expr::AnyArray {
                    op,
                    left: Box::new(left),
                    array: Box::new(arr),
                });
            }
            let right = self.parse_additive()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }

        Ok(left)
    }

    fn parse_additive(&mut self) -> Result<Expr, SqlError> {
        let mut left = self.parse_multiplicative()?;
        loop {
            let op = if self.peek().is_sym("+") {
                BinOp::Add
            } else if self.peek().is_sym("-") {
                BinOp::Sub
            } else if self.peek().is_sym("||") {
                BinOp::Concat
            } else {
                break;
            };
            self.advance();
            let right = self.parse_multiplicative()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> Result<Expr, SqlError> {
        let mut left = self.parse_unary()?;
        loop {
            let op = if self.peek().is_sym("*") {
                BinOp::Mul
            } else if self.peek().is_sym("/") {
                BinOp::Div
            } else if self.peek().is_sym("%") {
                BinOp::Mod
            } else {
                break;
            };
            self.advance();
            let right = self.parse_unary()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr, SqlError> {
        if self.peek().is_sym("-") {
            self.advance();
            let inner = self.parse_unary()?;
            return Ok(Expr::Unary {
                op: UnOp::Neg,
                expr: Box::new(inner),
            });
        }
        if self.peek().is_sym("+") {
            self.advance();
            let inner = self.parse_unary()?;
            return Ok(Expr::Unary {
                op: UnOp::Pos,
                expr: Box::new(inner),
            });
        }
        self.parse_postfix()
    }

    fn parse_postfix(&mut self) -> Result<Expr, SqlError> {
        let mut expr = self.parse_primary()?;
        loop {
            if self.peek().is_sym("[") {
                self.advance();
                let key = self.parse_expr()?;
                self.expect_sym("]")?;
                expr = Expr::Subscript {
                    target: Box::new(expr),
                    key: Box::new(key),
                };
            } else if self.peek().is_sym(".") {
                self.advance();
                let member = self.parse_member_name()?;
                if let Expr::Path(ref mut parts) = expr {
                    parts.push(member);
                } else {
                    return Err(self.err("unexpected '.' after expression"));
                }
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr, SqlError> {
        let t = self.peek().clone();
        match t.kind {
            TokenKind::Integer => {
                self.advance();
                Ok(Expr::Integer(t.text))
            }
            TokenKind::Decimal => {
                self.advance();
                Ok(Expr::Decimal(t.text))
            }
            TokenKind::Double => {
                self.advance();
                Ok(Expr::Double(t.text))
            }
            TokenKind::String => {
                self.advance();
                Ok(Expr::String(t.text))
            }
            TokenKind::Parameter => {
                self.advance();
                if t.text.is_empty() {
                    let idx = self.pos_params;
                    self.pos_params += 1;
                    Ok(Expr::Parameter {
                        name: None,
                        pos_index: idx,
                    })
                } else {
                    Ok(Expr::Parameter {
                        name: Some(t.text),
                        pos_index: 0,
                    })
                }
            }
            TokenKind::QuotedName => {
                self.advance();
                Ok(Expr::Path(vec![t.text]))
            }
            TokenKind::Symbol if t.text == "(" => {
                self.advance();
                if self.peek().is_word("SELECT") {
                    let sub = self.parse_select()?;
                    self.expect_sym(")")?;
                    return Ok(Expr::Subquery(Box::new(sub)));
                }
                let inner = self.parse_expr()?;
                self.expect_sym(")")?;
                Ok(inner)
            }
            TokenKind::Word => {
                let upper = t.text.to_ascii_uppercase();
                match upper.as_str() {
                    "NULL" => {
                        self.advance();
                        Ok(Expr::Null)
                    }
                    "TRUE" => {
                        self.advance();
                        Ok(Expr::Bool(true))
                    }
                    "FALSE" => {
                        self.advance();
                        Ok(Expr::Bool(false))
                    }
                    "CURRENT_DATE" | "CURRENT_TIMESTAMP" => {
                        self.advance();
                        Ok(Expr::Call {
                            name: upper,
                            distinct: false,
                            star: false,
                            args: Vec::new(),
                        })
                    }
                    "EXISTS" => {
                        self.advance();
                        self.expect_sym("(")?;
                        let sub = self.parse_select()?;
                        self.expect_sym(")")?;
                        Ok(Expr::Exists {
                            subquery: Box::new(sub),
                            negated: false,
                        })
                    }
                    "CASE" => self.parse_case(),
                    "CAST" => self.parse_cast(),
                    "EXTRACT" => self.parse_extract(),
                    "POSITION" => self.parse_position(),
                    "TRIM" if self.peek_next().is_some_and(|n| n.is_sym("(")) => self.parse_trim(),
                    "DATE" | "TIME" | "TIMESTAMP" | "TIMESTAMPTZ" | "INTERVAL" | "UUID"
                        if self
                            .peek_next()
                            .is_some_and(|n| n.kind == TokenKind::String) =>
                    {
                        self.advance();
                        let lit = self.advance();
                        let ty = SqlType::from_type_name(&upper).unwrap();
                        Ok(Expr::TypedLiteral { ty, text: lit.text })
                    }
                    _ => {
                        // Function call if followed by '('
                        if self.peek_next().is_some_and(|n| n.is_sym("(")) {
                            self.parse_call()
                        } else if !is_reserved(&t.text) {
                            self.advance();
                            Ok(Expr::Path(vec![t.text]))
                        } else {
                            Err(SqlError::syntax(
                                format!("unexpected keyword '{}'", t.text),
                                t.line,
                                t.col,
                            ))
                        }
                    }
                }
            }
            _ => Err(self.err(format!("unexpected token '{}'", t.text))),
        }
    }

    fn parse_case(&mut self) -> Result<Expr, SqlError> {
        self.expect_word("CASE")?;
        let operand = if !self.peek().is_word("WHEN") {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        let mut whens = Vec::new();
        while self.peek().is_word("WHEN") {
            self.advance();
            let cond = self.parse_expr()?;
            self.expect_word("THEN")?;
            let val = self.parse_expr()?;
            whens.push((cond, val));
        }
        if whens.is_empty() {
            return Err(self.err("CASE requires at least one WHEN"));
        }
        let else_expr = if self.peek().is_word("ELSE") {
            self.advance();
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        self.expect_word("END")?;
        Ok(Expr::Case {
            operand,
            whens,
            else_expr,
        })
    }

    fn parse_cast(&mut self) -> Result<Expr, SqlError> {
        self.expect_word("CAST")?;
        self.expect_sym("(")?;
        let expr = self.parse_expr()?;
        self.expect_word("AS")?;
        let type_tok = self.advance();
        let target = SqlType::from_type_name(&type_tok.text).ok_or_else(|| {
            SqlError::syntax(
                format!("unknown CAST target type '{}'", type_tok.text),
                type_tok.line,
                type_tok.col,
            )
        })?;
        self.expect_sym(")")?;
        Ok(Expr::Cast {
            expr: Box::new(expr),
            target,
        })
    }

    fn parse_extract(&mut self) -> Result<Expr, SqlError> {
        self.expect_word("EXTRACT")?;
        self.expect_sym("(")?;
        let part = self.parse_member_name()?.to_ascii_uppercase();
        self.expect_word("FROM")?;
        let expr = self.parse_expr()?;
        self.expect_sym(")")?;
        Ok(Expr::Call {
            name: "EXTRACT".to_string(),
            distinct: false,
            star: false,
            args: vec![Expr::String(part), expr],
        })
    }

    fn parse_position(&mut self) -> Result<Expr, SqlError> {
        self.expect_word("POSITION")?;
        self.expect_sym("(")?;
        let needle = self.parse_additive()?;
        self.expect_word("IN")?;
        let haystack = self.parse_expr()?;
        self.expect_sym(")")?;
        Ok(Expr::Call {
            name: "POSITION".to_string(),
            distinct: false,
            star: false,
            args: vec![needle, haystack],
        })
    }

    fn parse_trim(&mut self) -> Result<Expr, SqlError> {
        self.expect_word("TRIM")?;
        self.expect_sym("(")?;
        let mut side = "both".to_string();
        let has_side = if self.peek().is_word("LEADING") {
            self.advance();
            side = "leading".to_string();
            true
        } else if self.peek().is_word("TRAILING") {
            self.advance();
            side = "trailing".to_string();
            true
        } else if self.peek().is_word("BOTH") {
            self.advance();
            side = "both".to_string();
            true
        } else {
            false
        };

        if self.peek().is_word("FROM") {
            self.advance();
            let s = self.parse_expr()?;
            self.expect_sym(")")?;
            return Ok(Expr::Call {
                name: "TRIM".to_string(),
                distinct: false,
                star: false,
                args: vec![Expr::String(side), s],
            });
        }

        let first = self.parse_expr()?;
        if self.peek().is_word("FROM") {
            self.advance();
            let s = self.parse_expr()?;
            self.expect_sym(")")?;
            return Ok(Expr::Call {
                name: "TRIM".to_string(),
                distinct: false,
                star: false,
                args: vec![Expr::String(side), s, first],
            });
        }
        if has_side {
            return Err(self.err("expected FROM in TRIM"));
        }
        let mut args = vec![Expr::String(side), first];
        if self.peek().is_sym(",") {
            self.advance();
            args.push(self.parse_expr()?);
        }
        self.expect_sym(")")?;
        Ok(Expr::Call {
            name: "TRIM".to_string(),
            distinct: false,
            star: false,
            args,
        })
    }

    fn parse_call(&mut self) -> Result<Expr, SqlError> {
        let name = self.advance().text.to_ascii_uppercase();
        self.expect_sym("(")?;
        if self.peek().is_sym(")") {
            self.advance();
            return Ok(Expr::Call {
                name,
                distinct: false,
                star: false,
                args: Vec::new(),
            });
        }
        if self.peek().is_sym("*") {
            self.advance();
            self.expect_sym(")")?;
            return Ok(Expr::Call {
                name,
                distinct: false,
                star: true,
                args: Vec::new(),
            });
        }
        let distinct = if self.peek().is_word("DISTINCT") {
            self.advance();
            true
        } else {
            false
        };
        let mut args = Vec::new();
        loop {
            args.push(self.parse_expr()?);
            if self.peek().is_sym(",") {
                self.advance();
            } else {
                break;
            }
        }
        self.expect_sym(")")?;
        Ok(Expr::Call {
            name,
            distinct,
            star: false,
            args,
        })
    }
}
