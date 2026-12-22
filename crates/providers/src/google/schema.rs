//! JSON Schema -> Gemini's `Schema` type.
//!
//! `responseSchema` and a function declaration's `parameters` take a subset
//! of the OpenAPI 3.0 schema object, on the Gemini API and on Vertex AI: one
//! `type` per schema, `nullable`, string `enum`s, `anyOf`, inclusive bounds,
//! and no references. OpenAI clients send full JSON Schema (pydantic and zod
//! emit `$defs` / `$ref`, `const` and `["string", "null"]`), so
//! [`gemini_schema`] rewrites what has an equivalent:
//!
//! * `$ref` is inlined (a recursive one is cut to its type);
//! * `type: [T, "null"]` and a `null` branch of `anyOf` become `nullable`;
//! * several types become an `anyOf`; `oneOf` becomes `anyOf`; `allOf` is
//!   merged into its parent;
//! * a string `const` becomes a one-value `enum`, a numeric one its bounds;
//! * exclusive bounds become inclusive ones.
//!
//! Every other keyword is dropped with a `debug` trace: the schema Gemini
//! enforces may be looser than the client's, never different.

use std::collections::HashSet;

use lumen_core::ProviderError;
use serde_json::{json, Map, Value};

/// What the conversion may add to the schemas of one request, in units of
/// about one byte of the result. Definitions that refer to each other several
/// times grow exponentially once inlined, and a request holds many schemas,
/// so all of them (every tool's `parameters` and the `response_format`) draw
/// on the same amount.
///
/// Converting each schema of the request once costs nothing: its result is
/// about as large as what the client sent, which the limits on the body
/// already bound. Charged are a schema converted again, through a reference,
/// for everything read and written, a list or an object copied as it is from
/// behind a reference, what is merged into another schema, and the branches a
/// list of types becomes.
const REQUEST_BUDGET: usize = 4 * 1024 * 1024;

/// Charged for each object written: a subschema, or one inside a copied value.
const SUBSCHEMA: usize = 384;

/// Charged for each value or map entry, on top of its text.
const NODE: usize = 96;

/// Deepest nesting of the expanded schema, far more than an ordinary one has.
const MAX_DEPTH: usize = 100;

/// Keywords the two APIs share as they are.
const KEPT: &[&str] = &[
    "title",
    "description",
    "format",
    "nullable",
    "required",
    "minimum",
    "maximum",
    "minItems",
    "maxItems",
    "minLength",
    "maxLength",
    "minProperties",
    "maxProperties",
    "pattern",
    "example",
    "default",
    "propertyOrdering",
];

/// JSON Schema keywords Gemini has no equivalent for: the only ones a trace
/// names. Any other key is the client's own text, which is not logged.
const DROPPED: &[&str] = &[
    "$schema",
    "$id",
    "$anchor",
    "$comment",
    "$defs",
    "$dynamicAnchor",
    "$dynamicRef",
    "$recursiveAnchor",
    "$recursiveRef",
    "$vocabulary",
    "additionalItems",
    "additionalProperties",
    "contains",
    "contentEncoding",
    "contentMediaType",
    "contentSchema",
    "definitions",
    "dependencies",
    "dependentRequired",
    "dependentSchemas",
    "deprecated",
    "discriminator",
    "else",
    "examples",
    "if",
    "maxContains",
    "minContains",
    "multipleOf",
    "not",
    "patternProperties",
    "prefixItems",
    "propertyNames",
    "readOnly",
    "then",
    "unevaluatedItems",
    "unevaluatedProperties",
    "uniqueItems",
    "writeOnly",
];

/// Rewrite a client's JSON Schema for Gemini (see the module docs). Property
/// names are never touched and their order is kept.
///
/// # Errors
/// [`ProviderError::UnsupportedInput`] when the conversion adds more than what
/// is left of the request's `budget`, or is deeper than [`MAX_DEPTH`].
pub(super) fn gemini_schema(
    schema: &Value,
    provider: &str,
    budget: &mut SchemaBudget,
) -> Result<Value, ProviderError> {
    let mut converter = Converter {
        root: schema,
        provider,
        budget,
        open_refs: Vec::new(),
        depth: 0,
    };
    converter.convert(schema).map(Value::Object)
}

