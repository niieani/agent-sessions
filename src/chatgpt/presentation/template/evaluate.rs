//! Evaluate parsed template expressions over captured literals.
//!
//! Only pure functions exist here: no clock, randomness, I/O or mutation.
//! Anything else is an error, which leaves the native expression unresolved.
use super::super::bindings::Bindings;
use super::syntax::{Each, Expr, Function, Item, Pattern, Property};
use anyhow::{Context, Result, bail, ensure};
use indexmap::IndexMap;
use std::{cell::Cell, rc::Rc};

/// Work, collection and text bounds for one Message.
const MAX_STEPS: usize = 500_000;
const MAX_ITEMS: usize = 10_000;
const MAX_TEXT: usize = 1 << 20;
/// Nested evaluation across expressions and calls, sized for a 2 MiB stack.
const MAX_DEPTH: usize = 128;

#[derive(Debug, Clone)]
pub(super) enum Value {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    String(Rc<str>),
    Array(Rc<Vec<Value>>),
    Object(Rc<IndexMap<String, Value>>),
    Function(Rc<Function>, Scope),
    /// A built-in conversion or test, called or passed as a callback.
    Conversion(&'static str),
    /// A state setter: it exists, but nothing here may call it.
    Setter,
}

#[derive(Debug)]
struct Binding {
    name: String,
    value: Value,
    interactive: bool,
    outer: Scope,
}

/// An immutable chain of names. Functions capture only earlier names, so a
/// scope can never own itself.
#[derive(Debug, Clone, Default)]
pub(super) struct Scope(Option<Rc<Binding>>);

impl Drop for Scope {
    fn drop(&mut self) {
        // Unlink iteratively; long chains must not recurse on drop.
        let mut next = self.0.take();
        while let Some(binding) = next {
            next = Rc::try_unwrap(binding)
                .ok()
                .and_then(|mut binding| binding.outer.0.take());
        }
    }
}

impl Scope {
    fn find(&self, name: &str) -> Option<&Binding> {
        let mut current = self.0.as_deref();
        while let Some(binding) = current {
            if binding.name == name {
                return Some(binding);
            }
            current = binding.outer.0.as_deref();
        }
        None
    }
    pub fn with(&self, name: &str, value: Value, interactive: bool) -> Self {
        Self(Some(Rc::new(Binding {
            name: name.into(),
            value,
            interactive,
            outer: self.clone(),
        })))
    }
    /// Whether the expression depends on state a reader could change.
    pub fn interactive(&self, expr: &Expr) -> bool {
        expr.mentions(&|name| self.find(name).is_some_and(|b| b.interactive))
    }
    pub fn bind(&self, pattern: &Pattern, value: Value, interactive: bool) -> Result<Self> {
        Ok(match pattern {
            Pattern::Name(name) => self.with(name, value, interactive),
            Pattern::Array(items) => {
                let Value::Array(values) = value else {
                    bail!("cannot destructure this value as a list");
                };
                let mut scope = self.clone();
                for (index, item) in items.iter().enumerate() {
                    if let Some(item) = item {
                        let value = values.get(index).cloned().unwrap_or(Value::Undefined);
                        scope = scope.bind(item, value, interactive)?;
                    }
                }
                scope
            }
            Pattern::Object(fields) => {
                let mut scope = self.clone();
                for (key, item) in fields {
                    scope = scope.bind(item, member(&value, key)?, interactive)?;
                }
                scope
            }
        })
    }
}

fn number_text(value: f64) -> String {
    if value.is_nan() {
        "NaN".into()
    } else if value.is_infinite() {
        if value > 0. { "Infinity" } else { "-Infinity" }.into()
    } else if value == 0. {
        "0".into()
    } else {
        value.to_string()
    }
}

/// Decimal text with JavaScript's exact half-up rounding.
fn fixed(value: f64, digits: usize) -> String {
    let mut out = format!("{:.digits$}", value.abs());
    let exact = format!("{:.*}", digits + 60, value.abs());
    let tail = &exact[exact.len() - 60..];
    if tail.starts_with('5') && tail[1..].bytes().all(|b| b == b'0') {
        // An exact tie: Rust rounds to even, JavaScript rounds up.
        let kept = exact[..exact.len() - 60].trim_end_matches('.');
        if out == kept {
            let mut bytes = out.into_bytes();
            let mut carry = true;
            for byte in bytes.iter_mut().rev() {
                match byte {
                    b'.' => {}
                    b'9' => *byte = b'0',
                    _ => {
                        *byte += 1;
                        carry = false;
                        break;
                    }
                }
            }
            if carry {
                bytes.insert(0, b'1');
            }
            out = String::from_utf8(bytes).expect("decimal digits are ASCII");
        }
    }
    if value < 0. && out.bytes().any(|b| (b'1'..=b'9').contains(&b)) {
        out.insert(0, '-');
    }
    out
}

fn grouped(value: f64, minimum: usize, maximum: usize) -> String {
    let text = fixed(value, maximum);
    let (sign, text) = text.strip_prefix('-').map_or(("", &*text), |t| ("-", t));
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let mut out = String::from(sign);
    for (index, digit) in whole.chars().enumerate() {
        if index > 0 && (whole.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    let kept = fraction.trim_end_matches('0').len().max(minimum);
    if kept > 0 {
        out.push('.');
        out.push_str(&fraction[..kept]);
    }
    out
}

impl Value {
    pub fn text(text: impl AsRef<str>) -> Self {
        Self::String(text.as_ref().into())
    }
    fn list(values: Vec<Self>) -> Result<Self> {
        ensure!(values.len() <= MAX_ITEMS, "list is too long");
        Ok(Self::Array(values.into()))
    }
    pub fn truthy(&self) -> bool {
        match self {
            Self::Undefined | Self::Null => false,
            Self::Bool(value) => *value,
            Self::Number(value) => *value != 0. && !value.is_nan(),
            Self::String(value) => !value.is_empty(),
            _ => true,
        }
    }
    fn number(&self) -> Result<f64> {
        Ok(match self {
            Self::Undefined => f64::NAN,
            Self::Null => 0.,
            Self::Bool(value) => f64::from(*value),
            Self::Number(value) => *value,
            Self::String(value) => match value.trim() {
                "" => 0.,
                // Rust also reads "inf" and "nan" spellings; JavaScript does not.
                text if text
                    .bytes()
                    .any(|b| b.is_ascii_alphabetic() && b != b'e' && b != b'E') =>
                {
                    f64::NAN
                }
                text => text.parse().unwrap_or(f64::NAN),
            },
            _ => bail!("value is not numeric"),
        })
    }
    /// String conversion as in concatenation.
    pub fn string(&self) -> Result<String> {
        Ok(match self {
            Self::Undefined => "undefined".into(),
            Self::Null => "null".into(),
            Self::Bool(value) => value.to_string(),
            Self::Number(value) => number_text(*value),
            Self::String(value) => value.to_string(),
            Self::Array(values) => join(values, ",")?,
            _ => bail!("value has no text"),
        })
    }
    /// Text shown when the value is markup content.
    pub fn content(&self) -> Result<String> {
        Ok(match self {
            Self::Undefined | Self::Null | Self::Bool(_) => String::new(),
            Self::Number(value) => {
                ensure!(value.is_finite(), "result is not a finite number");
                number_text(*value)
            }
            Self::Array(values) => {
                let mut out = String::new();
                for value in values.iter() {
                    out.push_str(&value.content()?);
                    ensure!(out.len() <= MAX_TEXT, "text is too long");
                }
                out
            }
            _ => self.string()?,
        })
    }
    pub fn json(&self) -> Result<serde_json::Value> {
        use serde_json::Value as Json;
        Ok(match self {
            Self::Undefined | Self::Null => Json::Null,
            Self::Bool(value) => Json::Bool(*value),
            Self::Number(value) => {
                ensure!(value.is_finite(), "result is not a finite number");
                serde_json::from_str(&number_text(*value))?
            }
            Self::String(value) => Json::String(value.to_string()),
            Self::Array(values) => {
                Json::Array(values.iter().map(Self::json).collect::<Result<_>>()?)
            }
            Self::Object(fields) => Json::Object(
                fields
                    .iter()
                    .map(|(key, value)| Ok((key.clone(), value.json()?)))
                    .collect::<Result<_>>()?,
            ),
            _ => bail!("value has no data form"),
        })
    }
    pub fn items(&self) -> Result<&[Value]> {
        match self {
            Self::Array(values) => Ok(values),
            _ => bail!("value is not a list"),
        }
    }
}

fn join(values: &[Value], separator: &str) -> Result<String> {
    let mut out = String::new();
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            out.push_str(separator);
        }
        if !matches!(value, Value::Undefined | Value::Null) {
            out.push_str(&value.string()?);
        }
        ensure!(out.len() <= MAX_TEXT, "text is too long");
    }
    Ok(out)
}

/// Whether data nests at most `levels` deep, so recursion over it is safe.
fn shallow(value: &Value, levels: usize) -> bool {
    match value {
        Value::Array(values) => levels > 0 && values.iter().all(|v| shallow(v, levels - 1)),
        Value::Object(fields) => levels > 0 && fields.values().all(|v| shallow(v, levels - 1)),
        _ => true,
    }
}

fn strict_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Undefined, Value::Undefined) | (Value::Null, Value::Null) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Number(a), Value::Number(b)) => a == b,
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Array(a), Value::Array(b)) => Rc::ptr_eq(a, b),
        (Value::Object(a), Value::Object(b)) => Rc::ptr_eq(a, b),
        _ => false,
    }
}

