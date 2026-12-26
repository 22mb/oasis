//! oasis-gen: generate API clients from OpenAPI 3.0, 3.1 or 3.2 documents.
//!
//! The pipeline is [`Documents`] (JSON/YAML files and the `$ref`s between
//! them) -> [`parse()`] (language-neutral [`ir::Api`]) -> an emitter for the
//! target language.

mod documents;
pub mod ir;
mod parse;
pub mod typescript;

pub use documents::Documents;
pub use parse::parse;

use std::fmt;

/// The language of the generated client. An emitter for another language
/// adds a variant here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    TypeScript,
}

/// Generates client source code from an OpenAPI 3.0, 3.1 or 3.2 document file in JSON or
/// YAML, following `$ref`s into other local files.
pub fn generate_file(path: &std::path::Path, lang: Lang) -> Result<String, Error> {
    convert(&Documents::from_file(path)?, lang)
}

/// Like [`generate_file`] for document text; relative `$ref`s to other files
/// resolve against the current directory.
pub fn generate(source: &str, lang: Lang) -> Result<String, Error> {
    convert(&Documents::from_text(source)?, lang)
}

/// Parses and emits, locating any error in its document.
fn convert(docs: &Documents, lang: Lang) -> Result<String, Error> {
    let locate = |e: Error| e.map_each(|e| docs.locate(e));
    let api = parse(docs).map_err(locate)?;
    emit(&api, lang).map_err(locate)
}

fn emit(api: &ir::Api, lang: Lang) -> Result<String, Error> {
    match lang {
        Lang::TypeScript => typescript::emit(api),
    }
}

/// Parses JSON or YAML text into a JSON value. A syntax error carries its
/// line and column; the caller names the file.
pub fn load(source: &str) -> Result<serde_json::Value, Error> {
    // A byte order mark is not part of the document.
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let yaml = || {
        serde_saphyr::from_str_with_options(source, yaml_options(source)).map(|Yaml(value)| value)
    };
    if !source.trim_start().starts_with('{') {
        return yaml().map_err(yaml_error);
    }
    // Input starting with `{` may be JSON or non-JSON flow-style YAML. When
    // both parsers fail, the JSON error better describes the input.
    serde_json::from_str(source).or_else(|e| yaml().map_err(|_| json_error(e)))
}

/// A JSON value read from YAML. An integer that does not fit in 64 bits becomes
/// the nearest float, as it does in a JSON document; reading into
/// [`serde_json::Value`] directly rejects it.
struct Yaml(serde_json::Value);

