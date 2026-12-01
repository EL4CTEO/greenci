use super::ExprError;
use super::lexer::{Tok, Token, lex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    /// A named value such as `github` or `matrix`.
    Context(String, usize),
    /// `base.name`
    Prop(Box<Expr>, String),
    /// `base[index]`
    Index(Box<Expr>, Box<Expr>),
    /// `base.*`
    Star(Box<Expr>),
    Call(String, Vec<Expr>, usize),
    Not(Box<Expr>),
    Bin(BinOp, Box<Expr>, Box<Expr>),
}

impl Expr {
    /// True when the tree calls one of the given functions (names in
    /// lower case). Used to decide whether an `if:` needs the implicit
    /// `success() &&`.
    pub fn calls_any(&self, names: &[&str]) -> bool {
        match self {
            Expr::Call(name, args, _) => {
                names.contains(&name.to_ascii_lowercase().as_str()) || args.iter().any(|a| a.calls_any(names))
            }
            Expr::Prop(base, _) | Expr::Star(base) | Expr::Not(base) => base.calls_any(names),
            Expr::Index(a, b) | Expr::Bin(_, a, b) => a.calls_any(names) || b.calls_any(names),
            _ => false,
        }
    }

    /// Every named value the tree reads, e.g. `["github", "matrix"]`.
    pub fn contexts(&self, out: &mut Vec<String>) {
        match self {
            Expr::Context(name, _) => out.push(name.to_ascii_lowercase()),
            Expr::Call(_, args, _) => args.iter().for_each(|a| a.contexts(out)),
            Expr::Prop(base, _) | Expr::Star(base) | Expr::Not(base) => base.contexts(out),
            Expr::Index(a, b) | Expr::Bin(_, a, b) => {
                a.contexts(out);
                b.contexts(out);
            }
            _ => {}
        }
    }
}

pub fn parse(src: &str) -> Result<Expr, ExprError> {
    let tokens = lex(src)?;
    let mut p = Parser { tokens, at: 0, end: src.chars().count(), depth: 0 };
    if p.tokens.is_empty() {
        return Err(ExprError::new("empty expression", 0));
    }
    let expr = p.or()?;
    match p.peek() {
        None => Ok(expr),
        Some(t) => Err(ExprError::new(format!("unexpected {}", describe(&t.tok)), t.pos)),
    }
}

/// Nesting deeper than this is a mistake or an attack, not a workflow.
const MAX_DEPTH: usize = 64;

struct Parser {
    tokens: Vec<Token>,
    at: usize,
    end: usize,
    depth: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at)
    }

    fn eat(&mut self, tok: &Tok) -> bool {
        if self.peek().is_some_and(|t| &t.tok == tok) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn pos(&self) -> usize {
        self.peek().map_or(self.end, |t| t.pos)
    }

    fn expect(&mut self, tok: &Tok) -> Result<(), ExprError> {
        if self.eat(tok) {
            Ok(())
        } else {
            let found = self.peek().map_or("end of expression".to_string(), |t| describe(&t.tok));
            Err(ExprError::new(format!("expected {}, found {found}", describe(tok)), self.pos()))
        }
    }

    fn or(&mut self) -> Result<Expr, ExprError> {
        let mut left = self.and()?;
        while self.eat(&Tok::Or) {
            left = Expr::Bin(BinOp::Or, Box::new(left), Box::new(self.and()?));
        }
        Ok(left)
    }

    fn and(&mut self) -> Result<Expr, ExprError> {
        let mut left = self.equality()?;
        while self.eat(&Tok::And) {
            left = Expr::Bin(BinOp::And, Box::new(left), Box::new(self.equality()?));
        }
        Ok(left)
    }

    fn equality(&mut self) -> Result<Expr, ExprError> {
        let mut left = self.comparison()?;
        loop {
            let op = match self.peek().map(|t| &t.tok) {
                Some(Tok::Eq) => BinOp::Eq,
                Some(Tok::Ne) => BinOp::Ne,
                _ => return Ok(left),
            };
            self.at += 1;
            left = Expr::Bin(op, Box::new(left), Box::new(self.comparison()?));
        }
    }

    fn comparison(&mut self) -> Result<Expr, ExprError> {
        let mut left = self.unary()?;
        loop {
            let op = match self.peek().map(|t| &t.tok) {
                Some(Tok::Lt) => BinOp::Lt,
                Some(Tok::Le) => BinOp::Le,
                Some(Tok::Gt) => BinOp::Gt,
                Some(Tok::Ge) => BinOp::Ge,
                _ => return Ok(left),
            };
            self.at += 1;
            left = Expr::Bin(op, Box::new(left), Box::new(self.unary()?));
        }
    }

    fn unary(&mut self) -> Result<Expr, ExprError> {
        if self.eat(&Tok::Not) {
            self.depth += 1;
            if self.depth > MAX_DEPTH {
                return Err(ExprError::new("expression is nested too deeply", self.pos()));
            }
            let inner = self.unary()?;
            self.depth -= 1;
            return Ok(Expr::Not(Box::new(inner)));
        }
        self.postfix()
    }

    fn postfix(&mut self) -> Result<Expr, ExprError> {
        let mut base = self.primary()?;
        loop {
            if self.eat(&Tok::Dot) {
                let pos = self.pos();
                match self.peek().map(|t| t.tok.clone()) {
                    Some(Tok::Star) => {
                        self.at += 1;
                        base = Expr::Star(Box::new(base));
                    }
                    Some(Tok::Ident(name)) => {
                        self.at += 1;
                        base = Expr::Prop(Box::new(base), name);
                    }
                    // Keywords are valid property names: `inputs.true`.
                    Some(Tok::True) => base = self.keyword_prop(base, "true"),
                    Some(Tok::False) => base = self.keyword_prop(base, "false"),
                    Some(Tok::Null) => base = self.keyword_prop(base, "null"),
                    _ => return Err(ExprError::new("expected a property name after '.'", pos)),
                }
            } else if self.eat(&Tok::LBracket) {
                if self.eat(&Tok::Star) {
                    base = Expr::Star(Box::new(base));
                } else {
                    let index = self.nested()?;
                    base = Expr::Index(Box::new(base), Box::new(index));
                }
                self.expect(&Tok::RBracket)?;
            } else {
                return Ok(base);
            }
        }
    }

    fn keyword_prop(&mut self, base: Expr, name: &str) -> Expr {
        self.at += 1;
        Expr::Prop(Box::new(base), name.to_string())
    }

    fn nested(&mut self) -> Result<Expr, ExprError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(ExprError::new("expression is nested too deeply", self.pos()));
        }
        let expr = self.or()?;
        self.depth -= 1;
        Ok(expr)
    }

    fn primary(&mut self) -> Result<Expr, ExprError> {
        let pos = self.pos();
        let Some(token) = self.peek().cloned() else {
            return Err(ExprError::new("unexpected end of expression", pos));
        };
        self.at += 1;
        Ok(match token.tok {
            Tok::Null => Expr::Null,
            Tok::True => Expr::Bool(true),
            Tok::False => Expr::Bool(false),
            Tok::Num(n) => Expr::Num(n),
            Tok::Str(s) => Expr::Str(s),
            Tok::LParen => {
                let inner = self.nested()?;
                self.expect(&Tok::RParen)?;
                inner
            }
            Tok::Ident(name) => {
                if self.eat(&Tok::LParen) {
                    let mut args = Vec::new();
                    if !self.eat(&Tok::RParen) {
                        loop {
                            args.push(self.nested()?);
                            if self.eat(&Tok::Comma) {
                                continue;
                            }
                            self.expect(&Tok::RParen)?;
                            break;
                        }
                    }
                    Expr::Call(name, args, pos)
                } else {
                    Expr::Context(name, pos)
                }
            }
            other => return Err(ExprError::new(format!("unexpected {}", describe(&other)), pos)),
        })
    }
}

