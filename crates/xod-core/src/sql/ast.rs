use crate::sql::types::SqlType;

#[derive(Debug, Clone)]
pub struct Query {
    pub explain: bool,
    pub distinct: bool,
    pub items: Vec<SelectItem>,
    pub from: FromSource,
    pub joins: Vec<Join>,
    pub where_clause: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
    pub order_by: Vec<OrderItem>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub positional_param_count: usize,
}

#[derive(Debug, Clone)]
pub enum SelectItem {
    Wildcard,
    QualifiedWildcard(String),
    Expr { expr: Expr, alias: Option<String> },
}

#[derive(Debug, Clone)]
pub enum FromSource {
    Table {
        name: String,
        alias: Option<String>,
    },
    /// Collection source inside a correlated subquery: `FROM c.Orders [AS o]`.
    Collection {
        qualifier: String,
        collection: String,
        alias: Option<String>,
    },
    Subquery {
        query: Box<Query>,
        alias: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Cross,
}

#[derive(Debug, Clone)]
pub struct Join {
    pub kind: JoinKind,
    pub source: FromSource,
    pub on: Option<Expr>,
}

#[derive(Debug, Clone)]
pub struct OrderItem {
    pub expr: Expr,
    pub desc: bool,
    pub nulls_first: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Concat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Not,
    Neg,
    Pos,
}

#[derive(Debug, Clone)]
pub enum Expr {
    Null,
    Bool(bool),
    Integer(String),
    Decimal(String),
    Double(String),
    String(String),
    TypedLiteral {
        ty: SqlType,
        text: String,
    },
    Parameter {
        /// `Some("name")` for `@name`, `None` for positional `?`.
        name: Option<String>,
        /// 0-based index for positional `?` parameters.
        pos_index: usize,
    },
    /// Dotted path: `Name`, `c.Name`, `o.Customer.Name`, `l.Order.Customer.Name`.
    Path(Vec<String>),
    /// Map subscript: `Tags['segment']`.
    Subscript {
        target: Box<Expr>,
        key: Box<Expr>,
    },
    Unary {
        op: UnOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    IsBool {
        expr: Box<Expr>,
        expected: bool,
        negated: bool,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    InSubquery {
        expr: Box<Expr>,
        subquery: Box<Query>,
        negated: bool,
    },
    Exists {
        subquery: Box<Query>,
        negated: bool,
    },
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        escape: Option<Box<Expr>>,
        case_insensitive: bool,
        negated: bool,
    },
    /// `'vip' = ANY(Labels)`
    AnyArray {
        op: BinOp,
        left: Box<Expr>,
        array: Box<Expr>,
    },
    Case {
        operand: Option<Box<Expr>>,
        whens: Vec<(Expr, Expr)>,
        else_expr: Option<Box<Expr>>,
    },
    Cast {
        expr: Box<Expr>,
        target: SqlType,
    },
    Call {
        name: String,
        distinct: bool,
        star: bool,
        args: Vec<Expr>,
    },
    Subquery(Box<Query>),
}