/// What is left of a request's [`REQUEST_BUDGET`]. One is made per request
/// and shared by all its schemas, which must outlive it.
pub(super) struct SchemaBudget {
    left: usize,
    /// The schemas already converted, by address.
    converted: HashSet<*const Value>,
}

impl Default for SchemaBudget {
    fn default() -> Self {
        Self {
            left: REQUEST_BUDGET,
            converted: HashSet::new(),
        }
    }
}

struct Converter<'a, 'b> {
    /// The document `#/...` references point into.
    root: &'a Value,
    provider: &'a str,
    budget: &'b mut SchemaBudget,
    /// The referenced schemas being inlined, outermost first: meeting one
    /// again is a recursive schema.
    open_refs: Vec<&'a Value>,
    depth: usize,
}

impl<'a> Converter<'a, '_> {
    fn convert(&mut self, schema: &'a Value) -> Result<Map<String, Value>, ProviderError> {
        let again = !self.budget.converted.insert(std::ptr::from_ref(schema));
        if again {
            self.charge(SUBSCHEMA)?;
        }
        if self.depth > MAX_DEPTH {
            return Err(self.too_large());
        }
        // `true` (anything goes) and malformed schemas constrain nothing.
        let Some(map) = schema.as_object() else {
            return Ok(Map::new());
        };
        self.depth += 1;
        let out = self.convert_object(map, again);
        self.depth -= 1;
        out
    }

    fn too_large(&self) -> ProviderError {
        ProviderError::UnsupportedInput {
            provider: self.provider.to_owned(),
            reason: "JSON schemas this large (its tools and response_format together, \
                     once their references are resolved)"
                .to_owned(),
        }
    }

    fn charge(&mut self, units: usize) -> Result<(), ProviderError> {
        let left = self.budget.left.checked_sub(units);
        self.budget.left = left.unwrap_or(0);
        left.map(|_| ()).ok_or_else(|| self.too_large())
    }

    /// Charge for reading a keyword and for what is copied of its value. The
    /// subschemas in it are charged as they are converted.
    fn charge_keyword(&mut self, key: &str, value: &Value) -> Result<(), ProviderError> {
        let value = match key {
            // Resolving a pointer looks up one key per segment.
            "$ref" => value
                .as_str()
                .map_or(NODE, |r| r.len() + NODE * r.split('/').count()),
            "properties" => value
                .as_object()
                .map_or(NODE, |props| props.keys().map(|k| NODE + k.len()).sum()),
            "type" | "const" | "enum" | "exclusiveMinimum" | "exclusiveMaximum" => {
                value_bytes(value)
            }
            kept if KEPT.contains(&kept) => value_bytes(value),
            _ => NODE,
        };
        self.charge(key.len() + value)
    }

    /// Add `from`'s constraints to `into`: `properties` and `required` are
    /// united (the caller removes the repeated names), any other keyword is
    /// kept from `into` when both set it.
    fn merge(
        &mut self,
        into: &mut Map<String, Value>,
        from: Map<String, Value>,
    ) -> Result<(), ProviderError> {
        for (key, value) in from {
            match (into.get_mut(&key), value) {
                (Some(Value::Object(props)), Value::Object(more)) if key == "properties" => {
                    self.charge(more.keys().map(|k| NODE + k.len()).sum())?;
                    props.extend(more);
                }
                (Some(Value::Array(names)), Value::Array(more)) if key == "required" => {
                    self.charge(NODE * more.len())?;
                    names.extend(more);
                }
                (Some(_), _) => {}
                (None, value) => {
                    into.insert(key, value);
                }
            }
        }
        Ok(())
    }

    /// Keep the first of each name in `required`.
    fn unique_required(&mut self, out: &mut Map<String, Value>) -> Result<(), ProviderError> {
        let Some(Value::Array(names)) = out.get_mut("required") else {
            return Ok(());
        };
        self.charge(names.iter().map(value_bytes).sum())?;
        let mut seen = HashSet::new();
        let first: Vec<bool> = names
            .iter()
            .map(|name| name.as_str().is_none_or(|name| seen.insert(name)))
            .collect();
        let mut first = first.into_iter();
        names.retain(|_| first.next().unwrap_or(true));
        Ok(())
    }

    /// `anyOf` without its `null` branches, which become `nullable`. A single
    /// remaining branch is merged into the schema itself.
    fn set_any_of(
        &mut self,
        out: &mut Map<String, Value>,
        mut subs: Vec<Map<String, Value>>,
    ) -> Result<(), ProviderError> {
        let total = subs.len();
        subs.retain(|sub| sub.get("type").and_then(Value::as_str) != Some("null"));
        if subs.len() < total {
            out.insert("nullable".to_owned(), json!(true));
        }
        if subs.len() == 1 {
            return self.merge(out, subs.remove(0));
        }
        if !subs.is_empty() {
            if out.contains_key("anyOf") {
                trace_dropped("anyOf");
                return Ok(());
            }
            let subs = subs.into_iter().map(Value::Object).collect();
            out.insert("anyOf".to_owned(), Value::Array(subs));
        }
        Ok(())
    }

    /// `again` when this schema was already converted once: its keywords are
    /// then charged. Otherwise only the values copied whole from behind a
    /// reference are: other references may point inside them, so the same text
    /// can be copied once per level it is nested in. What is reached without a
    /// reference is copied once.
    fn convert_object(
        &mut self,
        map: &'a Map<String, Value>,
        again: bool,
    ) -> Result<Map<String, Value>, ProviderError> {
        let mut out = Map::new();
        for (key, value) in map {
            if again {
                self.charge_keyword(key, value)?;
            } else if !self.open_refs.is_empty() && copied_whole(key, value) {
                self.charge(value_bytes(value))?;
            }
            match key.as_str() {
                "$ref" => {
                    let target = self.convert_ref(value)?;
                    self.merge(&mut out, target)?;
                }
                "allOf" => {
                    for sub in value.as_array().into_iter().flatten() {
                        let sub = self.convert(sub)?;
                        self.merge(&mut out, sub)?;
                    }
                }
                "anyOf" | "oneOf" => {
                    let subs = value.as_array().into_iter().flatten();
                    let subs = subs
                        .map(|sub| self.convert(sub))
                        .collect::<Result<Vec<_>, _>>()?;
                    self.set_any_of(&mut out, subs)?;
                }
                "type" => set_type(&mut out, map, value),
                "const" => set_const(&mut out, value),
                "enum" => set_enum(&mut out, value),
                "properties" => {
                    let mut props = Map::new();
                    for (name, sub) in value.as_object().into_iter().flatten() {
                        props.insert(name.clone(), Value::Object(self.convert(sub)?));
                    }
                    self.merge(&mut out, one("properties", Value::Object(props)))?;
                }
                "items" => {
                    let items = self.convert_items(value)?;
                    out.insert("items".to_owned(), Value::Object(items));
                }
                // A tuple: Gemini has one schema for every element.
                "prefixItems" if !map.contains_key("items") || map["items"].is_boolean() => {
                    let items = self.convert_items(value)?;
                    out.insert("items".to_owned(), Value::Object(items));
                }
                "exclusiveMinimum" => set_exclusive(&mut out, map, "minimum", value, 1),
                "exclusiveMaximum" => set_exclusive(&mut out, map, "maximum", value, -1),
                // The schema's own keywords win over those of a `$ref`.
                kept if KEPT.contains(&kept) => {
                    if kept == "required" {
                        self.merge(&mut out, one(kept, value.clone()))?;
                    } else {
                        out.insert(kept.to_owned(), value.clone());
                    }
                }
                dropped => trace_dropped(known_keyword(dropped)),
            }
        }
        if ["$ref", "allOf", "anyOf", "oneOf"]
            .iter()
            .any(|merged| map.contains_key(*merged))
        {
            self.unique_required(&mut out)?;
        }
        // Several types are one `anyOf` branch each, with the keywords of
        // that type moved into it.
        if out.get("type").is_some_and(Value::is_array) {
            if let Some(Value::Array(types)) = out.shift_remove("type") {
                // The schema and its list are as large as two branches.
                let free = if again { 0 } else { 2 };
                self.charge(SUBSCHEMA * types.len().saturating_sub(free))?;
                split_types(&mut out, types);
            }
        }
        Ok(out)
    }

    fn convert_items(&mut self, value: &'a Value) -> Result<Map<String, Value>, ProviderError> {
        let Some(tuple) = value.as_array() else {
            return self.convert(value);
        };
        let subs = tuple
            .iter()
            .map(|sub| self.convert(sub))
            .collect::<Result<Vec<_>, _>>()?;
        let mut items = Map::new();
        self.set_any_of(&mut items, subs)?;
        Ok(items)
    }

    /// The schema a local reference names. A recursive reference is cut to
    /// the `type` it points at; one that resolves to nothing is dropped.
    fn convert_ref(&mut self, value: &'a Value) -> Result<Map<String, Value>, ProviderError> {
        let target = value
            .as_str()
            .and_then(|r| self.root.pointer(r.strip_prefix('#')?));
        let Some(target) = target else {
            trace_dropped("$ref");
            return Ok(Map::new());
        };
        if std::ptr::eq(target, self.root)
            || self.open_refs.iter().any(|r| std::ptr::eq(*r, target))
        {
            tracing::debug!("gemini chat: a recursive JSON schema reference was cut to its type");
            let Some(kind) = target.get("type").filter(|t| t.is_string()) else {
                return Ok(Map::new());
            };
            self.charge(value_bytes(kind))?;
            return Ok(one("type", kind.clone()));
        }
        self.open_refs.push(target);
        let out = self.convert(target);
        self.open_refs.pop();
        out
    }
}