fn loose_equal(a: &Value, b: &Value) -> Result<bool> {
    let nullish = |v: &Value| matches!(v, Value::Undefined | Value::Null);
    Ok(match (a, b) {
        _ if nullish(a) || nullish(b) => nullish(a) && nullish(b),
        (Value::Number(_) | Value::Bool(_), Value::String(_) | Value::Number(_))
        | (Value::String(_) | Value::Number(_), Value::Bool(_))
        | (Value::String(_), Value::Number(_)) => a.number()? == b.number()?,
        _ => strict_equal(a, b),
    })
}

fn member(value: &Value, key: &str) -> Result<Value> {
    Ok(match value {
        Value::Undefined | Value::Null => bail!("missing value has no {key}"),
        Value::Object(fields) => fields.get(key).cloned().unwrap_or(Value::Undefined),
        Value::Array(values) if key == "length" => Value::Number(values.len() as f64),
        Value::Array(values) => key
            .parse::<usize>()
            .ok()
            .and_then(|index| values.get(index).cloned())
            .unwrap_or(Value::Undefined),
        Value::String(text) if key == "length" => Value::Number(text.encode_utf16().count() as f64),
        Value::String(text) => match key.parse::<usize>() {
            Ok(index) => text
                .chars()
                .nth(index)
                .map_or(Value::Undefined, |c| Value::text(c.to_string())),
            Err(_) => Value::Undefined,
        },
        _ => bail!("value has no fields"),
    })
}

