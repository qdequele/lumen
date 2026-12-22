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

use lumen_core::ProviderError;
use serde_json::{json, Map, Value};

/// Most subschemas one schema may expand to once its references are inlined.
/// A few definitions that refer to each other several times grow
/// exponentially, so the expansion needs its own bound.
const MAX_SUBSCHEMAS: usize = 20_000;

/// Most bytes of keywords the inlined references may add up to, for the same
/// reason: a long description would be copied at every use.
const MAX_INLINED_BYTES: usize = 4 * 1024 * 1024;

/// Deepest nesting of the expanded schema. A schema without references never
/// gets there: the JSON parser stops first.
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

/// Rewrite a client's JSON Schema for Gemini (see the module docs). Property
/// names are never touched and their order is kept.
///
/// # Errors
/// [`ProviderError::UnsupportedInput`] when inlining the references makes the
/// schema larger than [`MAX_SUBSCHEMAS`] or [`MAX_INLINED_BYTES`], or
/// deeper than [`MAX_DEPTH`].
pub(super) fn gemini_schema(schema: &Value, provider: &str) -> Result<Value, ProviderError> {
    let mut converter = Converter {
        root: schema,
        provider,
        open_refs: Vec::new(),
        subschemas: 0,
        inlined_bytes: 0,
        depth: 0,
    };
    converter.convert(schema).map(Value::Object)
}

struct Converter<'a> {
    /// The document `#/...` references point into.
    root: &'a Value,
    provider: &'a str,
    /// The references being inlined, outermost first: meeting one again is a
    /// recursive schema.
    open_refs: Vec<&'a str>,
    subschemas: usize,
    inlined_bytes: usize,
    depth: usize,
}

impl<'a> Converter<'a> {
    fn convert(&mut self, schema: &'a Value) -> Result<Map<String, Value>, ProviderError> {
        self.subschemas += 1;
        if self.subschemas > MAX_SUBSCHEMAS || self.depth > MAX_DEPTH {
            return Err(self.too_large());
        }
        // `true` (anything goes) and malformed schemas constrain nothing.
        let Some(map) = schema.as_object() else {
            return Ok(Map::new());
        };
        self.depth += 1;
        let out = self.convert_object(map);
        self.depth -= 1;
        out
    }

    fn too_large(&self) -> ProviderError {
        ProviderError::UnsupportedInput {
            provider: self.provider.to_owned(),
            reason: "a JSON schema this large once its references are resolved".to_owned(),
        }
    }

    /// Count a keyword copied from an inlined reference.
    fn charge(&mut self, key: &str, value: &Value) -> Result<(), ProviderError> {
        if self.open_refs.is_empty() {
            return Ok(());
        }
        let copied = match key {
            // Counted as subschemas; the property names are copied here.
            "properties" => value
                .as_object()
                .map_or(0, |props| props.keys().map(String::len).sum()),
            "const" | "enum" => value_bytes(value),
            kept if KEPT.contains(&kept) => value_bytes(value),
            _ => 0,
        };
        self.inlined_bytes = self.inlined_bytes.saturating_add(copied);
        if self.inlined_bytes > MAX_INLINED_BYTES {
            return Err(self.too_large());
        }
        Ok(())
    }

    fn convert_object(
        &mut self,
        map: &'a Map<String, Value>,
    ) -> Result<Map<String, Value>, ProviderError> {
        let mut out = Map::new();
        for (key, value) in map {
            self.charge(key, value)?;
            match key.as_str() {
                "$ref" => {
                    let target = self.convert_ref(value)?;
                    merge(&mut out, target);
                }
                "allOf" => {
                    for sub in value.as_array().into_iter().flatten() {
                        let sub = self.convert(sub)?;
                        merge(&mut out, sub);
                    }
                }
                "anyOf" | "oneOf" => {
                    let subs = value.as_array().into_iter().flatten();
                    let subs = subs
                        .map(|sub| self.convert(sub))
                        .collect::<Result<Vec<_>, _>>()?;
                    set_any_of(&mut out, subs);
                }
                "type" => set_type(&mut out, map, value),
                "const" => set_const(&mut out, value),
                "enum" => set_enum(&mut out, value),
                "properties" => {
                    let mut props = Map::new();
                    for (name, sub) in value.as_object().into_iter().flatten() {
                        props.insert(name.clone(), Value::Object(self.convert(sub)?));
                    }
                    merge(&mut out, one("properties", Value::Object(props)));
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
                        merge(&mut out, one(kept, value.clone()));
                    } else {
                        out.insert(kept.to_owned(), value.clone());
                    }
                }
                dropped => trace_dropped(dropped),
            }
        }
        // Several types are one `anyOf` branch each, with the keywords of
        // that type moved into it.
        if let Some(Value::Array(types)) = out.get("type").cloned() {
            split_types(&mut out, &types);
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
        set_any_of(&mut items, subs);
        Ok(items)
    }

