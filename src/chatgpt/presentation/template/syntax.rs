//! Parse the side-effect-free JavaScript expression subset native templates use.
use anyhow::{Result, bail, ensure};
use std::rc::Rc;

/// Nesting accepted before an expression counts as unsupported.
const MAX_DEPTH: usize = 48;
/// Binary operators accepted in one source. Chains such as `a+b+c` nest to
/// the left without nesting in the source, so `MAX_DEPTH` never sees them.
const MAX_OPERATORS: usize = 512;

#[derive(Debug, Clone)]
pub(super) enum Pattern {
    Name(String),
    Array(Vec<Option<Pattern>>),
    Object(Vec<(String, Pattern)>),
}

#[derive(Debug)]
pub(super) struct Function {
    pub params: Vec<Pattern>,
    pub constants: Vec<(Pattern, Expr)>,
    pub result: Expr,
}

#[derive(Debug)]
pub(super) struct Item {
    pub spread: bool,
    pub value: Expr,
}

#[derive(Debug)]
pub(super) enum Property {
    Spread(Expr),
    Entry(Expr, Expr),
}

#[derive(Debug)]
pub(super) enum Expr {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Name(String),
    /// Literal and interpolated parts, concatenated.
    Template(Vec<Expr>),
    Array(Vec<Item>),
    Object(Vec<Property>),
    Member(Box<Expr>, Box<Expr>, bool),
    Call(Box<Expr>, Vec<Item>, bool),
    Function(Rc<Function>),
    Unary(char, Box<Expr>),
    Binary(&'static str, Box<Expr>, Box<Expr>),
    Conditional(Box<Expr>, Box<Expr>, Box<Expr>),
}

impl Expr {
    /// Whether any name the expression mentions satisfies `test`.
    pub fn mentions(&self, test: &dyn Fn(&str) -> bool) -> bool {
        let items = |items: &[Item]| items.iter().any(|i| i.value.mentions(test));
        match self {
            Self::Undefined | Self::Null | Self::Bool(_) | Self::Number(_) | Self::String(_) => {
                false
            }
            Self::Name(name) => test(name),
            Self::Template(parts) => parts.iter().any(|p| p.mentions(test)),
            Self::Array(values) => items(values),
            Self::Object(properties) => properties.iter().any(|p| match p {
                Property::Spread(value) => value.mentions(test),
                Property::Entry(key, value) => key.mentions(test) || value.mentions(test),
            }),
            Self::Member(value, key, _) => value.mentions(test) || key.mentions(test),
            Self::Call(callee, arguments, _) => callee.mentions(test) || items(arguments),
            Self::Function(function) => {
                function.result.mentions(test)
                    || function.constants.iter().any(|(_, v)| v.mentions(test))
            }
            Self::Unary(_, value) => value.mentions(test),
            Self::Binary(_, a, b) => a.mentions(test) || b.mentions(test),
            Self::Conditional(a, b, c) => a.mentions(test) || b.mentions(test) || c.mentions(test),
        }
    }
}

/// `{#each source as pattern, index}`.
#[derive(Debug)]
pub(super) struct Each {
    pub source: Expr,
    pub item: Pattern,
    pub index: Option<String>,
}

pub(super) fn expression(source: &str) -> Result<Expr> {
    let mut parser = Parser::new(source);
    let value = parser.expression()?;
    parser.finish()?;
    Ok(value)
}

pub(super) fn each(source: &str) -> Result<Each> {
    let mut parser = Parser::new(source);
    let source = parser.expression()?;
    ensure!(parser.word("as"), "loop lacks an item name");
    let item = parser.pattern()?;
    let index = if parser.eat(",") {
        Some(parser.name()?)
    } else {
        None
    };
    if parser.eat("(") {
        parser.expression()?;
        parser.expect(")")?;
    }
    parser.finish()?;
    Ok(Each {
        source,
        item,
        index,
    })
}

/// `const`/`let`/`function` declarations, in order.
pub(super) fn declarations(source: &str) -> Result<Vec<(Pattern, Expr)>> {
    let mut parser = Parser::new(source);
    let mut out = Vec::new();
    while !parser.done() {
        ensure!(parser.declaration(&mut out)?, "unsupported statement");
    }
    Ok(out)
}

struct Parser<'a> {
    text: &'a str,
    at: usize,
    depth: usize,
    operators: usize,
}

