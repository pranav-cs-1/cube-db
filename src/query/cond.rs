//! Logical row conditions, independent of how they are evaluated.
//!
//! Both Cube JSON filters and model `sql:` filters are translated into [`Cond`] trees. Leaves
//! follow SQL semantics, so a test on a NULL value is false except `IS NULL`. `negated` flips the
//! outcome for non-NULL values only, which makes [`Cond::negate`] correct under three-valued
//! logic (NOT is pushed down to the leaves via De Morgan's laws).

use std::sync::Arc;

use crate::error::{Error, Result};
use crate::model::expr::{BinOp, Expr, Ref};
use crate::storage::Column;

#[derive(Debug, Clone)]
pub enum Cond {
    Const(bool),
    And(Vec<Cond>),
    Or(Vec<Cond>),
    Leaf(Leaf),
}

#[derive(Debug, Clone)]
pub struct Leaf {
    pub col: ColRef,
    pub test: Test,
    pub negated: bool,
}

/// A physical column of a specific cube.
#[derive(Debug, Clone)]
pub struct ColRef {
    pub cube: usize,
    pub column: Arc<Column>,
}

#[derive(Debug, Clone)]
pub enum Test {
    Cmp(CmpOp, Lit),
    In(Vec<Lit>),
    IsNull,
    /// SQL LIKE pattern (`%`, `_`). The bool means case-insensitive.
    Like(String, bool),
    /// Case-insensitive substring tests (Cube's `contains`, `startsWith`, `endsWith`).
    Contains(String),
    StartsWith(String),
    EndsWith(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    pub fn flip(self) -> CmpOp {
        match self {
            CmpOp::Lt => CmpOp::Gt,
            CmpOp::Le => CmpOp::Ge,
            CmpOp::Gt => CmpOp::Lt,
            CmpOp::Ge => CmpOp::Le,
            other => other,
        }
    }

    pub fn eval<T: PartialOrd>(self, a: T, b: T) -> bool {
        match self {
            CmpOp::Eq => a == b,
            CmpOp::Ne => a != b,
            CmpOp::Lt => a < b,
            CmpOp::Le => a <= b,
            CmpOp::Gt => a > b,
            CmpOp::Ge => a >= b,
        }
    }

    pub fn symbol(self) -> &'static str {
        match self {
            CmpOp::Eq => "=",
            CmpOp::Ne => "!=",
            CmpOp::Lt => "<",
            CmpOp::Le => "<=",
            CmpOp::Gt => ">",
            CmpOp::Ge => ">=",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Lit {
    Num(f64),
    Str(String),
    Bool(bool),
    /// UTC milliseconds.
    Time(i64),
}

impl Cond {
    pub fn leaf(col: ColRef, test: Test) -> Cond {
        Cond::Leaf(Leaf { col, test, negated: false })
    }

    pub fn and(mut items: Vec<Cond>) -> Cond {
        match items.len() {
            0 => Cond::Const(true),
            1 => items.pop().unwrap(),
            _ => Cond::And(items),
        }
    }

    pub fn or(mut items: Vec<Cond>) -> Cond {
        match items.len() {
            0 => Cond::Const(false),
            1 => items.pop().unwrap(),
            _ => Cond::Or(items),
        }
    }

    /// Logical NOT, pushed down to the leaves.
    pub fn negate(self) -> Cond {
        match self {
            Cond::Const(b) => Cond::Const(!b),
            Cond::And(items) => Cond::Or(items.into_iter().map(Cond::negate).collect()),
            Cond::Or(items) => Cond::And(items.into_iter().map(Cond::negate).collect()),
            Cond::Leaf(mut l) => {
                l.negated = !l.negated;
                Cond::Leaf(l)
            }
        }
    }

    /// Calls `f` with the cube of every column referenced by the condition.
    pub fn visit_cubes(&self, f: &mut impl FnMut(usize)) {
        match self {
            Cond::Const(_) => {}
            Cond::And(items) | Cond::Or(items) => items.iter().for_each(|c| c.visit_cubes(f)),
            Cond::Leaf(l) => f(l.col.cube),
        }
    }

    /// Translates a model `sql:` boolean expression. `resolve` maps references to columns.
    pub fn from_expr(e: &Expr, resolve: &dyn Fn(&Ref) -> Result<ColRef>) -> Result<Cond> {
        let unsupported = || {
            Error::model(format!(
                "unsupported filter expression {e:?}: only comparisons between a column and literals are supported"
            ))
        };
        Ok(match e {
            Expr::Bool(b) => Cond::Const(*b),
            Expr::Binary(BinOp::And, a, b) => Cond::And(vec![Self::from_expr(a, resolve)?, Self::from_expr(b, resolve)?]),
            Expr::Binary(BinOp::Or, a, b) => Cond::Or(vec![Self::from_expr(a, resolve)?, Self::from_expr(b, resolve)?]),
            Expr::Not(inner) => Self::from_expr(inner, resolve)?.negate(),
            Expr::Binary(op, l, r) if !op.is_arithmetic() => {
                let cmp = match op {
                    BinOp::Eq => CmpOp::Eq,
                    BinOp::Ne => CmpOp::Ne,
                    BinOp::Lt => CmpOp::Lt,
                    BinOp::Le => CmpOp::Le,
                    BinOp::Gt => CmpOp::Gt,
                    BinOp::Ge => CmpOp::Ge,
                    _ => unreachable!(),
                };
                match (l.as_ref(), r.as_ref()) {
                    (Expr::Ref(r), lit) => match literal(lit) {
                        Some(Some(lit)) => Cond::leaf(resolve(r)?, Test::Cmp(cmp, lit)),
                        Some(None) => Cond::Const(false), // comparison with NULL
                        None => return Err(unsupported()),
                    },
                    (lit, Expr::Ref(r)) => match literal(lit) {
                        Some(Some(lit)) => Cond::leaf(resolve(r)?, Test::Cmp(cmp.flip(), lit)),
                        Some(None) => Cond::Const(false),
                        None => return Err(unsupported()),
                    },
                    _ => return Err(unsupported()),
                }
            }
            Expr::IsNull(inner, negated) => match inner.as_ref() {
                Expr::Ref(r) => Cond::Leaf(Leaf { col: resolve(r)?, test: Test::IsNull, negated: *negated }),
                _ => return Err(unsupported()),
            },
            Expr::InList(inner, items, negated) => match inner.as_ref() {
                Expr::Ref(r) => {
                    let lits = items.iter().filter_map(|i| literal(i).ok_or_else(unsupported).transpose());
                    let lits = lits.collect::<Result<Vec<_>>>()?;
                    Cond::Leaf(Leaf { col: resolve(r)?, test: Test::In(lits), negated: *negated })
                }
                _ => return Err(unsupported()),
            },
            Expr::Like(inner, pattern, negated, ci) => match inner.as_ref() {
                Expr::Ref(r) => {
                    Cond::Leaf(Leaf { col: resolve(r)?, test: Test::Like(pattern.clone(), *ci), negated: *negated })
                }
                _ => return Err(unsupported()),
            },
            Expr::Between(inner, lo, hi, negated) => {
                let lo = Expr::Binary(BinOp::Ge, inner.clone(), lo.clone());
                let hi = Expr::Binary(BinOp::Le, inner.clone(), hi.clone());
                let c = Cond::And(vec![Self::from_expr(&lo, resolve)?, Self::from_expr(&hi, resolve)?]);
                if *negated {
                    c.negate()
                } else {
                    c
                }
            }
            // A bare boolean column.
            Expr::Ref(r) => Cond::leaf(resolve(r)?, Test::Cmp(CmpOp::Eq, Lit::Bool(true))),
            _ => return Err(unsupported()),
        })
    }
}

/// `Some(Some(lit))` for a literal, `Some(None)` for NULL, `None` if not a literal.
fn literal(e: &Expr) -> Option<Option<Lit>> {
    match e {
        Expr::Num(n) => Some(Some(Lit::Num(*n))),
        Expr::Str(s) => Some(Some(Lit::Str(s.clone()))),
        Expr::Bool(b) => Some(Some(Lit::Bool(*b))),
        Expr::Null => Some(None),
        _ => None,
    }
}
