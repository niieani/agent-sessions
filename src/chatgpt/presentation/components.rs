//! Tokenize native rich-content markup, never evaluate its JavaScript.
pub(super) use super::template::scan::tag_end;
use super::{
    Presentation,
    bindings::{Bindings, field_label, humanize},
    citations::{self, Citations},
    template::scan::{balanced_end, math_end},
};
use crate::model::ReferenceKind;
use serde_json::Value;
use std::collections::BTreeMap;
mod layout;

pub(super) fn normalize_layout(text: &str, native: &Value) -> String {
    layout::normalize(text, native)
}

fn attributes(mut text: &str) -> BTreeMap<String, (String, bool)> {
    let mut out = BTreeMap::new();
    while !text.trim_start().is_empty() {
        text = text.trim_start();
        let n = text
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            .count();
        if n == 0 {
            break;
        }
        let key = &text[..n];
        text = text[n..].trim_start();
        if !text.starts_with('=') {
            break;
        }
        text = text[1..].trim_start();
        match text.as_bytes().first().copied() {
            Some(q @ (b'"' | b'\'')) => {
                let Some(n) = text[1..].find(q as char).map(|i| i + 1) else {
                    break;
                };
                out.insert(key.into(), (text[1..n].into(), false));
                text = &text[n + 1..];
            }
            Some(b'{') => {
                let Some(n) = balanced_end(text, 0) else {
                    break;
                };
                out.insert(key.into(), (text[1..n - 1].into(), true));
                text = &text[n..];
            }
            _ => break,
        }
    }
    out
}
fn unresolved(p: &mut Presentation, artifact: &str, kind: &str, label: &str) -> String {
    p.issues.push(kind.into());
    p.source_link(label, artifact, ReferenceKind::Label)
}

fn component_label(name: &str, attrs: &BTreeMap<String, (String, bool)>) -> String {
    for key in ["title", "label"] {
        if let Some((value, false)) = attrs.get(key) {
            return value.clone();
        }
    }
    for key in ["content", "data"] {
        if let Some((value, true)) = attrs.get(key)
            && let Ok(data) = serde_json::from_str::<Value>(value)
            && let Some(label) = data
                .pointer("/meta/title")
                .or_else(|| data.get("title"))
                .or_else(|| data.get("label"))
                .and_then(Value::as_str)
        {
            return label.into();
        }
    }
    humanize(name)
}

struct List {
    /// The next number, or `None` for bullets.
    number: Option<usize>,
}

/// Converts the prose fragments of one Message. Inline code splits prose, so
/// open structures must survive from one fragment to the next.
pub(super) struct Converter<'a> {
    bindings: Bindings,
    artifact: &'a str,
    citations: &'a Citations,
    rich: bool,
    /// Text already precedes this fragment.
    started: bool,
    lists: Vec<List>,
    /// Cells so far in the open table row.
    cells: Option<usize>,
    in_cell: bool,
    header: bool,
}

impl<'a> Converter<'a> {
    pub fn new(native: &Value, artifact: &'a str, citations: &'a Citations) -> Self {
        Self {
            bindings: Bindings::new(native),
            artifact,
            citations,
            rich: super::is_rich(native),
            started: false,
            lists: vec![],
            cells: None,
            in_cell: false,
            header: false,
        }
    }

    fn paragraph(&self, out: &mut String) {
        if self.in_cell {
            if !out.ends_with(' ') {
                out.push(' ');
            }
            return;
        }
        if item_start(out) {
            return;
        }
        out.truncate(out.trim_end().len());
        if !out.is_empty() || self.started {
            out.push_str("\n\n");
        }
    }
    /// Start a list item directly under the previous one.
    fn item(&self, out: &mut String, marker: &str) {
        out.truncate(out.trim_end().len());
        if out.is_empty() && self.started {
            // Inline code ended the previous fragment, on a line of its own.
            out.push('\n');
        } else if !out.is_empty() {
            let last = out.rsplit('\n').next().unwrap_or_default().trim_start();
            let listed = last.starts_with("- ")
                || last
                    .split_once(". ")
                    .is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            out.push_str(if listed { "\n" } else { "\n\n" });
        }
        out.push_str(marker);
    }

    pub fn convert(&mut self, text: &str, p: &mut Presentation) -> String {
        let out = self.fragment(text, p);
        self.started |= !out.trim().is_empty() || !text.is_empty();
        out
    }