/// Whether converting the keyword copies, as it is, a value a reference can
/// point into. A list of plain values (`required`, `enum`) holds none.
fn copied_whole(key: &str, value: &Value) -> bool {
    match value {
        Value::Object(_) => key == "type" || KEPT.contains(&key),
        Value::Array(items) => {
            KEPT.contains(&key) && items.iter().any(|v| v.is_object() || v.is_array())
        }
        _ => false,
    }
}

/// About how many bytes a copy of `value` takes.
fn value_bytes(value: &Value) -> usize {
    match value {
        Value::String(s) => NODE + s.len(),
        Value::Array(items) => NODE + items.iter().map(value_bytes).sum::<usize>(),
        Value::Object(map) => {
            SUBSCHEMA
                + map
                    .iter()
                    .map(|(k, v)| k.len() + value_bytes(v))
                    .sum::<usize>()
        }
        _ => NODE,
    }
}

fn one(key: &str, value: Value) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert(key.to_owned(), value);
    map
}

/// `key` when it is one of [`DROPPED`], else `unknown`.
fn known_keyword(key: &str) -> &str {
    if DROPPED.contains(&key) {
        key
    } else {
        "unknown"
    }
}

fn trace_dropped(keyword: &str) {
    tracing::debug!(
        keyword,
        "gemini chat: dropped a JSON Schema keyword Gemini's Schema type does not \
         accept (it is not enforced)"
    );
}

