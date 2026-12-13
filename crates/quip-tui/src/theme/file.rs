//! Theme files: JSON with an optional byte order mark, checked against the upstream schema with
//! its messages (`validateThemeJson`), then resolved as the upstream `createTheme` does.

use super::{
    Appearance,
    color::{self, ColorValue},
    tokens::{Slot, TOKEN_COUNT, TOKENS},
};
use crate::palette::StyleTable;
use ratatui::style::Style;
use serde_json::{Map, Value};
use std::{io::Read, path::Path};

/// Theme files larger than this are skipped (Quip's bound; upstream has none).
pub(crate) const MAX_FILE_BYTES: u64 = 256 * 1024;
/// Theme names longer than this fail validation (Quip's bound; upstream has none).
pub(crate) const MAX_NAME_BYTES: usize = 1024;
/// The keys a theme document may have.
pub(crate) const ROOT_KEYS: [&str; 6] =
    ["$schema", "name", "appearance", "vars", "colors", "export"];
/// The keys `export` may have.
pub(crate) const EXPORT_KEYS: [&str; 3] = ["pageBg", "cardBg", "infoBg"];

/// A theme file after validation, variable resolution and fallbacks.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ResolvedTheme {
    pub(crate) name: String,
    /// The declared appearance, else the one detected from the theme's own colors. `None` means
    /// the theme has no colors to judge by and follows the terminal.
    pub(crate) appearance: Option<Appearance>,
    colors: [ColorValue; TOKEN_COUNT],
    export: ExportColors,
}

/// The upstream `getThemeExportColors`: the optional HTML export colors, as hex where upstream converts them
/// and verbatim otherwise.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ExportColors {
    pub(crate) page_bg: Option<String>,
    pub(crate) card_bg: Option<String>,
    pub(crate) info_bg: Option<String>,
}

impl ResolvedTheme {
    /// The color of the token at `index` in [`TOKENS`].
    // Tests compare these with the upstream colors; an HTML export that adopts theme colors reads them
    // and `export` (design Q10).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn color(&self, index: usize) -> ColorValue {
        self.colors[index]
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn export(&self) -> &ExportColors {
        &self.export
    }

    /// One style per token: foreground tokens set `fg`, background tokens set `bg`, and the
    /// terminal default resets the color, as the upstream `39m` and `49m` do inside a styled panel.
    pub(crate) fn style_table(&self, truecolor: bool) -> StyleTable {
        let mut table = [Style::default(); crate::palette::ROLE_COUNT];
        for (token, color) in TOKENS.iter().zip(self.colors) {
            let color = color.terminal(truecolor);
            table[token.role()] = match token.slot {
                Slot::Foreground => Style::new().fg(color),
                Slot::Background => Style::new().bg(color),
            };
        }
        table
    }
}

/// Read at most [`MAX_FILE_BYTES`] from a regular file.
pub(crate) fn read(path: &Path) -> Result<Vec<u8>, String> {
    let metadata = std::fs::metadata(path).map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err("not a regular file".into());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err("theme file exceeds 256 KiB".into());
    }
    Ok(bytes)
}

