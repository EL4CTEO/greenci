use super::ExprError;

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    Num(f64),
    Str(String),
    Ident(String),
    True,
    False,
    Null,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Dot,
    Comma,
    Star,
    Not,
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
pub struct Token {
    pub tok: Tok,
    pub pos: usize,
}

pub fn lex(src: &str) -> Result<Vec<Token>, ExprError> {
    let chars: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let start = i;
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        let two = |a: char, b: char| c == a && chars.get(i + 1) == Some(&b);
        let tok = if two('=', '=') {
            i += 2;
            Tok::Eq
        } else if two('!', '=') {
            i += 2;
            Tok::Ne
        } else if two('<', '=') {
            i += 2;
            Tok::Le
        } else if two('>', '=') {
            i += 2;
            Tok::Ge
        } else if two('&', '&') {
            i += 2;
            Tok::And
        } else if two('|', '|') {
            i += 2;
            Tok::Or
        } else {
            match c {
                '(' => single(&mut i, Tok::LParen),
                ')' => single(&mut i, Tok::RParen),
                '[' => single(&mut i, Tok::LBracket),
                ']' => single(&mut i, Tok::RBracket),
                ',' => single(&mut i, Tok::Comma),
                '*' => single(&mut i, Tok::Star),
                '!' => single(&mut i, Tok::Not),
                '<' => single(&mut i, Tok::Lt),
                '>' => single(&mut i, Tok::Gt),
                '\'' => {
                    i += 1;
                    let mut s = String::new();
                    loop {
                        match chars.get(i) {
                            None => return Err(ExprError::new("unterminated string", start)),
                            Some('\'') if chars.get(i + 1) == Some(&'\'') => {
                                s.push('\'');
                                i += 2;
                            }
                            Some('\'') => {
                                i += 1;
                                break;
                            }
                            Some(ch) => {
                                s.push(*ch);
                                i += 1;
                            }
                        }
                    }
                    Tok::Str(s)
                }
                '.' if !chars.get(i + 1).is_some_and(char::is_ascii_digit) => single(&mut i, Tok::Dot),
                c if c.is_ascii_digit() || c == '.' || c == '-' || c == '+' => {
                    let mut j = i + 1;
                    while j < chars.len() && is_number_char(chars[j], chars[j - 1]) {
                        j += 1;
                    }
                    let text: String = chars[i..j].iter().collect();
                    i = j;
                    Tok::Num(
                        parse_number(&text)
                            .ok_or_else(|| ExprError::new(format!("unexpected symbol: '{text}'"), start))?,
                    )
                }
                c if c.is_ascii_alphabetic() || c == '_' => {
                    let mut j = i + 1;
                    while j < chars.len()
                        && (chars[j].is_ascii_alphanumeric() || chars[j] == '_' || chars[j] == '-')
                    {
                        j += 1;
                    }
                    let text: String = chars[i..j].iter().collect();
                    i = j;
                    match text.as_str() {
                        "true" => Tok::True,
                        "false" => Tok::False,
                        "null" => Tok::Null,
                        "NaN" => Tok::Num(f64::NAN),
                        "Infinity" => Tok::Num(f64::INFINITY),
                        _ => Tok::Ident(text),
                    }
                }
                other => {
                    return Err(ExprError::new(format!("unexpected symbol: '{other}'"), start));
                }
            }
        };
        out.push(Token { tok, pos: start });
    }
    Ok(out)
}

fn single(i: &mut usize, tok: Tok) -> Tok {
    *i += 1;
    tok
}

fn is_number_char(c: char, prev: char) -> bool {
    c.is_ascii_hexdigit()
        || c == '.'
        || c == 'x'
        || c == 'X'
        || c == 'o'
        || ((c == '-' || c == '+') && (prev == 'e' || prev == 'E'))
}

/// Parses a number the way the Actions runner does: decimal, exponent,
/// `0x` hexadecimal and `0o` octal.
pub fn parse_number(text: &str) -> Option<f64> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    let (neg, body) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let radix = |digits: &str, radix: u32| {
        i64::from_str_radix(digits, radix).ok().map(|v| if neg { -(v as f64) } else { v as f64 })
    };
    if let Some(hex) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        return radix(hex, 16);
    }
    if let Some(oct) = body.strip_prefix("0o") {
        return radix(oct, 8);
    }
    if !body.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '-' | '+')) {
        return match body {
            "Infinity" => Some(if neg { f64::NEG_INFINITY } else { f64::INFINITY }),
            "NaN" => Some(f64::NAN),
            _ => None,
        };
    }
    body.parse::<f64>().ok().map(|v| if neg { -v } else { v })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(s: &str) -> Vec<Tok> {
        lex(s).unwrap().into_iter().map(|t| t.tok).collect()
    }

    #[test]
    fn operators_and_literals() {
        assert_eq!(
            toks("a.b == 'it''s' && !c[0]"),
            vec![
                Tok::Ident("a".into()),
                Tok::Dot,
                Tok::Ident("b".into()),
                Tok::Eq,
                Tok::Str("it's".into()),
                Tok::And,
                Tok::Not,
                Tok::Ident("c".into()),
                Tok::LBracket,
                Tok::Num(0.0),
                Tok::RBracket,
            ]
        );
    }

    #[test]
    fn numbers() {
        assert_eq!(
            toks("0xff -2.5 1e3 .5"),
            vec![Tok::Num(255.0), Tok::Num(-2.5), Tok::Num(1000.0), Tok::Num(0.5)]
        );
        assert_eq!(parse_number("  12 "), Some(12.0));
        assert_eq!(parse_number("abc"), None);
        assert_eq!(parse_number(""), None);
    }

    #[test]
    fn dashes_in_identifiers() {
        assert_eq!(
            toks("matrix.node-version"),
            vec![Tok::Ident("matrix".into()), Tok::Dot, Tok::Ident("node-version".into())]
        );
    }

    #[test]
    fn errors_carry_a_position() {
        assert_eq!(lex("a == 'x").unwrap_err().pos, 5);
        assert_eq!(lex("a # b").unwrap_err().pos, 2);
    }
}