fn set_type(out: &mut Map<String, Value>, map: &Map<String, Value>, value: &Value) {
    let Some(types) = value.as_array() else {
        out.insert("type".to_owned(), value.clone());
        return;
    };
    let mut seen = HashSet::new();
    let named: Vec<&str> = types
        .iter()
        .filter_map(Value::as_str)
        .filter(|t| *t != "null" && seen.insert(*t))
        .collect();
    let null = types.iter().any(|t| t.as_str() == Some("null"));
    if null && !named.is_empty() {
        out.insert("nullable".to_owned(), json!(true));
    }
    match named.as_slice() {
        [] if null => out.insert("type".to_owned(), json!("null")),
        [] => None,
        [only] => out.insert("type".to_owned(), json!(only)),
        // An explicit `anyOf` already says more than the list of types.
        _ if map.contains_key("anyOf") || map.contains_key("oneOf") => None,
        // Split into an `anyOf` once every keyword is known.
        _ => out.insert("type".to_owned(), json!(named)),
    };
}

/// Move the keywords that belong to one type into that type's branch. The
/// types are distinct, so only the bounds, which two types share, are copied.
fn split_types(out: &mut Map<String, Value>, types: Vec<Value>) {
    let bounds: Vec<(&str, Value)> = ["minimum", "maximum"]
        .into_iter()
        .filter_map(|bound| Some((bound, out.get(bound)?)))
        // Anything else is no bound: it is moved like the other keywords.
        .filter(|(_, value)| value.is_number())
        .map(|(bound, value)| (bound, value.clone()))
        .collect();
    let mut branches = Vec::with_capacity(types.len());
    for t in types {
        let keywords: &[&str] = match t.as_str().unwrap_or_default() {
            "object" => &[
                "properties",
                "required",
                "minProperties",
                "maxProperties",
                "propertyOrdering",
            ],
            "array" => &["items", "minItems", "maxItems"],
            "string" => &["enum", "format", "pattern", "minLength", "maxLength"],
            "integer" | "number" => &["minimum", "maximum"],
            _ => &[],
        };
        let numeric = matches!(t.as_str(), Some("integer" | "number"));
        let mut branch = one("type", t);
        for keyword in keywords {
            if let Some(value) = out.shift_remove(*keyword) {
                branch.insert((*keyword).to_owned(), value);
            }
        }
        if numeric {
            for (bound, value) in &bounds {
                branch.entry(*bound).or_insert_with(|| value.clone());
            }
        }
        branches.push(Value::Object(branch));
    }
    out.insert("anyOf".to_owned(), Value::Array(branches));
}