/// Parse, validate and resolve one theme document, as the upstream `loadThemeFromPath` does. Invalid
/// UTF-8 is replaced, as Node's decoder replaces it, and one leading byte order mark is dropped.
/// Unlike `JSON.parse`, serde_json refuses lone surrogate escapes, numbers beyond `f64` and
/// nesting deeper than 128, so those files fail to parse here (see docs/development.md).
pub(crate) fn parse(label: &str, bytes: &[u8]) -> Result<ResolvedTheme, String> {
    let text = String::from_utf8_lossy(bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let document: Value = serde_json::from_str(text)
        .map_err(|error| format!("Failed to parse theme {label}: {error}"))?;
    validate(label, &document)?;
    resolve(&document)
}

/// The upstream `validateThemeJson`.
fn validate(label: &str, document: &Value) -> Result<(), String> {
    if let Some(name) = document.get("name").and_then(Value::as_str)
        && name.contains('/')
    {
        return Err(format!(
            "Invalid theme name \"{name}\": theme names cannot contain \"/\" because it is reserved for automatic light/dark theme settings."
        ));
    }
    let mut errors = Errors::default();
    schema::root(&mut errors, document);
    if errors.list.is_empty() {
        return Ok(());
    }
    let mut missing = Vec::new();
    let mut other = Vec::new();
    for error in errors.list {
        match error.message {
            Message::MissingTokens(tokens) => missing.extend(tokens),
            Message::Text(message) => other.push(format!(
                "  - {}: {message}",
                if error.path.is_empty() {
                    "/"
                } else {
                    &error.path
                }
            )),
        }
    }
    missing.sort_unstable();
    missing.dedup();
    let mut message = format!("Invalid theme \"{label}\":\n");
    if !missing.is_empty() {
        message.push_str("\nMissing required color tokens:\n");
        let lines: Vec<_> = missing.iter().map(|token| format!("  - {token}")).collect();
        message.push_str(&lines.join("\n"));
        message.push_str("\n\nPlease add these colors to your theme's \"colors\" object.");
        message.push_str("\nSee the built-in themes (dark.json, light.json) for reference values.");
    }
    if !other.is_empty() {
        message.push_str("\n\nOther errors:\n");
        message.push_str(&other.join("\n"));
    }
    Err(message)
}

/// The errors typebox collects for the upstream schema, in its order and with its cap.
#[derive(Default)]
struct Errors {
    list: Vec<Error>,
}

struct Error {
    path: String,
    message: Message,
}

enum Message {
    Text(String),
    /// A `required` error on `/colors`, which upstream lists separately.
    MissingTokens(Vec<&'static str>),
}

impl Errors {
    /// typebox stops collecting after eight errors (`maxErrors`).
    const CAPACITY: usize = 8;

    fn full(&self) -> bool {
        self.list.len() >= Self::CAPACITY
    }

    fn add(&mut self, path: &str, message: impl Into<String>) {
        self.push(path, Message::Text(message.into()));
    }

    fn push(&mut self, path: &str, message: Message) {
        if !self.full() {
            self.list.push(Error {
                path: path.to_owned(),
                message,
            });
        }
    }
}

/// A hand port of the upstream typebox schema, visiting keywords in typebox's order: `type`, then for
/// objects `required`, `additionalProperties`, `patternProperties` and `properties`, then for
/// strings `pattern`, for numbers `maximum` and `minimum`, then `const` and `anyOf`. Each
/// `anyOf` branch collects into its own list; if every branch fails, their errors are copied in
/// order, followed by the `anyOf` error.
mod schema {
    use super::{
        EXPORT_KEYS as EXPORT, Errors, MAX_NAME_BYTES, Message, ROOT_KEYS as ROOT, Value,
        js_entries,
    };
    use crate::theme::tokens::TOKENS;

    pub(super) fn root(errors: &mut Errors, value: &Value) {
        let Some(map) = object(errors, "", value) else {
            return;
        };
        let missing: Vec<_> = ["name", "colors"]
            .into_iter()
            .filter(|key| !map.contains_key(*key))
            .collect();
        if !missing.is_empty() {
            errors.add(
                "",
                format!("must have required properties {}", missing.join(", ")),
            );
        }
        additional(errors, "", map, &ROOT);
        if let Some(value) = map.get("$schema") {
            string(errors, "/$schema", value);
        }
        if let Some(value) = map.get("name") {
            name(errors, value);
        }
        if let Some(value) = map.get("appearance") {
            appearance(errors, value);
        }
        if let Some(value) = map.get("vars")
            && let Some(vars) = object(errors, "/vars", value)
        {
            // `patternProperties: { "^.*$": … }`: JavaScript's `.` skips line terminators, so
            // upstream leaves variables whose names contain one unchecked.
            for (key, value) in js_entries(vars) {
                if !key.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
                    color_value(errors, &format!("/vars/{key}"), value);
                }
            }
        }
        if let Some(value) = map.get("colors")
            && let Some(colors) = object(errors, "/colors", value)
        {
            let missing: Vec<_> = TOKENS
                .iter()
                .filter(|token| token.fallback.is_none() && !colors.contains_key(token.name))
                .map(|token| token.name)
                .collect();
            if !missing.is_empty() {
                errors.push("/colors", Message::MissingTokens(missing));
            }
            let names = TOKENS.each_ref().map(|token| token.name);
            additional(errors, "/colors", colors, &names);
            for token in &TOKENS {
                if let Some(value) = colors.get(token.name) {
                    color_value(errors, &format!("/colors/{}", token.name), value);
                }
            }
        }
        if let Some(value) = map.get("export")
            && let Some(export) = object(errors, "/export", value)
        {
            additional(errors, "/export", export, &EXPORT);
            for key in EXPORT {
                if let Some(value) = export.get(key) {
                    color_value(errors, &format!("/export/{key}"), value);
                }
            }
        }
    }

    /// `type: "object"`. typebox skips a property schema entirely once the list is full.
    fn object<'a>(
        errors: &mut Errors,
        path: &str,
        value: &'a Value,
    ) -> Option<&'a serde_json::Map<String, Value>> {
        if errors.full() {
            return None;
        }
        let map = value.as_object();
        if map.is_none() {
            errors.add(path, "must be object");
        }
        map
    }

    /// `additionalProperties: false`
    fn additional(
        errors: &mut Errors,
        path: &str,
        map: &serde_json::Map<String, Value>,
        known: &[&str],
    ) {
        let mut extra = false;
        for (key, _) in js_entries(map) {
            if !known.contains(&key.as_str()) {
                extra = true;
                errors.add(&format!("{path}/{key}"), "schema is false");
            }
        }
        if extra {
            errors.add(path, "must not have additional properties");
        }
    }

    fn string(errors: &mut Errors, path: &str, value: &Value) {
        if !errors.full() && !value.is_string() {
            errors.add(path, "must be string");
        }
    }

    /// `{ type: "string", pattern: "^[^/]+$" }`, plus Quip's length bound where typebox would
    /// check `maxLength`. Names with `/` were refused before the schema ran.
    fn name(errors: &mut Errors, value: &Value) {
        if errors.full() {
            return;
        }
        let Some(name) = value.as_str() else {
            errors.add("/name", "must be string");
            return;
        };
        if name.len() > MAX_NAME_BYTES {
            errors.add("/name", format!("must be at most {MAX_NAME_BYTES} bytes"));
        }
        if name.is_empty() {
            errors.add("/name", "must match pattern \"^[^/]+$\"");
        }
    }

    /// `anyOf: [{ type: "string", const: "dark" }, { type: "string", const: "light" }]`
    fn appearance(errors: &mut Errors, value: &Value) {
        if errors.full() {
            return;
        }
        let branches = ["dark", "light"].map(|constant| {
            let mut branch = Vec::new();
            if !value.is_string() {
                branch.push("must be string");
            }
            if value.as_str() != Some(constant) {
                branch.push("must be equal to constant");
            }
            branch
        });
        any_of(errors, "/appearance", branches);
    }

    /// The upstream color value: `anyOf: [{ type: "string" }, { type: "integer", minimum: 0, maximum: 255 }]`.
    fn color_value(errors: &mut Errors, path: &str, value: &Value) {
        if errors.full() {
            return;
        }
        let string = if value.is_string() {
            Vec::new()
        } else {
            vec!["must be string"]
        };
        let mut integer = Vec::new();
        // JavaScript has one number type, so an integer-valued float is an integer.
        let number = value.as_f64();
        if !number.is_some_and(|number| number.fract() == 0.0) {
            integer.push("must be integer");
        }
        if let Some(number) = number {
            if number > 255.0 {
                integer.push("must be <= 255");
            }
            if number < 0.0 {
                integer.push("must be >= 0");
            }
        }
        any_of(errors, path, [string, integer]);
    }

    /// If any branch is clean the value passes. Otherwise each branch's errors are copied in
    /// order, followed by the `anyOf` error.
    fn any_of<const N: usize>(errors: &mut Errors, path: &str, branches: [Vec<&'static str>; N]) {
        if branches.iter().any(Vec::is_empty) {
            return;
        }
        for message in branches.into_iter().flatten() {
            errors.add(path, message);
        }
        errors.add(path, "must match a schema in anyOf");
    }
}

