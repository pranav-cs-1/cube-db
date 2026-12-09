//! Parser for the small SQL expression language used in model `sql:` fields.
//!
//! It supports literals, column/member references (`col`, `{CUBE}.col`, `{CUBE.col}`,
//! `{other_cube.col}`, `{measure}`), arithmetic (`+ - * / %`), comparisons
//! (`= != <> < <= > >=`), `AND`/`OR`/`NOT`, `IS [NOT] NULL`, `[NOT] IN (...)`,
//! `[NOT] LIKE/ILIKE`, `[NOT] BETWEEN ... AND ...` and parentheses.

use std::fmt;

use crate::error::{Error, Result};

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Num(f64),
    Str(String),
    Bool(bool),
    Null,
    Ref(Ref),
    Neg(Box<Expr>),
    Not(Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    IsNull(Box<Expr>, bool),
    InList(Box<Expr>, Vec<Expr>, bool),
    /// (operand, pattern, negated, case_insensitive)
    Like(Box<Expr>, String, bool, bool),
    Between(Box<Expr>, Box<Expr>, Box<Expr>, bool),
}

/// A reference to a column or member. `cube == None` means the cube that owns the expression.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Ref {
    pub cube: Option<String>,
    pub name: String,
}

impl fmt::Display for Ref {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.cube {
            Some(c) => write!(f, "{c}.{}", self.name),
            None => write!(f, "{}", self.name),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
}

impl BinOp {
    pub fn is_arithmetic(self) -> bool {
        matches!(self, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod)
    }
}

pub fn parse(src: &str) -> Result<Expr> {
    let tokens = tokenize(src)?;
    let mut p = Parser { tokens, pos: 0, src };
    let e = p.expr()?;
    if p.pos != p.tokens.len() {
        return Err(p.error("unexpected trailing input"));
    }
    Ok(e)
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Num(f64),
    Str(String),
    Ident(String),
    /// `{...}` member reference, holding the text between the braces.
    Brace(String),
    Op(&'static str),
    LParen,
    RParen,
    Comma,
    Dot,
}

fn tokenize(src: &str) -> Result<Vec<Tok>> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let err = |msg: &str| Error::model(format!("cannot parse sql `{src}`: {msg}"));
    while i < b.len() {
        let c = b[i];
        match c {
            b' ' | b'\t' | b'\n' | b'\r' => i += 1,
            b'(' => {
                out.push(Tok::LParen);
                i += 1
            }
            b')' => {
                out.push(Tok::RParen);
                i += 1
            }
            b',' => {
                out.push(Tok::Comma);
                i += 1
            }
            b'.' if !b.get(i + 1).is_some_and(u8::is_ascii_digit) => {
                out.push(Tok::Dot);
                i += 1
            }
            b'{' => {
                let end = src[i..].find('}').ok_or_else(|| err("unclosed '{'"))? + i;
                out.push(Tok::Brace(src[i + 1..end].trim().to_string()));
                i = end + 1;
            }
            b'\'' => {
                let mut s = String::new();
                i += 1;
                loop {
                    match b.get(i) {
                        None => return Err(err("unterminated string literal")),
                        Some(b'\'') if b.get(i + 1) == Some(&b'\'') => {
                            s.push('\'');
                            i += 2;
                        }
                        Some(b'\'') => {
                            i += 1;
                            break;
                        }
                        Some(_) => {
                            let ch = src[i..].chars().next().unwrap();
                            s.push(ch);
                            i += ch.len_utf8();
                        }
                    }
                }
                out.push(Tok::Str(s));
            }
            b'"' | b'`' => {
                let end = src[i + 1..].find(c as char).ok_or_else(|| err("unterminated quoted identifier"))? + i + 1;
                out.push(Tok::Ident(src[i + 1..end].to_string()));
                i = end + 1;
            }
            b'0'..=b'9' | b'.' => {
                let start = i;
                while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
                    i += 1;
                }
                if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
                    i += 1;
                    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
                        i += 1;
                    }
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                let n = src[start..i].parse().map_err(|_| err("invalid number"))?;
                out.push(Tok::Num(n));
            }
            c if c.is_ascii_alphabetic() || c == b'_' || c == b'$' => {
                let start = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$') {
                    i += 1;
                }
                out.push(Tok::Ident(src[start..i].to_string()));
            }
            _ => {
                let (op, len): (&'static str, usize) = match src.get(i..i + 2).unwrap_or("") {
                    "<=" => ("<=", 2),
                    ">=" => (">=", 2),
                    "!=" | "<>" => ("!=", 2),
                    "==" => ("=", 2),
                    _ => match c {
                        b'=' => ("=", 1),
                        b'<' => ("<", 1),
                        b'>' => (">", 1),
                        b'+' => ("+", 1),
                        b'-' => ("-", 1),
                        b'*' => ("*", 1),
                        b'/' => ("/", 1),
                        b'%' => ("%", 1),
                        _ => {
                            let ch = src[i..].chars().next().unwrap_or('?');
                            return Err(err(&format!("unexpected character '{ch}'")));
                        }
                    },
                };
                i += len;
                out.push(Tok::Op(op));
            }
        }
    }
    Ok(out)
}