const BINARY: &[&[&str]] = &[
    &["??"],
    &["||"],
    &["&&"],
    &["===", "!==", "==", "!="],
    &["<=", ">=", "<", ">"],
    &["+", "-"],
    &["*", "/", "%"],
    &["**"],
];

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            at: 0,
            depth: 0,
            operators: 0,
        }
    }
    fn rest(&mut self) -> &'a str {
        loop {
            let rest = &self.text[self.at..];
            let trimmed = rest.trim_start();
            self.at += rest.len() - trimmed.len();
            let comment = if trimmed.starts_with("/*") {
                trimmed.find("*/").map(|n| n + 2)
            } else if trimmed.starts_with("//") {
                Some(trimmed.find('\n').unwrap_or(trimmed.len()))
            } else {
                None
            };
            match comment {
                Some(length) => self.at += length,
                None => return trimmed,
            }
        }
    }
    fn done(&mut self) -> bool {
        self.rest().is_empty()
    }
    fn finish(&mut self) -> Result<()> {
        ensure!(self.done(), "unexpected trailing expression text");
        Ok(())
    }
    fn eat(&mut self, token: &str) -> bool {
        let found = self.rest().starts_with(token);
        if found {
            self.at += token.len();
        }
        found
    }
    fn expect(&mut self, token: &str) -> Result<()> {
        ensure!(self.eat(token), "expected {token}");
        Ok(())
    }
    fn peek_name(&mut self) -> &'a str {
        let rest = self.rest();
        let end = rest
            .char_indices()
            .find(|(i, c)| {
                !(c.is_alphabetic() || matches!(c, '_' | '$') || (*i > 0 && c.is_alphanumeric()))
            })
            .map_or(rest.len(), |(i, _)| i);
        &rest[..end]
    }
    fn word(&mut self, word: &str) -> bool {
        let found = self.peek_name() == word;
        if found {
            self.at += word.len();
        }
        found
    }
    fn name(&mut self) -> Result<String> {
        let name = self.peek_name();
        ensure!(!name.is_empty(), "expected a name");
        self.at += name.len();
        Ok(name.into())
    }
    fn nested<T>(&mut self, parse: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        ensure!(self.depth < MAX_DEPTH, "expression nests too deeply");
        self.depth += 1;
        let value = parse(self);
        self.depth -= 1;
        value
    }

    fn pattern(&mut self) -> Result<Pattern> {
        self.nested(|p| {
            if p.eat("[") {
                let mut items = Vec::new();
                while !p.eat("]") {
                    if p.eat(",") {
                        items.push(None);
                        continue;
                    }
                    items.push(Some(p.pattern()?));
                    if !p.eat(",") {
                        p.expect("]")?;
                        break;
                    }
                }
                Ok(Pattern::Array(items))
            } else if p.eat("{") {
                let mut fields = Vec::new();
                while !p.eat("}") {
                    let key = p.name()?;
                    let value = if p.eat(":") {
                        p.pattern()?
                    } else {
                        Pattern::Name(key.clone())
                    };
                    fields.push((key, value));
                    if !p.eat(",") {
                        p.expect("}")?;
                        break;
                    }
                }
                Ok(Pattern::Object(fields))
            } else {
                Ok(Pattern::Name(p.name()?))
            }
        })
    }

    fn declaration(&mut self, out: &mut Vec<(Pattern, Expr)>) -> Result<bool> {
        if self.word("function") {
            let name = self.name()?;
            self.expect("(")?;
            let params = self.params()?;
            let function = self.block(params)?;
            out.push((Pattern::Name(name), function));
        } else if self.word("const") || self.word("let") || self.word("var") {
            loop {
                let pattern = self.pattern()?;
                self.expect("=")?;
                out.push((pattern, self.expression()?));
                if !self.eat(",") {
                    break;
                }
            }
        } else {
            return Ok(false);
        }
        while self.eat(";") {}
        Ok(true)
    }

    fn params(&mut self) -> Result<Vec<Pattern>> {
        let mut params = Vec::new();
        while !self.eat(")") {
            params.push(self.pattern()?);
            if !self.eat(",") {
                self.expect(")")?;
                break;
            }
        }
        Ok(params)
    }
    /// `{ const …; return value }`
    fn block(&mut self, params: Vec<Pattern>) -> Result<Expr> {
        self.expect("{")?;
        let mut constants = Vec::new();
        while self.declaration(&mut constants)? {}
        ensure!(self.word("return"), "unsupported function body");
        let result = self.expression()?;
        while self.eat(";") {}
        self.expect("}")?;
        Ok(Expr::Function(Rc::new(Function {
            params,
            constants,
            result,
        })))
    }
    fn arrow(&mut self) -> Result<Option<Expr>> {
        let start = self.at;
        let params = if self.eat("(") {
            self.params().ok()
        } else {
            self.name().ok().map(|name| vec![Pattern::Name(name)])
        };
        let Some(params) = params.filter(|_| self.eat("=>")) else {
            self.at = start;
            return Ok(None);
        };
        if self.rest().starts_with('{') {
            return self.block(params).map(Some);
        }
        let result = self.expression()?;
        Ok(Some(Expr::Function(Rc::new(Function {
            params,
            constants: vec![],
            result,
        }))))
    }

    fn expression(&mut self) -> Result<Expr> {
        self.nested(|p| {
            if let Some(function) = p.arrow()? {
                return Ok(function);
            }
            let test = p.binary(0)?;
            // `?.5` is a conditional, `?.name` was consumed as a member.
            if !p.rest().starts_with("??") && p.eat("?") {
                let yes = p.expression()?;
                p.expect(":")?;
                let no = p.expression()?;
                return Ok(Expr::Conditional(test.into(), yes.into(), no.into()));
            }
            Ok(test)
        })
    }
    fn operator(&mut self, level: usize) -> Option<&'static str> {
        let rest = self.rest();
        let found = BINARY[level].iter().find(|op| rest.starts_with(**op))?;
        // `*` is not the first half of `**`.
        if *found == "*" && rest.starts_with("**") {
            return None;
        }
        self.at += found.len();
        Some(found)
    }
    fn binary(&mut self, level: usize) -> Result<Expr> {
        if level == BINARY.len() {
            return self.unary();
        }
        let mut left = self.binary(level + 1)?;
        while let Some(operator) = self.operator(level) {
            self.operators += 1;
            ensure!(self.operators <= MAX_OPERATORS, "expression is too long");
            // Exponentiation alone associates to the right.
            let next = if operator == "**" { level } else { level + 1 };
            let right = self.nested(|p| p.binary(next))?;
            left = Expr::Binary(operator, left.into(), right.into());
        }
        Ok(left)
    }
    fn unary(&mut self) -> Result<Expr> {
        for operator in ['!', '-', '+'] {
            let token = operator.to_string();
            if self.eat(&token) {
                ensure!(
                    operator == '!' || !self.text[self.at..].starts_with(operator),
                    "mutation is unsupported"
                );
                return self.nested(|p| Ok(Expr::Unary(operator, p.unary()?.into())));
            }
        }
        self.postfix()
    }
    fn postfix(&mut self) -> Result<Expr> {
        let mut value = self.primary()?;
        // Left-nested chains are bounded so that evaluating them is too.
        for _ in 0..MAX_DEPTH {
            let rest = self.rest();
            let optional =
                rest.starts_with("?.") && !rest[2..].starts_with(|c: char| c.is_ascii_digit());
            if optional {
                self.at += 2;
            }
            value = if self.eat("[") {
                let key = self.expression()?;
                self.expect("]")?;
                Expr::Member(value.into(), key.into(), optional)
            } else if self.eat("(") {
                Expr::Call(value.into(), self.items(")")?, optional)
            } else if optional || self.eat(".") {
                let key = Expr::String(self.name()?);
                let raw = matches!((&value, &key), (Expr::Name(a), Expr::String(b)) if a == "String" && b == "raw");
                if raw && self.eat("`") {
                    self.template(true)?
                } else {
                    Expr::Member(value.into(), key.into(), optional)
                }
            } else {
                return Ok(value);
            };
        }
        bail!("member chain is too long")
    }
    fn items(&mut self, close: &str) -> Result<Vec<Item>> {
        let mut items = Vec::new();
        while !self.eat(close) {
            let spread = self.eat("...");
            items.push(Item {
                spread,
                value: self.expression()?,
            });
            if !self.eat(",") {
                self.expect(close)?;
                break;
            }
        }
        Ok(items)
    }
    fn primary(&mut self) -> Result<Expr> {
        let rest = self.rest();
        let Some(first) = rest.chars().next() else {
            bail!("expression ends early");
        };
        match first {
            '(' => {
                self.at += 1;
                let value = self.expression()?;
                self.expect(")")?;
                Ok(value)
            }
            '[' => {
                self.at += 1;
                Ok(Expr::Array(self.items("]")?))
            }
            '{' => {
                self.at += 1;
                self.object()
            }
            '"' | '\'' => {
                self.at += 1;
                self.string(first).map(Expr::String)
            }
            '`' => {
                self.at += 1;
                self.template(false)
            }
            c if c.is_ascii_digit() || c == '.' => self.number(),
            _ => Ok(match self.name()?.as_str() {
                "undefined" => Expr::Undefined,
                "null" => Expr::Null,
                "true" => Expr::Bool(true),
                "false" => Expr::Bool(false),
                "new" | "function" | "class" | "await" | "async" | "typeof" | "delete" | "void"
                | "this" => bail!("unsupported expression keyword"),
                name => Expr::Name(name.into()),
            }),
        }
    }
    fn number(&mut self) -> Result<Expr> {
        let rest = self.rest();
        let mut end = 0;
        let bytes = rest.as_bytes();
        while end < bytes.len()
            && (bytes[end].is_ascii_digit()
                || matches!(bytes[end], b'_' | b'e' | b'E')
                // A second point starts a method call, as in `1.5.toFixed()`.
                || (bytes[end] == b'.' && !rest[..end].contains('.'))
                || (matches!(bytes[end], b'+' | b'-')
                    && end > 0
                    && matches!(bytes[end - 1], b'e' | b'E')))
        {
            end += 1;
        }
        let value = rest[..end].replace('_', "").parse()?;
        self.at += end;
        Ok(Expr::Number(value))
    }
    fn object(&mut self) -> Result<Expr> {
        let mut properties = Vec::new();
        while !self.eat("}") {
            if self.eat("...") {
                properties.push(Property::Spread(self.expression()?));
            } else {
                let (key, shorthand) = match self.rest().chars().next() {
                    Some('[') => {
                        self.at += 1;
                        let key = self.expression()?;
                        self.expect("]")?;
                        (key, None)
                    }
                    Some(quote @ ('"' | '\'')) => {
                        self.at += 1;
                        (Expr::String(self.string(quote)?), None)
                    }
                    Some(c) if c.is_ascii_digit() => (self.number()?, None),
                    _ => {
                        let name = self.name()?;
                        (Expr::String(name.clone()), Some(name))
                    }
                };
                let value = if self.eat(":") {
                    self.expression()?
                } else if let Some(name) = shorthand {
                    Expr::Name(name)
                } else {
                    bail!("object property lacks a value");
                };
                properties.push(Property::Entry(key, value));
            }
            if !self.eat(",") {
                self.expect("}")?;
                break;
            }
        }
        Ok(Expr::Object(properties))
    }
    /// The next string character, or `None` at the closing quote.
    fn character(&mut self, quote: char, raw: bool) -> Result<Option<String>> {
        let mut chars = self.text[self.at..].chars();
        let Some(first) = chars.next() else {
            bail!("unterminated string");
        };
        self.at += first.len_utf8();
        if first == quote {
            return Ok(None);
        }
        if first != '\\' || raw {
            return Ok(Some(first.into()));
        }
        let Some(escaped) = chars.next() else {
            bail!("unterminated string");
        };
        self.at += escaped.len_utf8();
        Ok(Some(match escaped {
            'n' => "\n".into(),
            't' => "\t".into(),
            'r' | '\n' => String::new(),
            'b' | 'f' | 'v' => " ".into(),
            '0' => String::new(),
            'x' => self.escape(2)?.into(),
            'u' => self.unicode()?.into(),
            other => other.into(),
        }))
    }
    fn escape(&mut self, digits: usize) -> Result<char> {
        let code = self.hex(digits)?;
        char::from_u32(code).ok_or_else(|| anyhow::anyhow!("invalid character escape"))
    }
    fn hex(&mut self, digits: usize) -> Result<u32> {
        let text = self
            .text
            .get(self.at..self.at + digits)
            .filter(|t| t.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| anyhow::anyhow!("invalid character escape"))?;
        self.at += digits;
        Ok(u32::from_str_radix(text, 16)?)
    }
    fn unicode(&mut self) -> Result<char> {
        if self.text[self.at..].starts_with('{') {
            let end = self.text[self.at..]
                .find('}')
                .ok_or_else(|| anyhow::anyhow!("invalid character escape"))?;
            self.at += 1;
            let value = self.escape(end - 1)?;
            self.at += 1;
            return Ok(value);
        }
        let first = self.hex(4)?;
        if (0xd800..0xdc00).contains(&first) && self.text[self.at..].starts_with("\\u") {
            self.at += 2;
            let second = self.hex(4)?;
            ensure!(
                (0xdc00..0xe000).contains(&second),
                "invalid character escape"
            );
            return char::from_u32(0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00))
                .ok_or_else(|| anyhow::anyhow!("invalid character escape"));
        }
        char::from_u32(first).ok_or_else(|| anyhow::anyhow!("invalid character escape"))
    }
    fn string(&mut self, quote: char) -> Result<String> {
        let mut out = String::new();
        while let Some(text) = self.character(quote, false)? {
            out.push_str(&text);
        }
        Ok(out)
    }
    fn template(&mut self, raw: bool) -> Result<Expr> {
        let mut parts = Vec::new();
        let mut literal = String::new();
        loop {
            if self.text[self.at..].starts_with("${") {
                self.at += 2;
                parts.push(Expr::String(std::mem::take(&mut literal)));
                parts.push(self.expression()?);
                self.expect("}")?;
            } else if let Some(text) = self.character('`', raw)? {
                literal.push_str(&text);
            } else {
                parts.push(Expr::String(literal));
                return Ok(Expr::Template(parts));
            }
        }
    }
}