/// Object entries in JavaScript's property order: array-index keys ascending, then the rest in
/// insertion order. typebox reports additional properties in this order.
fn js_entries(map: &Map<String, Value>) -> Vec<(&String, &Value)> {
    fn array_index(key: &str) -> Option<u32> {
        if key.is_empty()
            || (key.len() > 1 && key.starts_with('0'))
            || !key.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        key.parse::<u32>().ok().filter(|index| *index < u32::MAX)
    }
    let mut entries: Vec<_> = map.iter().collect();
    // A stable sort keeps insertion order among the non-index keys.
    entries.sort_by_key(|(key, _)| array_index(key).map_or((1, 0), |index| (0, index)));
    entries
}

/// The upstream `createTheme`: resolve variables for every token in file order, fill the optional
/// tokens from their fallbacks, then parse foreground colors before background colors.
fn resolve(document: &Value) -> Result<ResolvedTheme, String> {
    let empty = Map::new();
    let vars = document
        .get("vars")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let colors = document
        .get("colors")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let mut values: [Option<&Value>; TOKEN_COUNT] = [None; TOKEN_COUNT];
    let mut order = Vec::with_capacity(TOKEN_COUNT);
    for (key, value) in js_entries(colors) {
        let index = super::tokens::find(key).expect("validation admits only known tokens");
        values[index] = Some(resolve_reference(value, vars)?);
        order.push(index);
    }
    for (index, token) in TOKENS.iter().enumerate() {
        if values[index].is_none()
            && let Some(fallback) = token.fallback
        {
            values[index] = values[super::tokens::find(fallback).expect("fallbacks are tokens")];
            order.push(index);
        }
    }
    let mut resolved = [ColorValue::Default; TOKEN_COUNT];
    let mut concrete = [Vec::new(), Vec::new()];
    for slot in [Slot::Foreground, Slot::Background] {
        for &index in order.iter().filter(|&&index| TOKENS[index].slot == slot) {
            let value = values[index].expect("validation requires every token without a fallback");
            resolved[index] = token_color(value)?;
            if resolved[index] != ColorValue::Default {
                concrete[usize::from(slot == Slot::Background)].push(resolved[index]);
            }
        }
    }
    let declared = match document.get("appearance").and_then(Value::as_str) {
        Some("dark") => Some(Appearance::Dark),
        Some("light") => Some(Appearance::Light),
        _ => None,
    };
    Ok(ResolvedTheme {
        name: document
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        appearance: declared.or_else(|| detect_appearance(&concrete[0], &concrete[1])),
        colors: resolved,
        export: export_colors(document, vars),
    })
}