    /// The schema a local reference names. A recursive reference is cut to
    /// the `type` it points at; one that resolves to nothing is dropped.
    fn convert_ref(&mut self, value: &'a Value) -> Result<Map<String, Value>, ProviderError> {
        let target = value
            .as_str()
            .and_then(|r| Some((r, self.root.pointer(r.strip_prefix('#')?)?)));
        let Some((reference, target)) = target else {
            trace_dropped("$ref");
            return Ok(Map::new());
        };
        if self.open_refs.contains(&reference) || std::ptr::eq(target, self.root) {
            tracing::debug!("gemini chat: a recursive JSON schema reference was cut to its type");
            return Ok(target
                .get("type")
                .filter(|t| t.is_string())
                .map(|t| one("type", t.clone()))
                .unwrap_or_default());
        }
        self.open_refs.push(reference);
        let out = self.convert(target);
        self.open_refs.pop();
        out
    }
}

/// About how many bytes a copy of `value` takes.
fn value_bytes(value: &Value) -> usize {
    const NODE: usize = 32;
    match value {
        Value::String(s) => NODE + s.len(),
        Value::Array(items) => NODE + items.iter().map(value_bytes).sum::<usize>(),
        Value::Object(map) => {
            NODE + map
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

fn trace_dropped(keyword: &str) {
    tracing::debug!(
        keyword,
        "gemini chat: dropped a JSON Schema keyword Gemini's Schema type does not \
         accept (it is not enforced)"
    );
}

/// Add `from`'s constraints to `into`: `properties` and `required` are
/// united, any other keyword is kept from `into` when both set it.
fn merge(into: &mut Map<String, Value>, from: Map<String, Value>) {
    for (key, value) in from {
        match (into.get_mut(&key), value) {
            (Some(Value::Object(props)), Value::Object(more)) if key == "properties" => {
                props.extend(more);
            }
            (Some(Value::Array(names)), Value::Array(more)) if key == "required" => {
                for name in more {
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
            }
            (Some(_), _) => {}
            (None, value) => {
                into.insert(key, value);
            }
        }
    }
}

/// `anyOf` without its `null` branches, which become `nullable`. A single
/// remaining branch is merged into the schema itself.
fn set_any_of(out: &mut Map<String, Value>, subs: Vec<Map<String, Value>>) {
    let total = subs.len();
    let mut subs: Vec<_> = subs
        .into_iter()
        .filter(|sub| sub.get("type") != Some(&json!("null")))
        .collect();
    if subs.len() < total {
        out.insert("nullable".to_owned(), json!(true));
    }
    if subs.len() == 1 {
        merge(out, subs.remove(0));
    } else if !subs.is_empty() {
        if out.contains_key("anyOf") {
            trace_dropped("anyOf");
            return;
        }
        let subs = subs.into_iter().map(Value::Object).collect();
        out.insert("anyOf".to_owned(), Value::Array(subs));
    }
}

fn set_type(out: &mut Map<String, Value>, map: &Map<String, Value>, value: &Value) {
    let Some(types) = value.as_array() else {
        out.insert("type".to_owned(), value.clone());
        return;
    };
    let named: Vec<Value> = types
        .iter()
        .filter(|t| t.as_str() != Some("null"))
        .cloned()
        .collect();
    if named.len() < types.len() && !named.is_empty() {
        out.insert("nullable".to_owned(), json!(true));
    }
    match named.as_slice() {
        [] => out.insert("type".to_owned(), json!("null")),
        [only] => out.insert("type".to_owned(), only.clone()),
        // An explicit `anyOf` already says more than the list of types.
        _ if map.contains_key("anyOf") || map.contains_key("oneOf") => None,
        // Split into an `anyOf` once every keyword is known.
        _ => out.insert("type".to_owned(), Value::Array(named)),
    };
}

/// Move the keywords that belong to one type into that type's branch.
fn split_types(out: &mut Map<String, Value>, types: &[Value]) {
    out.shift_remove("type");
    let keywords_of = |t: &str| -> &[&str] {
        match t {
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
        }
    };
    let branches = types
        .iter()
        .map(|t| {
            let mut branch = one("type", t.clone());
            for keyword in keywords_of(t.as_str().unwrap_or_default()) {
                if let Some(value) = out.get(*keyword) {
                    branch.insert((*keyword).to_owned(), value.clone());
                }
            }
            Value::Object(branch)
        })
        .collect();
    for t in types {
        for keyword in keywords_of(t.as_str().unwrap_or_default()) {
            out.shift_remove(*keyword);
        }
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
        gemini_schema(&schema, "google").expect("converts")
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
        let err = gemini_schema(&schema, "google").unwrap_err();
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
        assert!(gemini_schema(&schema, "google").is_err());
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
        assert!(gemini_schema(&schema, "google").is_err());
    }
}