/// Resolve a possibly negative, possibly absent slice bound.
fn bound(value: Option<&Value>, length: usize, default: usize) -> Result<usize> {
    let position = match value {
        None | Some(Value::Undefined) => return Ok(default),
        Some(value) => value.number()?.trunc(),
    };
    Ok(if position.is_nan() {
        0
    } else if position < 0. {
        (length as f64 + position).max(0.) as usize
    } else {
        position.min(length as f64) as usize
    })
}

/// A dotted path of plain names, as native data bindings use.
fn path(expr: &Expr) -> Option<(&str, String)> {
    match expr {
        Expr::Name(name) => Some((name, name.clone())),
        Expr::Member(value, key, _) => {
            let (root, path) = path(value)?;
            let Expr::String(key) = &**key else {
                return None;
            };
            Some((root, format!("{path}.{key}")))
        }
        _ => None,
    }
}

pub(super) struct Evaluator<'a> {
    bindings: &'a Bindings,
    steps: Cell<usize>,
    depth: Cell<usize>,
}

impl<'a> Evaluator<'a> {
    pub fn new(bindings: &'a Bindings) -> Self {
        Self {
            bindings,
            steps: Cell::new(0),
            depth: Cell::new(0),
        }
    }
    /// Account for work; fails once the Message exhausts its budget.
    pub fn step(&self) -> Result<()> {
        self.steps.set(self.steps.get() + 1);
        ensure!(self.steps.get() <= MAX_STEPS, "template is too expensive");
        Ok(())
    }

    /// Bind declarations in order. One unsupported declaration leaves only
    /// the expressions that use it unresolved.
    pub fn declare(&self, declarations: &[(Pattern, Expr)], scope: &Scope) -> Scope {
        let mut scope = scope.clone();
        for (pattern, expr) in declarations {
            let bound = if let Expr::Call(callee, arguments, _) = expr
                && path(callee).is_some_and(|(_, p)| {
                    matches!(p.as_str(), "DIL.useState" | "React.useState" | "useState")
                }) {
                let initial = match arguments.first() {
                    Some(argument) => self.eval(&argument.value, &scope),
                    None => Ok(Value::Undefined),
                };
                initial.and_then(|value| {
                    let state = Value::list(vec![value, Value::Setter])?;
                    scope.bind(pattern, state, true)
                })
            } else {
                self.eval(expr, &scope)
                    .and_then(|value| scope.bind(pattern, value, scope.interactive(expr)))
            };
            if let Ok(next) = bound {
                scope = next;
            }
        }
        scope
    }

