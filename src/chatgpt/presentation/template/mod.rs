//! Expand native response templates into plain component markup.
//!
//! Constants, loops, conditions and computed values are resolved from literals
//! captured in the same Message. The result is the markup language the
//! component converter already reads. Whatever cannot be resolved keeps a
//! native expression in place, which the converter reports as unavailable.
mod evaluate;
pub(super) mod scan;
mod syntax;

use super::{bindings::Bindings, is_rich};
use anyhow::{Result, ensure};
use evaluate::{Evaluator, Scope, Value};
use serde_json::Value as Json;
use std::borrow::Cow;
use syntax::{Each, Expr, Pattern};

const MAX_DEPTH: usize = 48;
const MAX_OUTPUT: usize = 8 << 20;

enum Node<'a> {
    Raw(&'a str),
    /// Literal text that must not be read as markup.
    Escaped(&'a str),
    /// Language and source of a `<CodeBlock>`.
    Code(&'a str, &'a str),
    Expression(&'a str, Option<Expr>),
    Tag(Tag<'a>),
    Button(Option<Expr>, Vec<Node<'a>>),
    Declarations(Vec<(Pattern, Expr)>),
    Each(Option<Each>, Vec<Node<'a>>, Vec<Node<'a>>),
    /// Conditions with their bodies; `None` is `{:else}`.
    If(Vec<(Option<Result<Expr>>, Vec<Node<'a>>)>),
}

struct Tag<'a> {
    source: &'a str,
    name: &'a str,
    attributes: Vec<Attribute<'a>>,
}
enum Attribute<'a> {
    Raw(&'a str),
    Computed(&'a str, &'a str, Option<Expr>),
}

enum Stop<'a> {
    End,
    Else(Option<&'a str>),
    Close(&'a str),
}

fn tag_name(token: &str) -> &str {
    let body = token.strip_prefix('<').unwrap_or(token);
    let body = body.strip_prefix('/').unwrap_or(body);
    let end = body
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        .count();
    &body[..end]
}

struct Parser<'a> {
    text: &'a str,
    at: usize,
    /// Start of the pending verbatim run.
    raw: usize,
    /// Open component elements, which make indentation layout, not code.
    elements: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn flush(&mut self, nodes: &mut Vec<Node<'a>>, end: usize) {
        if self.raw < end {
            nodes.push(Node::Raw(&self.text[self.raw..end]));
        }
    }
    /// A control tag alone on its line takes the whole line with it.
    fn control(&mut self, nodes: &mut Vec<Node<'a>>, end: usize) {
        let before = &self.text[self.raw..self.at];
        let margin = before.len() - before.trim_end_matches([' ', '\t']).len();
        let starts_line = self.text[..self.at - margin].ends_with('\n') || self.at == margin;
        let after = &self.text[end..];
        let blank = after.len() - after.trim_start_matches([' ', '\t', '\r']).len();
        let ends_line = after[blank..].starts_with('\n');
        if starts_line && ends_line {
            self.flush(nodes, self.at - margin);
            self.at = end + blank + 1;
        } else {
            self.flush(nodes, self.at);
            self.at = end;
        }
        self.raw = self.at;
    }
    /// Length of Markdown code starting here, which stays verbatim.
    fn code(&self) -> Option<usize> {
        let rest = &self.text[self.at..];
        let line = self.text[..self.at].rfind('\n').map_or(0, |n| n + 1);
        let margin = &self.text[line..self.at];
        for fence in ['`', '~'] {
            let ticks = rest.len() - rest.trim_start_matches(fence).len();
            if ticks == 0 {
                continue;
            }
            let run = &rest[..ticks];
            let opens = margin
                .chars()
                .all(|c| matches!(c, ' ' | '\t' | '>' | '-' | '*'));
            if ticks >= 3 && opens {
                let mut end = rest.find('\n').map_or(rest.len(), |n| n + 1);
                while end < rest.len() {
                    let next = rest[end..].find('\n').map_or(rest.len(), |n| end + n + 1);
                    let body = rest[end..next].trim_matches([' ', '\t', '>', '\r', '\n']);
                    if body.starts_with(run) && body.trim_matches(fence).is_empty() {
                        return Some(end + rest[end..next].trim_end_matches(['\r', '\n']).len());
                    }
                    end = next;
                }
                return Some(rest.len());
            }
            if fence == '`' {
                let mut from = ticks;
                while let Some(found) = rest[from..].find('`').map(|n| from + n) {
                    let length = rest[found..].len() - rest[found..].trim_start_matches('`').len();
                    if rest[from..found].contains("\n\n") {
                        break;
                    }
                    if length == ticks {
                        return Some(found + length);
                    }
                    from = found + length;
                }
            }
            return Some(ticks);
        }
        let indented = margin.is_empty() && (rest.starts_with("    ") || rest.starts_with('\t'));
        let after_blank = line == 0 || self.text[..line].ends_with("\n\n");
        if indented && after_blank && self.elements == 0 && self.depth == 0 {
            let body = rest.trim_start();
            let control = body.starts_with('{') && body[1..].starts_with(['#', '/', ':', '@']);
            if !control {
                // The block runs through its last indented line.
                let (mut end, mut from) = (0, 0);
                for line in rest.split_inclusive('\n') {
                    from += line.len();
                    if line.trim().is_empty() {
                        continue;
                    }
                    if !(line.starts_with("    ") || line.starts_with('\t')) {
                        break;
                    }
                    end = from - (line.len() - line.trim_end_matches(['\r', '\n']).len());
                }
                return Some(end);
            }
        }
        None
    }

    fn nodes(&mut self) -> Result<(Vec<Node<'a>>, Stop<'a>)> {
        ensure!(self.depth < MAX_DEPTH, "template nests too deeply");
        self.depth += 1;
        let result = self.body();
        self.depth -= 1;
        result
    }

    fn body(&mut self) -> Result<(Vec<Node<'a>>, Stop<'a>)> {
        let mut nodes = Vec::new();
        while self.at < self.text.len() {
            // `nodes` raised the depth; the outermost body is still top level.
            self.depth -= 1;
            let code = self.code();
            self.depth += 1;
            let rest = &self.text[self.at..];
            if let Some(length) = code.or_else(|| scan::math_end(rest)) {
                self.at += length;
            } else if rest.starts_with('\u{e200}') {
                // JSON inside a native marker belongs to its interpreter.
                self.at += rest.find('\u{e201}').unwrap_or(0) + 3;
            } else if let Some(escaped) = rest.strip_prefix('\\') {
                self.at += 1 + escaped.chars().next().map_or(0, char::len_utf8);
            } else if let Some(body) = rest.strip_prefix("<escape>")
                && let Some(end) = body.find("</escape>")
            {
                self.flush(&mut nodes, self.at);
                nodes.push(Node::Escaped(&body[..end]));
                self.at += "<escape>".len() + end + "</escape>".len();
                self.raw = self.at;
            } else if rest.starts_with("<CodeBlock")
                && let Some(open) = scan::tag_end(rest)
                && let Some(length) = rest[open..].find("</CodeBlock>")
            {
                self.flush(&mut nodes, self.at);
                let language = attributes(&rest["<CodeBlock".len()..open - 1])
                    .0
                    .iter()
                    .find_map(|a| match a {
                        Attribute::Raw(text) => text
                            .strip_prefix("language=")
                            .map(|v| v.trim_matches(['"', '\''])),
                        Attribute::Computed(..) => None,
                    })
                    .unwrap_or_default();
                nodes.push(Node::Code(language, &rest[open..open + length]));
                self.at += open + length + "</CodeBlock>".len();
                self.raw = self.at;
            } else if rest.starts_with('<')
                && !tag_name(rest).is_empty()
                && let Some(length) = scan::tag_end(rest)
            {
                if let Some(stop) = self.tag(&mut nodes, &rest[..length])? {
                    return Ok((nodes, stop));
                }
            } else if rest.starts_with('{')
                && let Some(end) = scan::balanced_end(self.text, self.at)
            {
                let source = self.text[self.at + 1..end - 1].trim();
                if let Some(stop) = self.braces(&mut nodes, source, end)? {
                    return Ok((nodes, stop));
                }
            } else {
                self.at += rest.chars().next().map_or(1, char::len_utf8);
            }
        }
        self.flush(&mut nodes, self.at);
        self.raw = self.at;
        Ok((nodes, Stop::End))
    }

    fn tag(&mut self, nodes: &mut Vec<Node<'a>>, source: &'a str) -> Result<Option<Stop<'a>>> {
        let name = tag_name(source);
        let end = self.at + source.len();
        if source.starts_with("</") {
            self.elements = self.elements.saturating_sub(1);
            if name == "button" {
                self.flush(nodes, self.at);
                self.at = end;
                self.raw = end;
                return Ok(Some(Stop::Close(name)));
            }
            self.at = end;
            return Ok(None);
        }
        let empty = source[..source.len() - 1].trim_end().ends_with('/');
        if !empty {
            self.elements += 1;
        }
        let (attributes, handler) = attributes(&source[1 + name.len()..source.len() - 1]);
        if name == "button" && !empty {
            self.flush(nodes, self.at);
            self.at = end;
            self.raw = end;
            let (children, stop) = self.nodes()?;
            ensure!(matches!(stop, Stop::Close("button")), "unclosed button");
            let handler = handler.and_then(|h| syntax::expression(h).ok());
            nodes.push(Node::Button(handler, children));
            return Ok(None);
        }
        if handler.is_some()
            || attributes
                .iter()
                .any(|a| matches!(a, Attribute::Computed(..)))
        {
            self.flush(nodes, self.at);
            nodes.push(Node::Tag(Tag {
                source,
                name,
                attributes,
            }));
            self.raw = end;
        }
        self.at = end;
        Ok(None)
    }

    fn braces(
        &mut self,
        nodes: &mut Vec<Node<'a>>,
        source: &'a str,
        end: usize,
    ) -> Result<Option<Stop<'a>>> {
        let keyword = source
            .split(|c: char| c.is_whitespace())
            .next()
            .unwrap_or_default();
        let rest = source[keyword.len()..].trim_start();
        match keyword {
            "@body" | "@const" => {
                self.control(nodes, end);
                let declarations = if keyword == "@const" {
                    syntax::declarations(&format!("const {rest}"))
                } else {
                    syntax::declarations(rest)
                };
                nodes.push(Node::Declarations(declarations.unwrap_or_default()));
            }
            "#each" => {
                self.control(nodes, end);
                let (body, stop) = self.nodes()?;
                let (fallback, stop) = match stop {
                    Stop::Else(None) => self.nodes()?,
                    stop => (vec![], stop),
                };
                ensure!(matches!(stop, Stop::Close("each")), "unclosed loop");
                nodes.push(Node::Each(syntax::each(rest).ok(), body, fallback));
            }
            "#if" => {
                self.control(nodes, end);
                let mut branches = Vec::new();
                let mut condition = Some(rest);
                loop {
                    let (body, stop) = self.nodes()?;
                    branches.push((condition.map(syntax::expression), body));
                    match stop {
                        Stop::Else(next) => condition = next,
                        Stop::Close("if") => break,
                        _ => anyhow::bail!("unclosed condition"),
                    }
                }
                nodes.push(Node::If(branches));
            }
            ":else" => {
                self.control(nodes, end);
                return Ok(Some(Stop::Else(
                    rest.strip_prefix("if").map(str::trim_start),
                )));
            }
            "/each" | "/if" => {
                self.control(nodes, end);
                return Ok(Some(Stop::Close(&keyword[1..])));
            }
            _ => {
                self.flush(nodes, self.at);
                nodes.push(Node::Expression(source, syntax::expression(source).ok()));
                self.at = end;
                self.raw = end;
            }
        }
        Ok(None)
    }
}

/// Split a tag's attributes, setting its event handler apart.
fn attributes(mut text: &str) -> (Vec<Attribute<'_>>, Option<&str>) {
    let mut out = Vec::new();
    let mut handler = None;
    while !text.trim_start().is_empty() {
        text = text.trim_start();
        let name = text
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'))
            .count();
        let value = text[name..]
            .strip_prefix('=')
            .map(|value| (value, text.len() - value.len()));
        let end = match value {
            Some((value, start)) if value.starts_with('{') => {
                let Some(length) = scan::balanced_end(value, 0) else {
                    break;
                };
                let key = &text[..name];
                let source = value[1..length - 1].trim();
                if key.len() > 2 && key.starts_with("on") && key.as_bytes()[2].is_ascii_uppercase()
                {
                    handler = Some(source);
                } else {
                    out.push(Attribute::Computed(
                        key,
                        source,
                        syntax::expression(source).ok(),
                    ));
                }
                text = &text[start + length..];
                continue;
            }
            Some((value, start)) if value.starts_with(['"', '\'']) => {
                let quote = &value[..1];
                match value[1..].find(quote) {
                    Some(length) => start + length + 2,
                    None => text.len(),
                }
            }
            _ if name > 0 => name,
            // Self-closing slash or text that is not an attribute.
            _ => text.chars().next().map_or(1, char::len_utf8),
        };
        out.push(Attribute::Raw(&text[..end]));
        text = &text[end..];
    }
    (out, handler)
}

/// Whether a line starting with `text` would open a Markdown block, and how
/// many bytes precede the character that must be escaped.
fn block_marker(text: &str) -> Option<usize> {
    let line = text.lines().next().unwrap_or_default();
    let spaced = |rest: &str| rest.starts_with([' ', '\t']);
    match line.as_bytes().first()? {
        b'>' => Some(0),
        b'#' => {
            let rest = line.trim_start_matches('#');
            (rest.is_empty() || spaced(rest)).then_some(0)
        }
        b'-' | b'+' if spaced(&line[1..]) => Some(0),
        marker @ (b'-' | b'=') => {
            let run = line.trim_end();
            (run.len() > 1 && run.bytes().all(|b| b == *marker)).then_some(0)
        }
        b'0'..=b'9' => {
            let digits = line.bytes().take_while(u8::is_ascii_digit).count();
            let rest = &line[digits..];
            (rest.starts_with(['.', ')']) && spaced(&rest[1..])).then_some(digits)
        }
        _ => None,
    }
}

/// Escape a value so neither Markdown nor the component converter reads it.
fn literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut previous = None;
    let mut marker = None;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let next = chars.peek().map(|(_, c)| *c);
        if matches!(previous, None | Some('\n')) {
            let body = text[at..].trim_start_matches([' ', '\t']);
            let start = text.len() - body.len();
            marker = block_marker(body).map(|offset| start + offset);
            // Whitespace collapses in markup; as an indent it would mean code.
            if start > at + 1 {
                out.push(' ');
                while chars.next_if(|(next, _)| *next < start).is_some() {}
                previous = Some(' ');
                continue;
            }
        }
        match c {
            _ if marker == Some(at) => out.extend(['\\', c]),
            '<' => out.push_str("&lt;"),
            '{' => out.push_str("&#123;"),
            '}' => out.push_str("&#125;"),
            '&' if text[at + 1..].split_once(';').is_some_and(|(name, _)| {
                !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'#')
            }) =>
            {
                out.push_str("&amp;")
            }
            '\\' | '`' | '*' | '[' | ']' | '|' => out.extend(['\\', c]),
            '~' if next == Some('~') || previous == Some('~') => out.extend(['\\', c]),
            '_' if !(previous.is_some_and(char::is_alphanumeric)
                && next.is_some_and(char::is_alphanumeric)) =>
            {
                out.extend(['\\', c])
            }
            _ => out.push(c),
        }
        previous = Some(c);
    }
    out
}
fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('"', "&quot;")
        .replace('{', "&#123;")
}

