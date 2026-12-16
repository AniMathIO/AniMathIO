//! Expressions for parametric surfaces: `+ - * / ^`, parentheses, the variables
//! `u`, `v` and `t` (seconds), the keyframeable controls `k1` to `k4`, the constants `pi`
//! and `e`, and the functions `sin cos tan asin acos atan exp ln log sqrt abs floor`.

/// How many `k` controls expressions can read.
pub const CONTROLS: usize = 4;

/// What one frame gives every expression besides the surface coordinates.
#[derive(Clone, Copy, Debug, Default)]
pub struct Vars {
    /// Clip time in seconds.
    pub t: f64,
    /// The values of `k1` to `k4` at this frame.
    pub k: [f64; CONTROLS],
}

/// Deepest nesting the parser accepts, so hostile input cannot exhaust the stack.
const MAX_DEPTH: usize = 64;
/// Longest accepted expression, in bytes.
pub const MAX_LEN: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Var {
    U,
    V,
    T,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Func {
    Sin,
    Cos,
    Tan,
    Asin,
    Acos,
    Atan,
    Exp,
    Ln,
    Sqrt,
    Abs,
    Floor,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Num(f64),
    Var(Var),
    Neg(Box<Expr>),
    Add(Box<Expr>, Box<Expr>),
    Sub(Box<Expr>, Box<Expr>),
    Mul(Box<Expr>, Box<Expr>),
    Div(Box<Expr>, Box<Expr>),
    Pow(Box<Expr>, Box<Expr>),
    Func(Func, Box<Expr>),
}

impl Expr {
    pub fn eval(&self, u: f64, v: f64, t: f64) -> f64 {
        match self {
            Expr::Num(n) => *n,
            Expr::Var(Var::U) => u,
            Expr::Var(Var::V) => v,
            Expr::Var(Var::T) => t,
            Expr::Neg(a) => -a.eval(u, v, t),
            Expr::Add(a, b) => a.eval(u, v, t) + b.eval(u, v, t),
            Expr::Sub(a, b) => a.eval(u, v, t) - b.eval(u, v, t),
            Expr::Mul(a, b) => a.eval(u, v, t) * b.eval(u, v, t),
            Expr::Div(a, b) => a.eval(u, v, t) / b.eval(u, v, t),
            Expr::Pow(a, b) => a.eval(u, v, t).powf(b.eval(u, v, t)),
            Expr::Func(func, a) => {
                let x = a.eval(u, v, t);
                match func {
                    Func::Sin => x.sin(),
                    Func::Cos => x.cos(),
                    Func::Tan => x.tan(),
                    Func::Asin => x.asin(),
                    Func::Acos => x.acos(),
                    Func::Atan => x.atan(),
                    Func::Exp => x.exp(),
                    Func::Ln => x.ln(),
                    Func::Sqrt => x.sqrt(),
                    Func::Abs => x.abs(),
                    Func::Floor => x.floor(),
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Token {
    Num(f64),
    Var(Var),
    Func(Func),
    Op(u8),
    LParen,
    RParen,
}

/// The controls are constant within a frame, so they become numbers right here.
fn tokenize(input: &str, controls: &[f64; CONTROLS]) -> Result<Vec<Token>, String> {
    let bytes = input.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        match c {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'+' | b'-' | b'*' | b'/' | b'^' => {
                tokens.push(Token::Op(c));
                i += 1;
            }
            b'(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            b'0'..=b'9' | b'.' => {
                let start = i;
                while i < bytes.len() && matches!(bytes[i], b'0'..=b'9' | b'.') {
                    i += 1;
                }
                let text = &input[start..i];
                let value = text
                    .parse::<f64>()
                    .map_err(|_| format!("invalid number `{text}`"))?;
                tokens.push(Token::Num(value));
            }
            b'k' | b'K'
                if matches!(bytes.get(i + 1), Some(b'1'..=b'4'))
                    && !matches!(bytes.get(i + 2), Some(b'0'..=b'9' | b'.')) =>
            {
                tokens.push(Token::Num(controls[usize::from(bytes[i + 1] - b'1')]));
                i += 2;
            }
            b'a'..=b'z' | b'A'..=b'Z' => {
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                let text = input[start..i].to_ascii_lowercase();
                tokens.push(match text.as_str() {
                    "u" => Token::Var(Var::U),
                    "v" => Token::Var(Var::V),
                    "t" => Token::Var(Var::T),
                    "pi" => Token::Num(std::f64::consts::PI),
                    "e" => Token::Num(std::f64::consts::E),
                    "sin" => Token::Func(Func::Sin),
                    "cos" => Token::Func(Func::Cos),
                    "tan" => Token::Func(Func::Tan),
                    "asin" => Token::Func(Func::Asin),
                    "acos" => Token::Func(Func::Acos),
                    "atan" => Token::Func(Func::Atan),
                    "exp" => Token::Func(Func::Exp),
                    "ln" | "log" => Token::Func(Func::Ln),
                    "sqrt" => Token::Func(Func::Sqrt),
                    "abs" => Token::Func(Func::Abs),
                    "floor" => Token::Func(Func::Floor),
                    _ => return Err(format!("unknown name `{text}`")),
                });
            }
            _ => return Err(format!("unexpected character `{}`", c as char)),
        }
    }
    Ok(tokens)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    depth: usize,
}

impl Parser {
    fn peek(&self) -> Option<Token> {
        self.tokens.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<Token> {
        let token = self.peek();
        self.pos += usize::from(token.is_some());
        token
    }

    fn enter(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            Err("expression is nested too deeply".into())
        } else {
            Ok(())
        }
    }

    fn sum(&mut self) -> Result<Expr, String> {
        let mut left = self.product()?;
        while let Some(Token::Op(op @ (b'+' | b'-'))) = self.peek() {
            self.next();
            let right = Box::new(self.product()?);
            left = if op == b'+' {
                Expr::Add(Box::new(left), right)
            } else {
                Expr::Sub(Box::new(left), right)
            };
        }
        Ok(left)
    }

    fn product(&mut self) -> Result<Expr, String> {
        let mut left = self.unary()?;
        loop {
            let op = match self.peek() {
                Some(Token::Op(op @ (b'*' | b'/'))) => {
                    self.next();
                    op
                }
                // Implicit multiplication: `2u`, `2 sin(v)`, `u(v+1)`.
                Some(Token::Num(_) | Token::Var(_) | Token::Func(_) | Token::LParen) => b'*',
                _ => break,
            };
            let right = Box::new(self.unary()?);
            left = if op == b'*' {
                Expr::Mul(Box::new(left), right)
            } else {
                Expr::Div(Box::new(left), right)
            };
        }
        Ok(left)
    }

    fn unary(&mut self) -> Result<Expr, String> {
        match self.peek() {
            Some(Token::Op(b'-')) => {
                self.next();
                self.enter()?;
                let inner = self.unary()?;
                self.depth -= 1;
                Ok(Expr::Neg(Box::new(inner)))
            }
            Some(Token::Op(b'+')) => {
                self.next();
                self.enter()?;
                let inner = self.unary();
                self.depth -= 1;
                inner
            }
            _ => self.power(),
        }
    }

    fn power(&mut self) -> Result<Expr, String> {
        let base = self.primary()?;
        if self.peek() == Some(Token::Op(b'^')) {
            self.next();
            self.enter()?;
            // Right-associative, and `2^-u` is allowed.
            let exponent = self.unary()?;
            self.depth -= 1;
            return Ok(Expr::Pow(Box::new(base), Box::new(exponent)));
        }
        Ok(base)
    }

    fn primary(&mut self) -> Result<Expr, String> {
        match self.next() {
            Some(Token::Num(n)) => Ok(Expr::Num(n)),
            Some(Token::Var(var)) => Ok(Expr::Var(var)),
            Some(Token::Func(func)) => {
                if self.next() != Some(Token::LParen) {
                    return Err("a function needs parentheses".into());
                }
                let arg = self.group()?;
                Ok(Expr::Func(func, Box::new(arg)))
            }
            Some(Token::LParen) => self.group(),
            Some(other) => Err(format!("unexpected {other:?}")),
            None => Err("unexpected end of expression".into()),
        }
    }

    /// The rest of a parenthesised group, after its `(`.
    fn group(&mut self) -> Result<Expr, String> {
        self.enter()?;
        let inner = self.sum()?;
        self.depth -= 1;
        if self.next() != Some(Token::RParen) {
            return Err("missing `)`".into());
        }
        Ok(inner)
    }
}

/// Parse one expression for a frame whose `k1` to `k4` are `controls`.
pub fn parse(input: &str, controls: &[f64; CONTROLS]) -> Result<Expr, String> {
    if input.len() > MAX_LEN {
        return Err(format!("expression is longer than {MAX_LEN} bytes"));
    }
    let mut parser = Parser {
        tokens: tokenize(input, controls)?,
        pos: 0,
        depth: 0,
    };
    let expr = parser.sum()?;
    if parser.peek().is_some() {
        return Err("unexpected trailing input".into());
    }
    Ok(expr)
}

#[cfg(test)]
mod tests {
    use super::*;

    const K: [f64; CONTROLS] = [-2.0, 3.0, 0.5, 10.0];

    fn parse(text: &str) -> Result<Expr, String> {
        super::parse(text, &K)
    }

    fn eval(text: &str, u: f64, v: f64) -> f64 {
        parse(text).unwrap().eval(u, v, 0.5)
    }

    #[test]
    fn controls_read_their_values_like_variables() {
        assert_eq!(eval("k1", 0.0, 0.0), -2.0);
        assert_eq!(eval("K2 + k3 + k4", 0.0, 0.0), 13.5);
        // A negative control is one value, not a textual minus sign.
        assert_eq!(eval("k1^2", 0.0, 0.0), 4.0);
        assert_eq!(eval("-k1", 0.0, 0.0), 2.0);
        assert_eq!(eval("2k2 u", 2.0, 0.0), 12.0);
        assert_eq!(eval("u k1", 3.0, 0.0), -6.0);
        for bad in ["k", "k0", "k5", "k12", "k1.5", "uk1", "kk1"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn precedence_and_implicit_multiplication() {
        assert_eq!(eval("1 + 2 * 3", 0.0, 0.0), 7.0);
        assert_eq!(eval("2^3^2", 0.0, 0.0), 512.0);
        assert_eq!(eval("-2^2", 0.0, 0.0), -4.0);
        assert_eq!(eval("2^-1", 0.0, 0.0), 0.5);
        assert_eq!(eval("2u + 3v", 1.0, 2.0), 8.0);
        assert_eq!(eval("u(v + 1)", 2.0, 3.0), 8.0);
        assert_eq!(eval("t", 0.0, 0.0), 0.5);
        assert!((eval("sin(pi/2) + cos(0)", 0.0, 0.0) - 2.0).abs() < 1e-12);
        assert_eq!(eval("8 / 2 / 2", 0.0, 0.0), 2.0);
    }

    #[test]
    fn errors_are_reported_not_panicked() {
        assert!(parse("sin u").is_err());
        assert!(parse("(u").is_err());
        assert!(parse("w").is_err());
        assert!(parse("u $").is_err());
        assert!(parse("").is_err());
        assert!(parse(&"(".repeat(200)).is_err());
        assert!(parse(&"-".repeat(200)).is_err());
        assert!(parse(&"u".repeat(MAX_LEN + 1)).is_err());
    }
}