    pub fn each(&self, each: &Each, scope: &Scope) -> Result<Vec<Scope>> {
        let interactive = scope.interactive(&each.source);
        self.eval(&each.source, scope)?
            .items()?
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let scope = scope.bind(&each.item, value.clone(), interactive)?;
                Ok(match &each.index {
                    Some(name) => scope.with(name, Value::Number(index as f64), false),
                    None => scope,
                })
            })
            .collect()
    }

    pub fn eval(&self, expr: &Expr, scope: &Scope) -> Result<Value> {
        self.step()?;
        ensure!(self.depth.get() < MAX_DEPTH, "evaluation nests too deeply");
        self.depth.set(self.depth.get() + 1);
        let result = match expr {
            Expr::Binary(..) => self.chain(expr, scope),
            _ => self.eval_one(expr, scope),
        };
        self.depth.set(self.depth.get() - 1);
        result
    }

    /// Operator chains nest to the left, so fold them from the first operand.
    fn chain(&self, expr: &Expr, scope: &Scope) -> Result<Value> {
        let mut first = expr;
        let mut rest = Vec::new();
        while let Expr::Binary(operator, left, right) = first {
            rest.push((*operator, &**right));
            first = left;
        }
        let mut value = self.eval(first, scope)?;
        for (operator, right) in rest.into_iter().rev() {
            self.step()?;
            let settled = match operator {
                "&&" => !value.truthy(),
                "||" => value.truthy(),
                "??" => !matches!(value, Value::Undefined | Value::Null),
                _ => false,
            };
            if !settled {
                let right = self.eval(right, scope)?;
                value = self.binary(operator, value, right)?;
            }
        }
        Ok(value)
    }

    fn eval_one(&self, expr: &Expr, scope: &Scope) -> Result<Value> {
        Ok(match expr {
            Expr::Undefined => Value::Undefined,
            Expr::Null => Value::Null,
            Expr::Bool(value) => Value::Bool(*value),
            Expr::Number(value) => Value::Number(*value),
            Expr::String(value) => Value::text(value),
            Expr::Name(name) => match scope.find(name) {
                Some(binding) => binding.value.clone(),
                None => match name.as_str() {
                    "Boolean" => Value::Conversion("Boolean"),
                    "Number" => Value::Conversion("Number"),
                    "String" => Value::Conversion("String"),
                    "NaN" => Value::Number(f64::NAN),
                    "Infinity" => Value::Number(f64::INFINITY),
                    _ => bail!("{name} is not captured"),
                },
            },
            Expr::Template(parts) => {
                let mut out = String::new();
                for part in parts {
                    out.push_str(&self.eval(part, scope)?.string()?);
                    ensure!(out.len() <= MAX_TEXT, "text is too long");
                }
                Value::text(out)
            }
            Expr::Array(items) => Value::list(self.items(items, scope)?)?,
            Expr::Object(properties) => {
                let mut fields = IndexMap::new();
                for property in properties {
                    match property {
                        Property::Spread(value) => match self.eval(value, scope)? {
                            Value::Object(other) => {
                                fields.extend(other.iter().map(|(k, v)| (k.clone(), v.clone())))
                            }
                            Value::Undefined | Value::Null => {}
                            _ => bail!("cannot spread this value"),
                        },
                        Property::Entry(key, value) => {
                            fields
                                .insert(self.eval(key, scope)?.string()?, self.eval(value, scope)?);
                        }
                    }
                }
                Value::Object(fields.into())
            }
            Expr::Member(value, key, optional) => {
                if let Some((root, path)) = path(expr)
                    && scope.find(root).is_none()
                {
                    return match path.as_str() {
                        "Math.PI" => Ok(Value::Number(std::f64::consts::PI)),
                        "Math.E" => Ok(Value::Number(std::f64::consts::E)),
                        "Number.isFinite" => Ok(Value::Conversion("isFinite")),
                        "Number.isInteger" => Ok(Value::Conversion("isInteger")),
                        _ => self
                            .bindings
                            .expression(&path)
                            .map(Value::text)
                            .with_context(|| format!("{path} is not captured")),
                    };
                }
                let value = self.eval(value, scope)?;
                if *optional && matches!(value, Value::Undefined | Value::Null) {
                    Value::Undefined
                } else {
                    member(&value, &self.eval(key, scope)?.string()?)?
                }
            }
            Expr::Call(callee, arguments, optional) => {
                let arguments = self.items(arguments, scope)?;
                if let Expr::Member(object, key, optional_member) = &**callee {
                    let name = self.eval(key, scope)?.string()?;
                    if let Expr::Name(root) = &**object
                        && scope.find(root).is_none()
                    {
                        return self.global(root, &name, &arguments);
                    }
                    let object = self.eval(object, scope)?;
                    if (*optional_member || *optional)
                        && matches!(object, Value::Undefined | Value::Null)
                    {
                        return Ok(Value::Undefined);
                    }
                    if let Value::Object(fields) = &object
                        && let Some(function) = fields.get(&name)
                    {
                        return self.call(function, &arguments);
                    }
                    return self.method(&object, &name, &arguments);
                }
                if let Expr::Name(name) = &**callee
                    && scope.find(name).is_none()
                {
                    return self.global("", name, &arguments);
                }
                self.call(&self.eval(callee, scope)?, &arguments)?
            }
            Expr::Function(function) => Value::Function(function.clone(), scope.clone()),
            Expr::Unary(operator, value) => {
                let value = self.eval(value, scope)?;
                match operator {
                    '!' => Value::Bool(!value.truthy()),
                    '-' => Value::Number(-value.number()?),
                    _ => Value::Number(value.number()?),
                }
            }
            Expr::Conditional(test, yes, no) => {
                let branch = if self.eval(test, scope)?.truthy() {
                    yes
                } else {
                    no
                };
                self.eval(branch, scope)?
            }
            Expr::Binary(..) => self.chain(expr, scope)?,
        })
    }

    fn items(&self, items: &[Item], scope: &Scope) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        for item in items {
            let value = self.eval(&item.value, scope)?;
            if item.spread {
                out.extend_from_slice(value.items()?);
            } else {
                out.push(value);
            }
            ensure!(out.len() <= MAX_ITEMS, "list is too long");
        }
        Ok(out)
    }

    fn binary(&self, operator: &str, a: Value, b: Value) -> Result<Value> {
        let text = |v: &Value| matches!(v, Value::String(_) | Value::Array(_));
        Ok(match operator {
            "&&" | "||" | "??" => b,
            "===" => Value::Bool(strict_equal(&a, &b)),
            "!==" => Value::Bool(!strict_equal(&a, &b)),
            "==" => Value::Bool(loose_equal(&a, &b)?),
            "!=" => Value::Bool(!loose_equal(&a, &b)?),
            "+" if text(&a) || text(&b) => {
                let joined = a.string()? + &b.string()?;
                ensure!(joined.len() <= MAX_TEXT, "text is too long");
                Value::text(joined)
            }
            "<" | ">" | "<=" | ">=" => {
                let order = match (&a, &b) {
                    (Value::String(a), Value::String(b)) => Some(a.cmp(b)),
                    _ => a.number()?.partial_cmp(&b.number()?),
                };
                Value::Bool(order.is_some_and(|order| match operator {
                    "<" => order.is_lt(),
                    ">" => order.is_gt(),
                    "<=" => order.is_le(),
                    _ => order.is_ge(),
                }))
            }
            _ => {
                let (a, b) = (a.number()?, b.number()?);
                Value::Number(match operator {
                    "+" => a + b,
                    "-" => a - b,
                    "*" => a * b,
                    "/" => a / b,
                    "%" => a % b,
                    "**" => a.powf(b),
                    _ => bail!("unsupported operator"),
                })
            }
        })
    }

    fn call(&self, function: &Value, arguments: &[Value]) -> Result<Value> {
        self.step()?;
        match function {
            Value::Conversion(name) => self.global("", name, arguments),
            Value::Function(function, scope) => {
                let mut scope = scope.clone();
                for (index, pattern) in function.params.iter().enumerate() {
                    let value = arguments.get(index).cloned().unwrap_or(Value::Undefined);
                    scope = scope.bind(pattern, value, false)?;
                }
                self.eval(&function.result, &self.declare(&function.constants, &scope))
            }
            _ => bail!("value is not a pure function"),
        }
    }

    fn global(&self, object: &str, name: &str, arguments: &[Value]) -> Result<Value> {
        let first = arguments.first().unwrap_or(&Value::Undefined);
        Ok(match (object, name) {
            ("", "Boolean") => Value::Bool(first.truthy()),
            ("", "Number") if arguments.is_empty() => Value::Number(0.),
            ("", "Number") => Value::Number(first.number()?),
            ("", "String") => Value::text(first.string()?),
            ("" | "Number", "parseFloat" | "parseInt") => {
                let text = first.string()?;
                let text = text.trim();
                let end = text
                    .char_indices()
                    .find(|(i, c)| {
                        !(c.is_ascii_digit()
                            || (*i == 0 && matches!(c, '-' | '+'))
                            || (*c == '.' && name == "parseFloat" && !text[..*i].contains('.')))
                    })
                    .map_or(text.len(), |(i, _)| i);
                Value::Number(text[..end].parse().unwrap_or(f64::NAN))
            }
            ("" | "Number", "isNaN") => Value::Bool(first.number()?.is_nan()),
            ("" | "Number", "isFinite") => Value::Bool(first.number()?.is_finite()),
            ("" | "Number", "isInteger") => {
                Value::Bool(matches!(first, Value::Number(n) if n.fract() == 0.))
            }
            ("", "encodeURIComponent") => {
                let mut out = String::new();
                for byte in first.string()?.bytes() {
                    if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
                        out.push(byte.into());
                    } else {
                        out.push_str(&format!("%{byte:02X}"));
                    }
                }
                Value::text(out)
            }
            ("Math", _) => Value::Number(math(name, arguments)?),
            ("Object", "keys") => match first {
                Value::Object(fields) => Value::list(fields.keys().map(Value::text).collect())?,
                _ => bail!("value has no fields"),
            },
            ("Object", "values") => match first {
                Value::Object(fields) => Value::list(fields.values().cloned().collect())?,
                _ => bail!("value has no fields"),
            },
            ("Object", "entries") => match first {
                Value::Object(fields) => Value::list(
                    fields
                        .iter()
                        .map(|(k, v)| Value::list(vec![Value::text(k), v.clone()]))
                        .collect::<Result<_>>()?,
                )?,
                _ => bail!("value has no fields"),
            },
            ("Array", "isArray") => Value::Bool(matches!(first, Value::Array(_))),
            ("Array", "from") => {
                let items = match first {
                    Value::Array(values) => values.to_vec(),
                    Value::String(text) => {
                        text.chars().map(|c| Value::text(c.to_string())).collect()
                    }
                    Value::Object(_) => {
                        let length = member(first, "length")?.number()?;
                        ensure!(length <= MAX_ITEMS as f64, "list is too long");
                        vec![Value::Undefined; length as usize]
                    }
                    _ => bail!("value is not a list"),
                };
                match arguments.get(1) {
                    Some(function) => self.map(&items, function)?,
                    None => Value::list(items)?,
                }
            }
            _ => bail!("{object}.{name} is unsupported"),
        })
    }

    fn map(&self, values: &[Value], function: &Value) -> Result<Value> {
        let mut out = Vec::with_capacity(values.len());
        for (index, value) in values.iter().enumerate() {
            out.push(self.call(function, &[value.clone(), Value::Number(index as f64)])?);
        }
        Value::list(out)
    }

    fn position(&self, values: &[Value], test: &Value, wanted: bool) -> Result<Option<usize>> {
        for (index, value) in values.iter().enumerate() {
            let arguments = [value.clone(), Value::Number(index as f64)];
            if self.call(test, &arguments)?.truthy() == wanted {
                return Ok(Some(index));
            }
        }
        Ok(None)
    }

    fn method(&self, object: &Value, name: &str, arguments: &[Value]) -> Result<Value> {
        self.step()?;
        let first = arguments.first().unwrap_or(&Value::Undefined);
        match object {
            Value::Array(values) => self.array_method(values, name, first, arguments),
            Value::String(text) => string_method(text, name, first, arguments),
            Value::Number(value) => {
                ensure!(value.is_finite(), "result is not a finite number");
                let digits = |value: &Value| -> Result<usize> {
                    let digits = value.number()?;
                    ensure!((0. ..=20.).contains(&digits), "unsupported precision");
                    Ok(digits as usize)
                };
                Ok(Value::text(match name {
                    "toFixed" if matches!(first, Value::Undefined) => fixed(*value, 0),
                    "toFixed" => fixed(*value, digits(first)?),
                    "toString" if arguments.is_empty() => number_text(*value),
                    "toLocaleString" => {
                        ensure!(
                            matches!(first, Value::Undefined)
                                || matches!(first, Value::String(locale) if &**locale == "en-US"),
                            "unsupported locale"
                        );
                        let (mut minimum, mut maximum) = (0, None);
                        if let Some(Value::Object(options)) = arguments.get(1) {
                            for (key, value) in options.iter() {
                                match key.as_str() {
                                    "minimumFractionDigits" => minimum = digits(value)?,
                                    "maximumFractionDigits" => maximum = Some(digits(value)?),
                                    _ => bail!("unsupported number format"),
                                }
                            }
                        }
                        let maximum = maximum.unwrap_or(minimum.max(3));
                        ensure!(minimum <= maximum, "invalid number format");
                        grouped(*value, minimum, maximum)
                    }
                    _ => bail!("number method {name} is unsupported"),
                }))
            }
            _ => bail!("method {name} is unsupported"),
        }
    }

    fn array_method(
        &self,
        values: &Rc<Vec<Value>>,
        name: &str,
        first: &Value,
        arguments: &[Value],
    ) -> Result<Value> {
        let index_value = |index: Option<usize>| Value::Number(index.map_or(-1., |i| i as f64));
        Ok(match name {
            "map" => self.map(values, first)?,
            "flatMap" => {
                let mapped = self.map(values, first)?;
                self.array_method(
                    &Rc::new(mapped.items()?.to_vec()),
                    "flat",
                    &Value::Undefined,
                    &[],
                )?
            }
            "flat" => {
                let mut out = Vec::new();
                for value in values.iter() {
                    match value {
                        Value::Array(inner) => out.extend_from_slice(inner),
                        other => out.push(other.clone()),
                    }
                    ensure!(out.len() <= MAX_ITEMS, "list is too long");
                }
                Value::list(out)?
            }
            "filter" => {
                let mut out = Vec::new();
                for (index, value) in values.iter().enumerate() {
                    if self
                        .call(first, &[value.clone(), Value::Number(index as f64)])?
                        .truthy()
                    {
                        out.push(value.clone());
                    }
                }
                Value::list(out)?
            }
            "find" => self
                .position(values, first, true)?
                .map_or(Value::Undefined, |i| values[i].clone()),
            "findIndex" => index_value(self.position(values, first, true)?),
            "some" => Value::Bool(self.position(values, first, true)?.is_some()),
            "every" => Value::Bool(self.position(values, first, false)?.is_none()),
            "includes" => Value::Bool(values.iter().any(|v| strict_equal(v, first))),
            "indexOf" => index_value(values.iter().position(|v| strict_equal(v, first))),
            "reduce" => {
                let mut rest = values.iter().enumerate();
                let mut total = match arguments.get(1) {
                    Some(initial) => initial.clone(),
                    None => rest
                        .next()
                        .context("cannot reduce an empty list")?
                        .1
                        .clone(),
                };
                for (index, value) in rest {
                    total =
                        self.call(first, &[total, value.clone(), Value::Number(index as f64)])?;
                    // Folding is the one way to nest data deeper than source.
                    if index % 64 == 0 {
                        ensure!(shallow(&total, 128), "value nests too deeply");
                    }
                }
                total
            }
            "join" if arguments.is_empty() => Value::text(join(values, ",")?),
            "join" => Value::text(join(values, &first.string()?)?),
            "slice" => {
                let start = bound(Some(first), values.len(), 0)?;
                let end = bound(arguments.get(1), values.len(), values.len())?;
                Value::list(values.get(start..end).unwrap_or_default().to_vec())?
            }
            "concat" => {
                let mut out = values.to_vec();
                for argument in arguments {
                    match argument {
                        Value::Array(more) => out.extend_from_slice(more),
                        other => out.push(other.clone()),
                    }
                }
                Value::list(out)?
            }
            "reverse" => Value::list(values.iter().rev().cloned().collect())?,
            "sort" => {
                // Comparators may be inconsistent, which std sorts may reject.
                let mut out: Vec<Value> = Vec::with_capacity(values.len());
                for value in values.iter() {
                    let mut at = out.len();
                    while at > 0 {
                        self.step()?;
                        let after = if matches!(first, Value::Undefined) {
                            out[at - 1].string()? > value.string()?
                        } else {
                            self.call(first, &[out[at - 1].clone(), value.clone()])?
                                .number()?
                                > 0.
                        };
                        if !after {
                            break;
                        }
                        at -= 1;
                    }
                    out.insert(at, value.clone());
                }
                Value::list(out)?
            }
            _ => bail!("list method {name} is unsupported"),
        })
    }
}