impl<'de> serde::Deserialize<'de> for Yaml {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Yaml, D::Error> {
        use serde::de::{MapAccess, SeqAccess, Visitor};
        use serde_json::{Map, Number, Value};
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Yaml;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any value")
            }
            fn visit_bool<E>(self, v: bool) -> Result<Yaml, E> {
                Ok(Yaml(v.into()))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Yaml, E> {
                Ok(Yaml(v.into()))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Yaml, E> {
                Ok(Yaml(v.into()))
            }
            fn visit_i128<E>(self, v: i128) -> Result<Yaml, E> {
                let number = Number::from_i128(v).map(Value::Number);
                Ok(Yaml(number.unwrap_or_else(|| (v as f64).into())))
            }
            fn visit_u128<E>(self, v: u128) -> Result<Yaml, E> {
                let number = Number::from_u128(v).map(Value::Number);
                Ok(Yaml(number.unwrap_or_else(|| (v as f64).into())))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Yaml, E> {
                Ok(Yaml(v.into()))
            }
            fn visit_str<E>(self, v: &str) -> Result<Yaml, E> {
                Ok(Yaml(v.into()))
            }
            fn visit_string<E>(self, v: String) -> Result<Yaml, E> {
                Ok(Yaml(v.into()))
            }
            fn visit_unit<E>(self) -> Result<Yaml, E> {
                Ok(Yaml(Value::Null))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut s: A) -> Result<Yaml, A::Error> {
                let mut items = Vec::new();
                while let Some(Yaml(item)) = s.next_element()? {
                    items.push(item);
                }
                Ok(Yaml(items.into()))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Yaml, A::Error> {
                let mut entries = Map::new();
                while let Some((key, Yaml(value))) = m.next_entry()? {
                    entries.insert(key, value);
                }
                Ok(Yaml(entries.into()))
            }
        }
        d.deserialize_any(V)
    }
}

/// Uses YAML 1.2 booleans only (`yes`/`no`/`on`/`off`/`y`/`n` stay strings),
/// keeps scalars that are not YAML 1.2 numbers, such as `16_9` and `0XFF`, as
/// strings, and scales node and event budgets with the input so large documents
/// load. Alias expansion keeps its default limits.
pub(crate) fn yaml_options(source: &str) -> serde_saphyr::Options {
    let defaults = serde_saphyr::Budget::default();
    serde_saphyr::options! {
        strict_booleans: true,
        allow_numeric_underscores: false,
        lowercase_radix_prefixes_only: true,
        budget: serde_saphyr::budget! {
            max_nodes: defaults.max_nodes.max(source.len()),
            max_events: defaults.max_events.max(source.len()),
        },
    }
}

fn json_error(e: serde_json::Error) -> Error {
    let message = e.to_string();
    let suffix = format!(" at line {} column {}", e.line(), e.column());
    let message = message.strip_suffix(&suffix).unwrap_or(&message);
    // serde_json counts a position before a line's first character as column 0.
    Error::new(message).at(e.line(), e.column().max(1))
}

fn yaml_error(e: serde_saphyr::Error) -> Error {
    use serde_saphyr::budget::BudgetBreach;
    use serde_saphyr::{DefaultMessageFormatter, Error as E, MessageFormatter};
    // The error itself, without the snippet and alias wrappers.
    let mut inner = &e;
    while let E::WithSnippet { error, .. } | E::AliasError { error, .. } = inner {
        inner = error;
    }
    // Replace the messages that name the library's API or print its types.
    let message = match inner {
        E::Budget {
            breach: BudgetBreach::Depth { .. },
            ..
        } => format!(
            "nested more than {} levels deep",
            serde_saphyr::Budget::default().max_depth
        ),
        E::Budget { .. } => "the document is too large or too complex".into(),
        E::DuplicateMappingKey { key: Some(k), .. } => format!("duplicate key `{k}`"),
        E::DuplicateMappingKey { key: None, .. } => "duplicate key".into(),
        E::MultipleDocuments { .. } => "more than one YAML document".into(),
        _ => DefaultMessageFormatter.format_message(inner).into_owned(),
    };
    // The text can quote the document; keep control characters out of the terminal.
    let message: String = message
        .chars()
        .flat_map(|c| {
            let escaped = c.is_control().then(|| c.escape_default());
            escaped
                .into_iter()
                .flatten()
                .chain((!c.is_control()).then_some(c))
        })
        .collect();
    let error = Error::new(message);
    match e.location() {
        Some(l) if l.line() > 0 => error.at(l.line() as usize, l.column() as usize),
        _ => error,
    }
}

/// An error in a document or in reading it. Boxed, so that the `Result`s
/// returned through every level of a document's nesting stay small.
///
/// It displays as one error. Other errors found in the same document come
/// with it; [`Error::iter`] lists them all.
#[derive(Debug)]
pub struct Error {
    details: Box<Details>,
}

#[derive(Debug)]
struct Details {
    message: String,
    /// The file the error is in, if known.
    file: Option<String>,
    /// Line and column in that file, from 1.
    position: Option<(usize, usize)>,
    /// Address of the document value the error is about, until
    /// [`Documents::locate`] turns it into a file and position.
    value: Option<usize>,
    /// Location in the document, outermost first.
    context: Vec<String>,
    /// Errors found after this one.
    more: Vec<Error>,
}

impl Error {
    pub(crate) fn new(message: impl Into<String>) -> Error {
        Error {
            details: Box::new(Details {
                message: message.into(),
                file: None,
                position: None,
                value: None,
                context: Vec::new(),
                more: Vec::new(),
            }),
        }
    }

    /// Combines errors, in the order found, into the first one. An error
    /// about the same value as an earlier one, with the same message, is left
    /// out: a schema used in several places fails in each of them.
    pub(crate) fn join(errors: Vec<Error>) -> Option<Error> {
        let mut errors = errors.into_iter();
        let mut first = errors.next()?;
        for e in errors {
            let same = |o: &Error| {
                o.details.value.is_some()
                    && o.details.value == e.details.value
                    && o.details.message == e.details.message
            };
            if !same(&first) && !first.details.more.iter().any(same) {
                first.details.more.push(e);
            }
        }
        Some(first)
    }

    /// This error, followed by the others found in the same document.
    pub fn iter(&self) -> impl Iterator<Item = &Error> {
        std::iter::once(self).chain(&self.details.more)
    }

    /// Applies `f` to this error and to each of the others.
    pub(crate) fn map_each(mut self, f: impl Fn(Error) -> Error) -> Error {
        let more = std::mem::take(&mut self.details.more);
        let mut first = f(self);
        first.details.more = more.into_iter().map(&f).collect();
        first
    }

    /// Records that the error is about document value `v`, unless a more
    /// specific value was recorded where the error originated.
    pub(crate) fn about(self, v: &serde_json::Value) -> Error {
        self.about_origin(ir::Origin::of(v))
    }

    /// Like [`Error::about`], for an emitter error about the IR node read
    /// from `origin`.
    pub(crate) fn about_origin(mut self, origin: ir::Origin) -> Error {
        if self.details.value.is_none() {
            self.details.value = origin.address();
        }
        self
    }

    pub(crate) fn at(mut self, line: usize, column: usize) -> Error {
        self.details.position = Some((line, column));
        self
    }

    pub(crate) fn in_file(mut self, file: impl Into<String>) -> Error {
        self.details.file = Some(file.into());
        self
    }

    /// Address of the document value the error is about, if recorded.
    pub(crate) fn value_address(&self) -> Option<usize> {
        self.details.value
    }

    pub(crate) fn context(mut self, location: impl Into<String>) -> Error {
        self.details.context.insert(0, location.into());
        self
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `file:line:column: `, the form editors and CI annotations recognize.
        match (&self.details.file, self.details.position) {
            (Some(file), Some((line, column))) => write!(f, "{file}:{line}:{column}: ")?,
            (Some(file), None) => write!(f, "{file}: ")?,
            (None, Some((line, column))) => write!(f, "{line}:{column}: ")?,
            (None, None) => {}
        }
        for c in &self.details.context {
            write!(f, "{c}: ")?;
        }
        f.write_str(&self.details.message)
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yaml_uses_core_schema_booleans() {
        let v = load("a: [yes, off, N, true]\n").unwrap();
        assert_eq!(v["a"], serde_json::json!(["yes", "off", "N", true]));
    }

    #[test]
    fn yaml_keeps_underscored_numbers_as_strings() {
        let v = load("a: [16_9, 1_000, 0xFF_FF, 169]\n").unwrap();
        assert_eq!(v["a"], serde_json::json!(["16_9", "1_000", "0xFF_FF", 169]));
    }

    #[test]
    fn yaml_keeps_uppercase_radix_prefixes_as_strings() {
        let v = load("a: [0XFF, 0O17, 0xFF, 0o17]\n").unwrap();
        assert_eq!(v["a"], serde_json::json!(["0XFF", "0O17", 255, 15]));
    }

    #[test]
    fn integers_beyond_64_bits_become_floats() {
        // JavaScript tools write the int64 and uint64 limits this way.
        let json = "{\"a\": [-9223372036854776000, 18446744073709552000]}";
        let yaml = "a: [-9223372036854776000, 18446744073709552000]\n";
        let want = serde_json::json!([-9223372036854775808.0, 18446744073709551616.0]);
        assert_eq!(load(json).unwrap()["a"], want);
        assert_eq!(load(yaml).unwrap()["a"], want);
        // The limits themselves stay exact.
        let v = load("a: [-9223372036854775808, 18446744073709551615]\n").unwrap();
        assert_eq!(v["a"], serde_json::json!([i64::MIN, u64::MAX]));
    }

    #[test]
    fn loads_json_and_reports_invalid_input() {
        assert_eq!(load(" {\"a\": [1]}").unwrap()["a"], serde_json::json!([1]));
        let err = load("{\"a\": ").unwrap_err().to_string();
        assert_eq!(err, "1:6: EOF while parsing a value");
        let err = load("a: [\n").unwrap_err().to_string();
        assert!(err.starts_with("1:4: "), "{err}");
        // A byte order mark does not hide JSON.
        assert!(load("\u{feff}{\"a\": 1}").is_ok());
    }

    #[test]
    fn decimals_round_to_the_nearest_value() {
        // Without serde_json's `float_roundtrip`, the JSON document gives
        // 40.24775 and 3.402823466385289e38.
        let want = serde_json::json!([40.247749999999996, 3.4028234663852886e38]);
        let json = load("{\"a\": [40.247749999999996, 3.4028234663852886e38]}").unwrap();
        assert_eq!(json["a"], want);
        let yaml = load("a: [40.247749999999996, 3.4028234663852886e38]\n").unwrap();
        assert_eq!(yaml["a"], want);
    }

    #[test]
    fn loads_flow_style_yaml() {
        let v = load("{openapi: 3.1.0, tags: [a, yes]}\n").unwrap();
        assert_eq!(
            v,
            serde_json::json!({"openapi": "3.1.0", "tags": ["a", "yes"]})
        );
    }

    #[test]
    fn large_yaml_documents_load() {
        // More nodes than serde-saphyr's default budget of 250,000.
        let source = format!("items:\n{}", "  - 1\n".repeat(300_000));
        assert_eq!(
            load(&source).unwrap()["items"].as_array().unwrap().len(),
            300_000
        );
    }
}