struct Parser<'a> {
    tokens: Vec<Tok>,
    pos: usize,
    src: &'a str,
}

impl Parser<'_> {
    fn error(&self, msg: &str) -> Error {
        Error::model(format!("cannot parse sql `{}`: {msg}", self.src))
    }

    fn peek(&self) -> Option<&Tok> {
        self.tokens.get(self.pos)
    }

    fn peek_keyword(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(Tok::Ident(s)) if s.eq_ignore_ascii_case(kw))
    }

    fn eat_keyword(&mut self, kw: &str) -> bool {
        let hit = self.peek_keyword(kw);
        if hit {
            self.pos += 1;
        }
        hit
    }

    fn eat(&mut self, t: &Tok) -> bool {
        let hit = self.peek() == Some(t);
        if hit {
            self.pos += 1;
        }
        hit
    }

    fn expect(&mut self, t: &Tok, what: &str) -> Result<()> {
        if self.eat(t) {
            Ok(())
        } else {
            Err(self.error(&format!("expected {what}")))
        }
    }

    fn expr(&mut self) -> Result<Expr> {
        let mut left = self.and()?;
        while self.eat_keyword("OR") {
            left = Expr::Binary(BinOp::Or, Box::new(left), Box::new(self.and()?));
        }
        Ok(left)
    }

    fn and(&mut self) -> Result<Expr> {
        let mut left = self.not()?;
        while self.eat_keyword("AND") {
            left = Expr::Binary(BinOp::And, Box::new(left), Box::new(self.not()?));
        }
        Ok(left)
    }

    fn not(&mut self) -> Result<Expr> {
        if self.eat_keyword("NOT") {
            return Ok(Expr::Not(Box::new(self.not()?)));
        }
        self.comparison()
    }

    fn comparison(&mut self) -> Result<Expr> {
        let left = self.additive()?;
        if let Some(Tok::Op(op)) = self.peek() {
            let op = match *op {
                "=" => Some(BinOp::Eq),
                "!=" => Some(BinOp::Ne),
                "<" => Some(BinOp::Lt),
                "<=" => Some(BinOp::Le),
                ">" => Some(BinOp::Gt),
                ">=" => Some(BinOp::Ge),
                _ => None,
            };
            if let Some(op) = op {
                self.pos += 1;
                return Ok(Expr::Binary(op, Box::new(left), Box::new(self.additive()?)));
            }
        }
        if self.eat_keyword("IS") {
            let negated = self.eat_keyword("NOT");
            if !self.eat_keyword("NULL") {
                return Err(self.error("expected NULL after IS"));
            }
            return Ok(Expr::IsNull(Box::new(left), negated));
        }
        let negated = self.eat_keyword("NOT");
        if self.eat_keyword("IN") {
            self.expect(&Tok::LParen, "'(' after IN")?;
            let mut items = vec![self.additive()?];
            while self.eat(&Tok::Comma) {
                items.push(self.additive()?);
            }
            self.expect(&Tok::RParen, "')'")?;
            return Ok(Expr::InList(Box::new(left), items, negated));
        }
        let ci = self.peek_keyword("ILIKE");
        if self.eat_keyword("LIKE") || self.eat_keyword("ILIKE") {
            return match self.additive()? {
                Expr::Str(p) => Ok(Expr::Like(Box::new(left), p, negated, ci)),
                _ => Err(self.error("LIKE pattern must be a string literal")),
            };
        }
        if self.eat_keyword("BETWEEN") {
            let lo = self.additive()?;
            if !self.eat_keyword("AND") {
                return Err(self.error("expected AND in BETWEEN"));
            }
            let hi = self.additive()?;
            return Ok(Expr::Between(Box::new(left), Box::new(lo), Box::new(hi), negated));
        }
        if negated {
            return Err(self.error("expected IN, LIKE or BETWEEN after NOT"));
        }
        Ok(left)
    }

    fn additive(&mut self) -> Result<Expr> {
        let mut left = self.multiplicative()?;
        loop {
            let op = match self.peek() {
                Some(Tok::Op("+")) => BinOp::Add,
                Some(Tok::Op("-")) => BinOp::Sub,
                _ => return Ok(left),
            };
            self.pos += 1;
            left = Expr::Binary(op, Box::new(left), Box::new(self.multiplicative()?));
        }
    }

    fn multiplicative(&mut self) -> Result<Expr> {
        let mut left = self.unary()?;
        loop {
            let op = match self.peek() {
                Some(Tok::Op("*")) => BinOp::Mul,
                Some(Tok::Op("/")) => BinOp::Div,
                Some(Tok::Op("%")) => BinOp::Mod,
                _ => return Ok(left),
            };
            self.pos += 1;
            left = Expr::Binary(op, Box::new(left), Box::new(self.unary()?));
        }
    }

    fn unary(&mut self) -> Result<Expr> {
        if self.eat(&Tok::Op("-")) {
            return Ok(match self.unary()? {
                Expr::Num(n) => Expr::Num(-n),
                e => Expr::Neg(Box::new(e)),
            });
        }
        if self.eat(&Tok::Op("+")) {
            return self.unary();
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Expr> {
        let tok = self.peek().cloned().ok_or_else(|| self.error("unexpected end of expression"))?;
        self.pos += 1;
        match tok {
            Tok::Num(n) => Ok(Expr::Num(n)),
            Tok::Str(s) => Ok(Expr::Str(s)),
            Tok::LParen => {
                let e = self.expr()?;
                self.expect(&Tok::RParen, "')'")?;
                Ok(e)
            }
            Tok::Brace(inner) => {
                let parts: Vec<&str> = inner.split('.').map(str::trim).collect();
                match parts.as_slice() {
                    [single] if self.peek() == Some(&Tok::Dot) => {
                        self.pos += 1;
                        let name = self.ident("column name after '.'")?;
                        Ok(Expr::Ref(make_ref(Some(single), name)))
                    }
                    [single] => Ok(Expr::Ref(make_ref(None, single.to_string()))),
                    [cube, name] => Ok(Expr::Ref(make_ref(Some(cube), name.to_string()))),
                    _ => Err(self.error(&format!("invalid reference {{{inner}}}"))),
                }
            }
            Tok::Ident(id) => {
                if id.eq_ignore_ascii_case("TRUE") {
                    return Ok(Expr::Bool(true));
                }
                if id.eq_ignore_ascii_case("FALSE") {
                    return Ok(Expr::Bool(false));
                }
                if id.eq_ignore_ascii_case("NULL") {
                    return Ok(Expr::Null);
                }
                if self.peek() == Some(&Tok::LParen) {
                    return Err(self.error(&format!("function {id}() is not supported")));
                }
                if self.eat(&Tok::Dot) {
                    let name = self.ident("column name after '.'")?;
                    return Ok(Expr::Ref(make_ref(Some(&id), name)));
                }
                Ok(Expr::Ref(make_ref(None, id)))
            }
            other => Err(self.error(&format!("unexpected token {other:?}"))),
        }
    }

    fn ident(&mut self, what: &str) -> Result<String> {
        match self.peek().cloned() {
            Some(Tok::Ident(s)) => {
                self.pos += 1;
                Ok(s)
            }
            _ => Err(self.error(&format!("expected {what}"))),
        }
    }
}

fn make_ref(cube: Option<&str>, name: String) -> Ref {
    let cube = cube.filter(|c| *c != "CUBE" && !c.is_empty()).map(str::to_string);
    Ref { cube, name }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(cube: Option<&str>, name: &str) -> Expr {
        Expr::Ref(Ref { cube: cube.map(Into::into), name: name.into() })
    }

    #[test]
    fn parses_cube_reference_styles() {
        assert_eq!(parse("{CUBE}.status").unwrap(), r(None, "status"));
        assert_eq!(parse("{CUBE.status}").unwrap(), r(None, "status"));
        assert_eq!(parse("{users}.id").unwrap(), r(Some("users"), "id"));
        assert_eq!(parse("{users.id}").unwrap(), r(Some("users"), "id"));
        assert_eq!(parse("CUBE.amount").unwrap(), r(None, "amount"));
        assert_eq!(parse("{count}").unwrap(), r(None, "count"));
    }

    #[test]
    fn precedence() {
        let e = parse("1 + 2 * {x} > 3 AND NOT {y} IS NULL OR {z} IN ('a', 'b')").unwrap();
        match e {
            Expr::Binary(BinOp::Or, l, _) => match *l {
                Expr::Binary(BinOp::And, cmp, _) => assert!(matches!(*cmp, Expr::Binary(BinOp::Gt, _, _))),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn literals_and_like() {
        assert_eq!(parse("'it''s'").unwrap(), Expr::Str("it's".into()));
        assert_eq!(parse("-1.5").unwrap(), Expr::Num(-1.5));
        assert!(matches!(parse("name NOT ILIKE '%x%'").unwrap(), Expr::Like(_, _, true, true)));
        assert!(matches!(parse("a BETWEEN 1 AND 5").unwrap(), Expr::Between(..)));
        assert!(parse("COALESCE(a, 1)").is_err());
        assert!(parse("a = ").is_err());
    }
}