fn set_const(out: &mut Map<String, Value>, value: &Value) {
    let default_type = match value {
        Value::String(_) => {
            out.insert("enum".to_owned(), json!([value]));
            "string"
        }
        Value::Number(n) => {
            out.insert("minimum".to_owned(), value.clone());
            out.insert("maximum".to_owned(), value.clone());
            if n.is_f64() {
                "number"
            } else {
                "integer"
            }
        }
        Value::Bool(_) => {
            trace_dropped("const");
            "boolean"
        }
        Value::Null => "null",
        Value::Object(_) | Value::Array(_) => {
            trace_dropped("const");
            return;
        }
    };
    out.entry("type").or_insert_with(|| json!(default_type));
}

/// Gemini's `enum` holds strings only. `null` among the values is
/// `nullable`; a list with any other kind of value is dropped, and the type
/// alone constrains the output.
fn set_enum(out: &mut Map<String, Value>, value: &Value) {
    let Some(values) = value.as_array() else {
        return;
    };
    let named: Vec<&Value> = values.iter().filter(|v| !v.is_null()).collect();
    if named.is_empty() {
        out.entry("type").or_insert_with(|| json!("null"));
        return;
    }
    if named.len() < values.len() {
        out.insert("nullable".to_owned(), json!(true));
    }
    if named.iter().all(|v| v.is_string()) {
        out.insert("enum".to_owned(), json!(named));
        out.entry("type").or_insert_with(|| json!("string"));
    } else {
        trace_dropped("enum");
        if named.iter().all(|v| v.is_i64() || v.is_u64()) {
            out.entry("type").or_insert_with(|| json!("integer"));
        } else if named.iter().all(|v| v.is_number()) {
            out.entry("type").or_insert_with(|| json!("number"));
        }
    }
}