struct Renderer<'a> {
    evaluator: Evaluator<'a>,
    /// Inside `<svg>`, where values are XML and attributes must be quoted.
    svg: bool,
    /// Output across nested bodies, bounded as a whole.
    written: usize,
}

impl Renderer<'_> {
    fn unresolved(source: &str) -> String {
        // Only a plain path names the missing field. Other code is reported
        // generically: its backticks could be mistaken for Markdown code.
        let path = source
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '.' | '?'));
        if path {
            format!("{{{source}}}")
        } else {
            "{unresolved}".into()
        }
    }
    fn value(&self, expr: Option<&Expr>, scope: &Scope) -> Option<Value> {
        self.evaluator.eval(expr?, scope).ok()
    }

    fn nodes(&mut self, nodes: &[Node], scope: &Scope) -> Result<String> {
        let mut scope = scope.clone();
        let mut out = String::new();
        for node in nodes {
            self.evaluator.step()?;
            let from = out.len();
            let mut nested = 0;
            match node {
                Node::Raw(text) => {
                    self.track_svg(text);
                    out.push_str(text);
                }
                Node::Escaped(text) => out.push_str(&literal(text)),
                Node::Code(language, source) => {
                    let longest = source.split(|c| c != '`').map(str::len).max();
                    let fence = "`".repeat(longest.unwrap_or(0).max(2) + 1);
                    let source = source.trim_matches(['\r', '\n']).trim_end();
                    out.push_str(&format!("\n\n{fence}{language}\n{source}\n{fence}\n\n"));
                }
                Node::Declarations(declarations) => {
                    scope = self.evaluator.declare(declarations, &scope);
                }
                Node::Expression(source, expr) => {
                    let comment = source.starts_with("/*") && source.ends_with("*/");
                    let text = self
                        .value(expr.as_ref(), &scope)
                        .and_then(|value| value.content().ok());
                    out.push_str(&match text {
                        _ if comment => String::new(),
                        Some(text) if self.svg => xml(&text),
                        Some(text) => literal(&text),
                        // Malformed code and prose braces stay as captured.
                        None if expr.is_none() && !source.contains('`') => format!("{{{source}}}"),
                        None => Self::unresolved(source),
                    });
                }
                Node::Tag(tag) => {
                    out.push_str(&self.tag(tag, &scope));
                    self.track_svg(tag.source);
                }
                Node::Button(handler, children) => {
                    let before = self.written;
                    let label = self.nodes(children, &scope)?;
                    self.written = before;
                    out.push_str(&self.button(handler.as_ref(), &label, &scope));
                }
                Node::Each(each, body, fallback) => {
                    let scopes = each
                        .as_ref()
                        .and_then(|each| self.evaluator.each(each, &scope).ok());
                    match scopes {
                        None => {
                            out.push_str("{#each}");
                            out.push_str(&self.nodes(body, &scope)?);
                        }
                        Some(scopes) if scopes.is_empty() => {
                            out.push_str(&self.nodes(fallback, &scope)?);
                        }
                        Some(scopes) => {
                            for scope in scopes {
                                out.push_str(&self.nodes(body, &scope)?);
                            }
                        }
                    }
                    nested = out.len() - from;
                }
                Node::If(branches) => {
                    for (condition, body) in branches {
                        match condition {
                            None => {}
                            // A reader could reveal either side: keep both.
                            Some(Ok(expr)) if scope.interactive(expr) => {
                                out.push_str(&self.nodes(body, &scope)?);
                                continue;
                            }
                            Some(condition) => match self.value(condition.as_ref().ok(), &scope) {
                                Some(value) if value.truthy() => {}
                                Some(_) => continue,
                                None => {
                                    out.push_str("{#if}");
                                    out.push_str(&self.nodes(body, &scope)?);
                                    continue;
                                }
                            },
                        }
                        out.push_str(&self.nodes(body, &scope)?);
                        break;
                    }
                    nested = out.len() - from;
                }
            }
            self.written += out.len() - from - nested;
            ensure!(self.written <= MAX_OUTPUT, "template output is too large");
        }
        Ok(out)
    }

    fn track_svg(&mut self, text: &str) {
        let last = |tag: &str| text.rfind(tag);
        match (last("<svg"), last("</svg>")) {
            (None, None) => {}
            (open, close) => self.svg = open > close,
        }
    }

    fn tag(&self, tag: &Tag, scope: &Scope) -> String {
        let svg = self.svg || tag.name == "svg";
        let mut out = format!("<{}", tag.name);
        for attribute in &tag.attributes {
            match attribute {
                Attribute::Raw(text) => out.push_str(&format!(" {text}")),
                Attribute::Computed(name, source, expr) => {
                    let value = self
                        .value(expr.as_ref(), scope)
                        .and_then(|value| Some((value.json().ok()?, value)));
                    match value {
                        Some((Json::Null, _)) => {}
                        Some((Json::Object(_) | Json::Array(_) | Json::Bool(_), _)) if svg => {}
                        Some((_, value)) if svg => {
                            let text = xml(&value.string().unwrap_or_default());
                            out.push_str(&format!(" {name}=\"{text}\""));
                        }
                        Some((Json::String(text), _)) if !text.contains('"') => {
                            out.push_str(&format!(" {name}=\"{text}\""));
                        }
                        Some((json, _)) => out.push_str(&format!(" {name}={{{json}}}")),
                        None if source.contains('`') => {
                            out.push_str(&format!(" {name}={{unresolved}}"));
                        }
                        None => out.push_str(&format!(" {name}={{{source}}}")),
                    }
                }
            }
        }
        out.push('>');
        out
    }

    /// Buttons act on the live page. What survives is where one leads, or
    /// what it offers; a toggle offers nothing once hidden content is shown.
    fn button(&self, handler: Option<&Expr>, label: &str, scope: &Scope) -> String {
        let mut text = String::new();
        let mut rest = label;
        while let Some(start) = rest.find('<') {
            text.push_str(&rest[..start]);
            rest = scan::tag_end(&rest[start..]).map_or("", |end| &rest[start + end..]);
        }
        text.push_str(rest);
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let call = handler.and_then(|handler| match handler {
            Expr::Function(function) => match &function.result {
                Expr::Call(callee, arguments, _) => Some((&**callee, arguments)),
                _ => None,
            },
            _ => None,
        });
        if let Some((callee, arguments)) = call {
            let argument = arguments.first().map(|argument| &argument.value);
            if let Expr::Member(_, key, _) = callee
                && matches!(&**key, Expr::String(name) if name == "openUrl")
                && let Some(Value::String(url)) = self.value(argument, scope)
                && !url.contains('"')
            {
                let title = text.replace('"', "'");
                return format!("<Link url=\"{url}\" title=\"{title}\"/>");
            }
            if matches!(callee, Expr::Name(_)) && matches!(argument, Some(Expr::Unary('!', _))) {
                return String::new();
            }
        }
        if text.is_empty() {
            return text;
        }
        format!("<box>Button: {text}</box>")
    }
}

pub(super) fn expand<'a>(text: &'a str, native: &Json) -> Cow<'a, str> {
    if !is_rich(native) || !text.contains(['{', '<']) {
        return text.into();
    }
    let mut parser = Parser {
        text,
        at: 0,
        raw: 0,
        elements: 0,
        depth: 0,
    };
    // Unbalanced templates are not understood well enough to rewrite.
    let Ok((nodes, Stop::End)) = parser.nodes() else {
        return text.into();
    };
    let bindings = Bindings::new(native);
    let mut renderer = Renderer {
        evaluator: Evaluator::new(&bindings),
        svg: false,
        written: 0,
    };
    match renderer.nodes(&nodes, &Scope::default()) {
        Ok(expanded) => expanded.into(),
        Err(_) => text.into(),
    }
}