fn math(name: &str, arguments: &[Value]) -> Result<f64> {
    let numbers = arguments
        .iter()
        .map(Value::number)
        .collect::<Result<Vec<_>>>()?;
    let extreme = |start: f64, pick: fn(f64, f64) -> f64| {
        numbers.iter().fold(start, |a, b| {
            if a.is_nan() || b.is_nan() {
                f64::NAN
            } else {
                pick(a, *b)
            }
        })
    };
    let x = numbers.first().copied().unwrap_or(f64::NAN);
    let y = numbers.get(1).copied().unwrap_or(f64::NAN);
    Ok(match name {
        "abs" => x.abs(),
        "ceil" => x.ceil(),
        "floor" => x.floor(),
        // Halves round towards positive infinity, unlike `f64::round`.
        "round" if x.fract().abs() == 0.5 => x.ceil(),
        "round" => x.round(),
        "trunc" => x.trunc(),
        "sign" if x == 0. || x.is_nan() => x,
        "sign" => x.signum(),
        "sqrt" => x.sqrt(),
        "cbrt" => x.cbrt(),
        "pow" => x.powf(y),
        "exp" => x.exp(),
        "log" => x.ln(),
        "log10" => x.log10(),
        "log2" => x.log2(),
        "sin" => x.sin(),
        "cos" => x.cos(),
        "tan" => x.tan(),
        "asin" => x.asin(),
        "acos" => x.acos(),
        "atan" => x.atan(),
        "atan2" => x.atan2(y),
        "hypot" => numbers.iter().fold(0., |a: f64, b| a.hypot(*b)),
        "max" => extreme(f64::NEG_INFINITY, f64::max),
        "min" => extreme(f64::INFINITY, f64::min),
        _ => bail!("Math.{name} is unsupported"),
    })
}