/// The upstream `resolveVarRefs`: numbers, `""`, `#…`, `okhsl(…` and `oklch(…` are literal colors and
/// anything else names a variable. Chains are followed without a depth limit.
fn resolve_reference<'a>(
    value: &'a Value,
    vars: &'a Map<String, Value>,
) -> Result<&'a Value, String> {
    let mut visited = std::collections::HashSet::new();
    let mut value = value;
    loop {
        let name = match value {
            Value::Number(_) => return Ok(value),
            Value::String(text) if is_literal(text) => return Ok(value),
            Value::String(name) => name.as_str(),
            // Only variables whose names contain a line break escape validation (see `schema`),
            // and upstream fails on their non-color values with these JavaScript errors.
            Value::Null => {
                return Err("Cannot read properties of null (reading 'startsWith')".into());
            }
            _ => return Err("value.startsWith is not a function".into()),
        };
        if visited.contains(name) {
            return Err(format!("Circular variable reference detected: {name}"));
        }
        let Some(next) = vars.get(name) else {
            // The upstream `name in vars` also finds the members every object inherits, and then fails
            // on the function or object it reads instead of a color.
            if OBJECT_PROTOTYPE.contains(&name) {
                return Err("value.startsWith is not a function".into());
            }
            return Err(format!("Variable reference not found: {name}"));
        };
        value = next;
        visited.insert(name);
    }
}