/// An exclusive bound as an inclusive one: the next integer for an integer
/// schema, the same value otherwise (one value too loose). An inclusive
/// bound the schema also sets is kept instead.
fn set_exclusive(
    out: &mut Map<String, Value>,
    map: &Map<String, Value>,
    bound: &str,
    value: &Value,
    step: i64,
) {
    if map.contains_key(bound) || !value.is_number() {
        trace_dropped("exclusive bound");
        return;
    }
    let integer = match map.get("type") {
        Some(Value::Array(types)) => {
            types.contains(&json!("integer")) && !types.contains(&json!("number"))
        }
        other => other == Some(&json!("integer")),
    };
    let next = value
        .as_i64()
        .filter(|_| integer)
        .and_then(|v| v.checked_add(step));
    out.insert(
        bound.to_owned(),
        next.map_or_else(|| value.clone(), |v| json!(v)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    // `json!` literals read better passed by value in test fixtures.
    #[allow(clippy::needless_pass_by_value)]
    fn convert(schema: Value) -> Value {
        gemini_schema(&schema, "google", &mut SchemaBudget::default()).expect("converts")
    }

    #[test]
    fn a_pydantic_schema_becomes_a_gemini_schema() {
        let out = convert(json!({
            "$defs": {
                "Address": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": { "kind": { "const": "home", "title": "Kind" }, "city": { "type": "string" } },
                    "required": ["kind", "city"]
                }
            },
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "name": { "type": ["string", "null"] },
                "age": { "type": "integer", "exclusiveMinimum": 0, "exclusiveMaximum": 150 },
                "nick": { "anyOf": [{ "type": "string", "maxLength": 9 }, { "type": "null" }], "default": null },
                "address": { "$ref": "#/$defs/Address", "description": "Where" },
                "others": { "type": "array", "items": { "$ref": "#/$defs/Address" } }
            },
            "required": ["name", "age"]
        }));
        let address = json!({
            "type": "object",
            "properties": {
                "kind": { "enum": ["home"], "type": "string", "title": "Kind" },
                "city": { "type": "string" }
            },
            "required": ["kind", "city"]
        });
        let mut described = address.clone();
        described["description"] = json!("Where");
        assert_eq!(
            out,
            json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "nullable": true },
                    "age": { "type": "integer", "minimum": 1, "maximum": 149 },
                    "nick": { "type": "string", "maxLength": 9, "nullable": true, "default": null },
                    "address": described,
                    "others": { "type": "array", "items": address }
                },
                "required": ["name", "age"]
            })
        );
        let names: Vec<&String> = out["properties"].as_object().unwrap().keys().collect();
        assert_eq!(names, ["name", "age", "nick", "address", "others"]);
    }

    #[test]
    fn combinators_and_type_lists_map_to_any_of() {
        assert_eq!(
            convert(
                json!({ "oneOf": [{ "type": "string" }, { "type": "integer" }, { "type": "null" }] })
            ),
            json!({ "nullable": true, "anyOf": [{ "type": "string" }, { "type": "integer" }] })
        );
        assert_eq!(
            convert(json!({
                "type": ["string", "array", "null"],
                "items": { "type": "string" },
                "description": "d"
            })),
            json!({
                "nullable": true,
                "description": "d",
                "anyOf": [
                    { "type": "string" },
                    { "type": "array", "items": { "type": "string" } }
                ]
            })
        );
        assert_eq!(
            convert(json!({
                "allOf": [
                    { "properties": { "a": { "type": "string" } }, "required": ["a"] },
                    { "properties": { "b": { "const": 3 } }, "required": ["b"] }
                ],
                "type": "object"
            })),
            json!({
                "type": "object",
                "properties": {
                    "a": { "type": "string" },
                    "b": { "type": "integer", "minimum": 3, "maximum": 3 }
                },
                "required": ["a", "b"]
            })
        );
    }

    #[test]
    fn enums_hold_strings_only() {
        assert_eq!(
            convert(json!({ "enum": ["a", "b", null] })),
            json!({ "enum": ["a", "b"], "type": "string", "nullable": true })
        );
        assert_eq!(
            convert(json!({ "enum": [1, 2] })),
            json!({ "type": "integer" })
        );
    }

    #[test]
    fn a_property_named_like_a_keyword_is_kept() {
        let schema = json!({
            "type": "object",
            "properties": { "const": { "type": "string" }, "$ref": { "type": "string" } }
        });
        assert_eq!(convert(schema.clone()), schema);
    }

    #[test]
    fn a_recursive_reference_is_cut_to_its_type() {
        assert_eq!(
            convert(json!({
                "$defs": { "Node": {
                    "type": "object",
                    "properties": { "next": { "$ref": "#/$defs/Node" } }
                } },
                "$ref": "#/$defs/Node"
            })),
            json!({ "type": "object", "properties": { "next": { "type": "object" } } })
        );
        // A root reference and one that names nothing.
        assert_eq!(
            convert(json!({
                "type": "object",
                "properties": { "a": { "$ref": "#" }, "b": { "$ref": "#/$defs/Gone" } }
            })),
            json!({ "type": "object", "properties": { "a": { "type": "object" }, "b": {} } })
        );
    }

    #[test]
    fn references_that_multiply_are_refused_not_expanded() {
        let mut defs = Map::new();
        for i in 0..40 {
            let next = json!({ "$ref": format!("#/$defs/d{}", i + 1) });
            defs.insert(
                format!("d{i}"),
                json!({ "type": "object", "properties": { "a": next, "b": next } }),
            );
        }
        defs.insert("d40".to_owned(), json!({ "type": "string" }));
        let schema = json!({ "$defs": defs, "$ref": "#/$defs/d0" });
        let err = gemini_schema(&schema, "google", &mut SchemaBudget::default()).unwrap_err();
        assert!(matches!(err, ProviderError::UnsupportedInput { .. }));
    }

    #[test]
    fn a_long_text_behind_a_much_used_reference_is_refused() {
        let mut props = Map::new();
        for i in 0..100 {
            props.insert(format!("p{i}"), json!({ "$ref": "#/$defs/d" }));
        }
        let schema = json!({
            "$defs": { "d": { "type": "string", "description": "x".repeat(100_000) } },
            "type": "object",
            "properties": props
        });
        assert!(gemini_schema(&schema, "google", &mut SchemaBudget::default()).is_err());
    }

    #[test]
    fn a_long_chain_of_references_is_refused_before_the_stack_runs_out() {
        let mut defs = Map::new();
        for i in 0..50_000 {
            defs.insert(
                format!("d{i}"),
                json!({ "$ref": format!("#/$defs/d{}", i + 1) }),
            );
        }
        let schema = json!({ "$defs": defs, "$ref": "#/$defs/d0" });
        assert!(gemini_schema(&schema, "google", &mut SchemaBudget::default()).is_err());
    }

    #[test]
    fn a_type_listed_twice_counts_once() {
        assert_eq!(
            convert(json!({ "type": ["object", "object"], "properties": { "a": {} } })),
            json!({ "type": "object", "properties": { "a": {} } })
        );
        assert_eq!(
            convert(json!({ "type": ["integer", "number", "integer"], "minimum": 1 })),
            json!({ "anyOf": [
                { "type": "integer", "minimum": 1 }, { "type": "number", "minimum": 1 }
            ] })
        );
    }

    #[test]
    fn the_keywords_read_behind_a_much_used_reference_count() {
        // None of them reaches the result, but each use reads them all.
        let unknown: Map<String, Value> = (0..2_000).map(|i| (format!("x{i}"), json!(0))).collect();
        let long_type = json!({ "type": "x".repeat(20_000) });
        for def in [Value::Object(unknown), long_type] {
            let props: Map<String, Value> = (0..1_000)
                .map(|i| (format!("p{i}"), json!({ "$ref": "#/$defs/d" })))
                .collect();
            let schema = json!({ "$defs": { "d": def }, "type": "object", "properties": props });
            assert!(gemini_schema(&schema, "google", &mut SchemaBudget::default()).is_err());
        }
    }

    #[test]
    fn a_long_list_of_types_is_refused() {
        // Each would become a branch, many times longer than its name.
        let types: Vec<_> = (0..100_000).map(|i| format!("t{i}")).collect();
        let schema = json!({ "type": types });
        assert!(gemini_schema(&schema, "google", &mut SchemaBudget::default()).is_err());
    }

    #[test]
    fn a_definition_is_charged_from_its_second_use() {
        let text = "x".repeat(REQUEST_BUDGET);
        let with = |uses: usize| {
            let props: Map<String, Value> = (0..uses)
                .map(|i| (format!("p{i}"), json!({ "$ref": "#/$defs/d" })))
                .collect();
            json!({ "$defs": { "d": { "description": text } }, "properties": props })
        };
        assert!(gemini_schema(&with(1), "google", &mut SchemaBudget::default()).is_ok());
        assert!(gemini_schema(&with(2), "google", &mut SchemaBudget::default()).is_err());
        // The next schema of the request is its own.
        let (one, other) = (with(1), with(1));
        let mut budget = SchemaBudget::default();
        assert!(gemini_schema(&one, "google", &mut budget).is_ok());
        assert!(gemini_schema(&other, "google", &mut budget).is_ok());
    }

    #[test]
    fn a_value_read_through_a_reference_counts_at_every_level() {
        // A schema whose `key` holds another one, and so on down to `inner`,
        // with a reference to each level.
        let nested = |key: &str, in_list: bool, inner: &Value| {
            let mut value = json!({ "description": inner });
            let mut path = String::from("#");
            let mut props = Map::new();
            for i in 0..90 {
                value = if in_list { json!([value]) } else { value };
                value = one(key, value).into();
                path = format!("{path}/{key}{}", if in_list { "/0" } else { "" });
                props.insert(format!("p{i}"), json!({ "$ref": path }));
            }
            value["properties"] = Value::Object(props);
            value
        };
        let text = json!("x".repeat(100_000));
        let objects = Value::Array(vec![json!({ "": 0 }); 1_000]);
        for key in ["default", "example", "required", "type"] {
            for in_list in [false, true] {
                // A list of types keeps its names only.
                if key == "type" && in_list {
                    continue;
                }
                for inner in [&text, &objects] {
                    let schema = nested(key, in_list, inner);
                    let result = gemini_schema(&schema, "google", &mut SchemaBudget::default());
                    assert!(result.is_err(), "{key}, in a list: {in_list}");
                }
                let small = nested(key, in_list, &json!("x"));
                assert!(gemini_schema(&small, "google", &mut SchemaBudget::default()).is_ok());
            }
        }
    }

    #[test]
    fn definitions_used_once_with_required_names_are_accepted() {
        // 64 tools of 40 definitions of 8 required fields, about 1 MB.
        let names: Vec<String> = (0..8).map(|i| format!("field_{i}")).collect();
        let fields: Map<String, Value> = names
            .iter()
            .map(|name| (name.clone(), json!({ "type": "string" })))
            .collect();
        let definition = json!({ "type": "object", "properties": fields, "required": names });
        let defs: Map<String, Value> = (0..40)
            .map(|i| (format!("D{i}"), definition.clone()))
            .collect();
        let props: Map<String, Value> = (0..40)
            .map(|i| (format!("p{i}"), json!({ "$ref": format!("#/$defs/D{i}") })))
            .collect();
        let tool = json!({ "type": "object", "$defs": defs, "properties": props });
        let mut budget = SchemaBudget::default();
        let tools = vec![tool; 64];
        for tool in &tools {
            assert!(gemini_schema(tool, "google", &mut budget).is_ok());
        }
    }

    #[test]
    fn a_trace_names_known_keywords_only() {
        assert_eq!(
            known_keyword("additionalProperties"),
            "additionalProperties"
        );
        for own in ["my-notes", "x\nlevel=error", "AdditionalProperties", ""] {
            assert_eq!(known_keyword(own), "unknown");
        }
    }
}