fn string_method(text: &str, name: &str, first: &Value, arguments: &[Value]) -> Result<Value> {
    Ok(match name {
        "toString" => Value::text(text),
        "toUpperCase" => Value::text(text.to_uppercase()),
        "toLowerCase" => Value::text(text.to_lowercase()),
        "trim" => Value::text(text.trim()),
        "includes" => Value::Bool(text.contains(&first.string()?)),
        "startsWith" => Value::Bool(text.starts_with(&first.string()?)),
        "endsWith" => Value::Bool(text.ends_with(&first.string()?)),
        "slice" => {
            let chars: Vec<char> = text.chars().collect();
            let start = bound(Some(first), chars.len(), 0)?;
            let end = bound(arguments.get(1), chars.len(), chars.len())?;
            Value::text(
                chars
                    .get(start..end)
                    .unwrap_or_default()
                    .iter()
                    .collect::<String>(),
            )
        }
        "split" => {
            let separator = first.string()?;
            Value::list(if separator.is_empty() {
                text.chars().map(|c| Value::text(c.to_string())).collect()
            } else {
                text.split(&separator).map(Value::text).collect()
            })?
        }
        "replace" | "replaceAll" => {
            let (Value::String(from), Some(Value::String(to))) = (first, arguments.get(1)) else {
                bail!("unsupported replacement");
            };
            ensure!(
                !from.is_empty() && !to.contains('$'),
                "unsupported replacement"
            );
            let count = if name == "replace" { 1 } else { usize::MAX };
            ensure!(
                text.len() + text.matches(&**from).count() * to.len() <= MAX_TEXT,
                "text is too long"
            );
            Value::text(text.replacen(&**from, to, count))
        }
        "padStart" | "padEnd" => {
            let width = first.number()?;
            ensure!(width <= 1_000., "text is too long");
            let fill = match arguments.get(1) {
                Some(fill) => fill.string()?,
                None => " ".into(),
            };
            let missing = (width as usize).saturating_sub(text.chars().count());
            let padding: String = fill.chars().cycle().take(missing).collect();
            Value::text(if name == "padStart" {
                padding + text
            } else {
                text.to_owned() + &padding
            })
        }
        "repeat" => {
            let count = first.number()?;
            ensure!(
                count >= 0. && count * text.len() as f64 <= MAX_TEXT as f64,
                "text is too long"
            );
            Value::text(text.repeat(count as usize))
        }
        _ => bail!("text method {name} is unsupported"),
    })
}