/// The own properties of JavaScript's `Object.prototype` (Node 26), which a JSON object inherits.
const OBJECT_PROTOTYPE: [&str; 12] = [
    "constructor",
    "__defineGetter__",
    "__defineSetter__",
    "hasOwnProperty",
    "__lookupGetter__",
    "__lookupSetter__",
    "isPrototypeOf",
    "propertyIsEnumerable",
    "toString",
    "valueOf",
    "__proto__",
    "toLocaleString",
];

fn is_literal(text: &str) -> bool {
    let function = |name: &str| {
        text.as_bytes()
            .get(..name.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(name.as_bytes()))
    };
    text.is_empty() || text.starts_with('#') || function("oklch(") || function("okhsl(")
}

/// A resolved token value as the upstream `Theme` constructor reads it.
fn token_color(value: &Value) -> Result<ColorValue, String> {
    match value {
        Value::String(text) if text.is_empty() => Ok(ColorValue::Default),
        Value::String(text) => color::parse(text),
        value => color::indexed(value.as_f64().unwrap_or(f64::NAN)),
    }
}

/// The upstream `detectAppearance`: compare the average lightness of the foreground and background
/// colors. Palette indexes 0-15 follow the user's terminal, so they are left out.
fn detect_appearance(foregrounds: &[ColorValue], backgrounds: &[ColorValue]) -> Option<Appearance> {
    let average = |colors: &[ColorValue]| {
        let fixed: Vec<f64> = colors
            .iter()
            .filter(|color| !matches!(color, ColorValue::Indexed(0..=15)))
            .filter_map(|color| color.lightness())
            .collect();
        (!fixed.is_empty())
            .then(|| fixed.iter().fold(0.0, |sum, value| sum + value) / fixed.len() as f64)
    };
    let dark = match (average(foregrounds), average(backgrounds)) {
        (Some(foreground), Some(background)) => background < foreground,
        (None, Some(background)) => background < 0.5,
        (Some(foreground), None) => foreground > 0.5,
        (None, None) => return None,
    };
    Some(if dark {
        Appearance::Dark
    } else {
        Appearance::Light
    })
}