    /// Structure and controls. `None` leaves the tag to the caller.
    fn structure(
        &mut self,
        name: &str,
        close: bool,
        attrs: &BTreeMap<String, (String, bool)>,
        out: &mut String,
    ) -> Option<()> {
        let value = |key: &str| {
            attrs
                .get(key)
                .map(|(v, _)| v.as_str())
                .filter(|v| !v.is_empty())
        };
        match name {
            "spacer" => {
                if !out.ends_with(char::is_whitespace) {
                    out.push(' ');
                }
            }
            "checkbox" if !close => {
                let checked = value("checked") == Some("true");
                self.item(out, if checked { "- [x] " } else { "- [ ] " });
            }
            "radio" if !close => self.item(out, "- "),
            "list" if !close => {
                self.paragraph(out);
                self.lists.push(List {
                    number: (value("marker") == Some("number")).then_some(1),
                });
            }
            "list" => {
                self.lists.pop();
                self.paragraph(out);
            }
            "list-item" if !close => {
                let marker = match self.lists.last_mut() {
                    Some(List { number: Some(n) }) => {
                        *n += 1;
                        format!("{}. ", *n - 1)
                    }
                    _ => "- ".into(),
                };
                self.item(out, &marker);
            }
            "checkbox" | "radio" | "list-item" => out.push_str("\n\n"),
            "table" => {
                self.paragraph(out);
                self.header = !close;
            }
            "table-row" if !close => {
                out.truncate(out.trim_end().len());
                out.push_str(if self.header { "\n\n|" } else { "\n|" });
                self.cells = Some(0);
            }
            "table-row" => {
                let cells = self.cells.take().unwrap_or_default();
                if std::mem::take(&mut self.header) {
                    out.push_str("\n|");
                    out.push_str(&"---|".repeat(cells));
                }
                out.push('\n');
            }
            "table-cell" if self.cells.is_some() => {
                if close {
                    out.truncate(out.trim_end().len());
                    out.push_str(" |");
                    self.cells = self.cells.map(|n| n + 1);
                } else {
                    out.truncate(out.trim_end().len());
                    out.push(' ');
                }
                self.in_cell = !close;
            }
            "segmented-control" if !close => {
                let selected = value("value");
                let options: Vec<Value> = serde_json::from_str(value("options")?).ok()?;
                self.paragraph(out);
                for option in options {
                    let label = option["label"].as_str()?;
                    let chosen = selected.is_some() && option["value"].as_str() == selected;
                    self.item(out, "- ");
                    out.push_str(label);
                    if chosen {
                        out.push_str(" (selected)");
                    }
                }
                out.push_str("\n\n");
            }
            "slider" if !close => {
                let (now, low, high) = (value("value")?, value("min")?, value("max")?);
                self.paragraph(out);
                out.push_str(&format!("Slider: {now} (from {low} to {high})\n\n"));
            }
            "input" if !close => {
                self.paragraph(out);
                if let Some(text) = value("value") {
                    out.push_str(&format!("Input: {text}"));
                } else if let Some(text) = value("placeholder") {
                    out.push_str(&format!("Input (empty): {text}"));
                } else {
                    out.push_str("Input (empty)");
                }
                out.push_str("\n\n");
            }
            "math" if !close => {
                let (math, false) = attrs.get("value")? else {
                    return None;
                };
                out.push_str(&format!("${math}$"));
            }
            _ => return None,
        }
        Some(())
    }