fn describe(tok: &Tok) -> String {
    match tok {
        Tok::Num(n) => format!("number {n}"),
        Tok::Str(s) => format!("string '{s}'"),
        Tok::Ident(s) => format!("'{s}'"),
        Tok::True => "'true'".into(),
        Tok::False => "'false'".into(),
        Tok::Null => "'null'".into(),
        Tok::LParen => "'('".into(),
        Tok::RParen => "')'".into(),
        Tok::LBracket => "'['".into(),
        Tok::RBracket => "']'".into(),
        Tok::Dot => "'.'".into(),
        Tok::Comma => "','".into(),
        Tok::Star => "'*'".into(),
        Tok::Not => "'!'".into(),
        Tok::Eq => "'=='".into(),
        Tok::Ne => "'!='".into(),
        Tok::Lt => "'<'".into(),
        Tok::Le => "'<='".into(),
        Tok::Gt => "'>'".into(),
        Tok::Ge => "'>='".into(),
        Tok::And => "'&&'".into(),
        Tok::Or => "'||'".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence() {
        // a || b && c == d  =>  a || (b && (c == d))
        let e = parse("a || b && c == d").unwrap();
        let Expr::Bin(BinOp::Or, _, right) = e else { panic!("not an or") };
        let Expr::Bin(BinOp::And, _, right) = *right else { panic!("not an and") };
        assert!(matches!(*right, Expr::Bin(BinOp::Eq, _, _)));
    }

    #[test]
    fn postfix_chain() {
        let e = parse("github.event.commits.*.message[0]").unwrap();
        assert!(matches!(e, Expr::Index(_, _)));
        assert!(matches!(parse("a['b'].c").unwrap(), Expr::Prop(_, _)));
    }

    #[test]
    fn calls() {
        let e = parse("format('{0}-{1}', a, contains(b, 'x'))").unwrap();
        let Expr::Call(name, args, _) = &e else { panic!("not a call") };
        assert_eq!(name, "format");
        assert_eq!(args.len(), 3);
        assert!(e.calls_any(&["contains"]));
        assert!(!e.calls_any(&["success"]));
        assert!(parse("always()").unwrap().calls_any(&["always"]));
    }

    #[test]
    fn errors() {
        assert!(parse("").is_err());
        assert!(parse("a ==").is_err());
        assert!(parse("a b").is_err());
        assert!(parse("f(a,").is_err());
        assert!(parse("(a").is_err());
        assert!(parse(&"(".repeat(200)).is_err());
    }
}