/// The upstream `getThemeExportColors`. Any failure drops all three colors, as its `catch` does.
fn export_colors(document: &Value, vars: &Map<String, Value>) -> ExportColors {
    let Some(export) = document.get("export").and_then(Value::as_object) else {
        return ExportColors::default();
    };
    let color = |key: &str| -> Result<Option<String>, String> {
        let Some(value) = export.get(key) else {
            return Ok(None);
        };
        Ok(match resolve_reference(value, vars)? {
            Value::Number(number) => color::indexed(number.as_f64().unwrap_or(f64::NAN))?.hex(),
            Value::String(text) if text.is_empty() => None,
            Value::String(text)
                if text
                    .as_bytes()
                    .get(..6)
                    .is_some_and(|head| head.eq_ignore_ascii_case(b"okhsl(")) =>
            {
                color::parse(text)?.hex()
            }
            Value::String(text) => Some(text.clone()),
            _ => None,
        })
    };
    (|| {
        Ok::<_, String>(ExportColors {
            page_bg: color("pageBg")?,
            card_bg: color("cardBg")?,
            info_bg: color("infoBg")?,
        })
    })()
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal(name: &str) -> Value {
        let colors: Map<String, Value> = TOKENS
            .iter()
            .filter(|token| token.fallback.is_none())
            .map(|token| (token.name.to_owned(), Value::from("#123456")))
            .collect();
        serde_json::json!({ "name": name, "colors": colors })
    }

    #[test]
    fn names_are_bounded_at_1024_bytes() {
        let name = "n".repeat(MAX_NAME_BYTES);
        let theme = parse("ok.json", minimal(&name).to_string().as_bytes()).unwrap();
        assert_eq!(theme.name, name);
        let error = parse(
            "long.json",
            minimal(&format!("{name}n")).to_string().as_bytes(),
        )
        .unwrap_err();
        assert_eq!(
            error,
            "Invalid theme \"long.json\":\n\n\nOther errors:\n  - /name: must be at most 1024 bytes"
        );
    }

    #[test]
    fn files_are_bounded_at_256_kib() {
        let load = |path: &Path| parse(&path.to_string_lossy(), &read(path)?);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("big.json");
        let mut document = minimal("big");
        let padding =
            MAX_FILE_BYTES as usize - document.to_string().len() - r#","vars":{"pad":""}"#.len();
        document["vars"] = serde_json::json!({ "pad": "#".repeat(padding) });
        std::fs::write(&path, document.to_string()).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), MAX_FILE_BYTES);
        assert_eq!(load(&path).unwrap().name, "big");

        document["vars"]["pad"] = Value::from("#".repeat(padding + 1));
        std::fs::write(&path, document.to_string()).unwrap();
        assert_eq!(load(&path).unwrap_err(), "theme file exceeds 256 KiB");
        assert_eq!(load(directory.path()).unwrap_err(), "not a regular file");
    }

    #[test]
    fn long_variable_chains_resolve_and_cycles_are_named() {
        let mut document = minimal("chain");
        let mut vars = Map::new();
        for index in 0..10_000 {
            vars.insert(format!("v{index}"), Value::from(format!("v{}", index + 1)));
        }
        vars.insert("v10000".into(), Value::from("#abcdef"));
        document["vars"] = Value::Object(vars);
        document["colors"]["accent"] = Value::from("v0");
        let theme = parse("chain.json", document.to_string().as_bytes()).unwrap();
        assert_eq!(theme.color(0).hex().as_deref(), Some("#abcdef"));

        document["vars"]["v10000"] = Value::from("v5000");
        assert_eq!(
            parse("cycle.json", document.to_string().as_bytes()).unwrap_err(),
            "Circular variable reference detected: v5000"
        );
    }

    #[test]
    fn style_tables_follow_token_slots() {
        let mut document = minimal("styles");
        document["colors"]["accent"] = Value::from(196);
        document["colors"]["text"] = Value::from("");
        document["colors"]["selectedBg"] = Value::from("#ff0000");
        let table = parse("styles.json", document.to_string().as_bytes())
            .unwrap()
            .style_table(false);
        let role = |name| table[crate::palette::role_index(name).unwrap()];
        assert_eq!(
            role("accent"),
            Style::new().fg(ratatui::style::Color::Indexed(196))
        );
        assert_eq!(role("text"), Style::new().fg(ratatui::style::Color::Reset));
        assert_eq!(
            role("selectedBg"),
            Style::new().bg(ratatui::style::Color::Indexed(196))
        );
        assert_eq!(
            role("searchMatchBg"),
            Style::new().bg(ratatui::style::Color::Indexed(196))
        );
        assert_eq!(table[0], Style::default());
    }
}