    fn fragment(&mut self, text: &str, p: &mut Presentation) -> String {
        let (artifact, citations) = (self.artifact, self.citations);
        let mut out = String::new();
        let mut cursor = 0;
        while cursor < text.len() {
            let tail = &text[cursor..];
            if tail.starts_with('')
                && let Some(end) = tail.find('').map(|end| end + ''.len_utf8())
            {
                // JSON inside a native marker belongs to its marker interpreter.
                out.push_str(&tail[..end]);
                cursor += end;
                continue;
            }
            if tail.starts_with('<')
                && let Some(end) = tag_end(tail)
            {
                let token = &tail[1..end - 1];
                let close = token.starts_with('/');
                let trimmed = token.trim_start_matches('/');
                let n = trimmed
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                    .count();
                let name = &trimmed[..n];
                if self.rich && n > 0 {
                    let attrs = attributes(trimmed[n..].trim_end_matches('/'));
                    if self.structure(name, close, &attrs, &mut out).is_some() {
                        cursor += end;
                        continue;
                    }
                    match name {
                        "Entity" if !close => {
                            let id = attrs.get("ref").map(|(v, _)| v.as_str());
                            let resolved = match attrs.get("value") {
                                Some((value, false)) => Some(value.clone()),
                                value => self.bindings.entity(value.map(|(v, _)| v.as_str()), id),
                            };
                            out.push_str(&if let Some(value) = resolved {
                                p.source_link(&value, artifact, ReferenceKind::Label)
                            } else {
                                let category = attrs
                                    .get("category")
                                    .map(|(v, _)| v.as_str())
                                    .unwrap_or("entity");
                                unresolved(
                                    p,
                                    artifact,
                                    "unresolved-component-binding",
                                    &format!("Unresolved {category}"),
                                )
                            });
                        }
                        "Link" if !close => {
                            let value = |key: &str| {
                                attrs.get(key).and_then(|(v, expression)| {
                                    if *expression {
                                        self.bindings.expression(v)
                                    } else {
                                        Some(v.clone())
                                    }
                                })
                            };
                            let label = value("title").unwrap_or_else(|| "Link".into());
                            out.push_str(&if let Some(url) =
                                value("url").and_then(|v| citations::url(&v))
                            {
                                p.source_link(&label, &url, ReferenceKind::Label)
                            } else {
                                unresolved(p, artifact, "unresolved-component-link", &label)
                            });
                        }
                        "icon" | "Icon" if !close => {
                            let icon = attrs.get("name").map(|(v, _)| v.as_str()).unwrap_or("");
                            out.push_str(match icon {
                                "check" | "check-circle" | "check-circle-2" | "checkmark"
                                | "Check" => "✓",
                                "x" | "x-circle" | "close" | "X" => "✗",
                                "warning" | "alert-triangle" => "⚠",
                                _ => "",
                            });
                            if !matches!(
                                icon,
                                "check"
                                    | "check-circle"
                                    | "check-circle-2"
                                    | "checkmark"
                                    | "Check"
                                    | "x"
                                    | "x-circle"
                                    | "close"
                                    | "X"
                                    | "warning"
                                    | "alert-triangle"
                            ) {
                                out.push_str(&unresolved(
                                    p,
                                    artifact,
                                    "unsupported-icon",
                                    &format!("Unsupported symbol: {icon}"),
                                ));
                            }
                        }
                        "AsyncImage" if !close => {
                            let label = attrs
                                .get("ref")
                                .and_then(|(id, _)| self.bindings.name(id))
                                .map(|name| format!("Image: {name}"))
                                .unwrap_or_else(|| "Image reference".into());
                            out.push_str(&p.source_link(&label, artifact, ReferenceKind::Label));
                        }
                        "Cite" | "MemoryCite" if !close => {
                            let ids =
                                attrs.get("ref").map(|(v, _)| vec![v.clone()]).or_else(|| {
                                    attrs.get("refs").and_then(|(v, _)| {
                                        serde_json::from_str::<Vec<String>>(v).ok()
                                    })
                                });
                            let resolved = ids.and_then(|ids| citations.resolve(&ids, p));
                            out.push_str(&resolved.unwrap_or_else(|| {
                                unresolved(
                                    p,
                                    artifact,
                                    "unresolved-component-citation",
                                    "Sources unavailable",
                                )
                            }));
                        }
                        "grid" | "grid-item" | "title" | "box" | "row" | "text" | "caption"
                        | "badge" | "span" | "div" | "p" | "card" | "col" | "form" | "label"
                        | "radio-group" => {
                            if matches!(
                                name,
                                "grid"
                                    | "grid-item"
                                    | "title"
                                    | "box"
                                    | "row"
                                    | "text"
                                    | "caption"
                                    | "div"
                                    | "p"
                                    | "card"
                                    | "col"
                                    | "form"
                                    | "label"
                                    | "radio-group"
                            ) {
                                self.paragraph(&mut out);
                            }
                        }
                        "bold" | "strong" => out.push_str("**"),
                        "italic" | "em" => out.push('*'),
                        "divider" | "br" => out.push_str("\n\n"),
                        _ if close => {}
                        _ => out.push_str(&unresolved(
                            p,
                            artifact,
                            &format!("unsupported-component:{name}"),
                            &component_label(name, &attrs),
                        )),
                    }
                    cursor += end;
                    continue;
                }
            }
            if self.rich
                && tail.starts_with('{')
                && let Some(end) = balanced_end(tail, 0)
            {
                let expression = &tail[1..end - 1];
                out.push_str(&self.bindings.expression(expression).unwrap_or_else(|| {
                    unresolved(
                        p,
                        artifact,
                        "unresolved-expression",
                        &field_label(expression),
                    )
                }));
                cursor += end;
                continue;
            }
            if self.rich
                && let Some(end) = math_end(tail)
            {
                out.push_str(&tail[..end]);
                cursor += end;
                continue;
            }
            let ch = tail.chars().next().unwrap();
            match ch {
                _ if self.rich && ch.is_whitespace() && item_start(&out) => {}
                '\n' if self.in_cell => out.push(' '),
                '\n' if self.rich && out.ends_with("\n\n") => {}
                _ => out.push(ch),
            }
            cursor += ch.len_utf8();
        }
        citations.replace(&out, p, artifact)
    }
}

/// Whether the text ends in a list marker still waiting for its content.
fn item_start(text: &str) -> bool {
    let last = text.rsplit('\n').next().unwrap_or_default();
    matches!(last, "- " | "- [ ] " | "- [x] ")
        || last
            .strip_suffix(". ")
            .is_some_and(|n| !n.is_empty() && n.len() <= 3 && n.bytes().all(|b| b.is_ascii_digit()))
}
