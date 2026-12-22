//! A bound on the shape of the JSON a request holds, checked before it is
//! parsed.
//!
//! A byte limit does not bound memory: `{"":0},` is 7 bytes on the wire and
//! over 600 once parsed into a map. The number of objects, arrays and values
//! is what decides the cost, and it can be counted on the raw bytes without
//! allocating. A request also carries JSON inside strings (the arguments of a
//! tool call), which some providers parse: [`EmbeddedJson`] holds it, together
//! with the rest of the request, to the same limits.

use serde::de::{Deserialize, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

use crate::chat::{ChatRequest, MessageContent};
use crate::error::ProviderError;

/// Most objects and arrays in one request.
pub const MAX_CONTAINERS: usize = 100_000;
/// Most values in one request, objects and arrays included.
pub const MAX_VALUES: usize = 1_000_000;

/// How many containers and values some JSON holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JsonShape {
    /// Objects and arrays.
    pub containers: usize,
    /// All values, objects and arrays included.
    pub values: usize,
}

impl JsonShape {
    /// Count the containers and values of `json` without parsing it. Text
    /// inside strings is not counted. The count of malformed JSON means
    /// nothing.
    #[must_use]
    pub fn of_text(json: &[u8]) -> Self {
        // A container that is not empty holds one value more than its commas;
        // the document itself is one value.
        let (mut containers, mut values) = (0_usize, 1_usize);
        // Whether nothing but whitespace followed the last opening bracket.
        let mut just_opened = false;
        let mut bytes = json.iter();
        while let Some(byte) = bytes.next() {
            if just_opened && !byte.is_ascii_whitespace() {
                just_opened = false;
                if !matches!(byte, b'}' | b']') {
                    values += 1;
                }
            }
            match byte {
                b'"' => {
                    // Skip the string; an escape hides the byte after it.
                    while let Some(byte) = bytes.find(|b| matches!(b, b'"' | b'\\')) {
                        if *byte == b'"' {
                            break;
                        }
                        bytes.next();
                    }
                }
                b'{' | b'[' => {
                    containers += 1;
                    just_opened = true;
                }
                b',' => values += 1,
                _ => {}
            }
        }
        Self { containers, values }
    }

    /// The shape of a parsed value.
    fn of_value(value: &Value) -> Self {
        match value {
            Value::Array(items) => items.iter().map(Self::of_value).fold(CONTAINER, Self::plus),
            Value::Object(map) => CONTAINER.plus(Self::of_entries(map)),
            _ => SCALAR,
        }
    }

    /// The shape of the values of `map`, without the map itself.
    fn of_entries(map: &Map<String, Value>) -> Self {
        map.values()
            .map(Self::of_value)
            .fold(Self::default(), Self::plus)
    }

    /// About the shape of the body `req` was parsed from: its messages, their
    /// parts, and everything held as parsed JSON.
    fn of_chat(req: &ChatRequest) -> Self {
        let mut shape = CONTAINER.plus(Self::of_entries(&req.extra));
        for message in &req.messages {
            shape = shape.plus(CONTAINER).plus(Self::of_entries(&message.extra));
            if let Some(MessageContent::Parts(parts)) = &message.content {
                for part in parts {
                    shape = shape.plus(CONTAINER).plus(Self::of_entries(&part.extra));
                }
            }
        }
        shape
    }

    fn plus(self, other: Self) -> Self {
        Self {
            containers: self.containers.saturating_add(other.containers),
            values: self.values.saturating_add(other.values),
        }
    }

    /// The limit this shape is over, if any: `100000 objects and arrays`.
    #[must_use]
    pub fn exceeded(self) -> Option<String> {
        if self.containers > MAX_CONTAINERS {
            Some(format!("{MAX_CONTAINERS} objects and arrays"))
        } else if self.values > MAX_VALUES {
            Some(format!("{MAX_VALUES} values"))
        } else {
            None
        }
    }
}

const SCALAR: JsonShape = JsonShape {
    containers: 0,
    values: 1,
};
const CONTAINER: JsonShape = JsonShape {
    containers: 1,
    values: 1,
};

/// Parses the JSON a chat request carries inside strings (tool call arguments,
/// tool results) for a provider that sends it as JSON. One is made per
/// upstream request: everything it parses counts together with the request
/// itself, against [`MAX_CONTAINERS`] and [`MAX_VALUES`].
#[derive(Debug)]
pub struct EmbeddedJson<'a> {
    provider: &'a str,
    held: JsonShape,
}

impl<'a> EmbeddedJson<'a> {
    /// Start from what `req` itself holds.
    #[must_use]
    pub fn new(req: &ChatRequest, provider: &'a str) -> Self {
        Self {
            provider,
            held: JsonShape::of_chat(req),
        }
    }

    /// The value `text` holds, or `None` when it is not valid JSON.
    ///
    /// # Errors
    /// [`ProviderError::UnsupportedInput`] (`LM-1001`) when it would bring the
    /// request over a limit. Nothing is built in that case.
    pub fn parse(&mut self, text: &str) -> Result<Option<Value>, ProviderError> {
        let held = self.held.plus(JsonShape::of_text(text.as_bytes()));
        if let Some(limit) = held.exceeded() {
            // Long text that is no JSON is not parsed either way.
            if serde_json::from_str::<Checked>(text).is_err() {
                return Ok(None);
            }
            return Err(ProviderError::UnsupportedInput {
                provider: self.provider.to_owned(),
                reason: format!(
                    "a request of more than {limit}, the JSON inside its tool calls \
                     and tool results included"
                ),
            });
        }
        let value = serde_json::from_str(text).ok();
        if value.is_some() {
            self.held = held;
        }
        Ok(value)
    }

    /// [`parse`](Self::parse) the `arguments` of a tool call, a JSON string in
    /// the OpenAI format. Absent or invalid ones are an empty object.
    ///
    /// # Errors
    /// [`parse`](Self::parse)'s.
    pub fn arguments(&mut self, arguments: Option<&Value>) -> Result<Value, ProviderError> {
        let parsed = match arguments.and_then(Value::as_str) {
            Some(text) => self.parse(text)?,
            None => None,
        };
        Ok(parsed.unwrap_or_else(|| Value::Object(Map::new())))
    }
}

/// Any JSON a [`Value`] can hold, checked by the same parser with the same
/// rules (depth, numbers, escapes) and not kept.
struct Checked;

impl<'de> Deserialize<'de> for Checked {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(Checked)
    }
}

impl<'de> Visitor<'de> for Checked {
    type Value = Self;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_unit<E: Error>(self) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_bool<E: Error>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_i64<E: Error>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_u64<E: Error>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_f64<E: Error>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_str<E: Error>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self, A::Error> {
        while seq.next_element::<Self>()?.is_some() {}
        Ok(self)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self, A::Error> {
        while map.next_entry::<Self, Self>()?.is_some() {}
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn array_of(item: &str, count: usize) -> String {
        format!("[{}]", vec![item; count].join(","))
    }

    fn within(json: &str) -> bool {
        JsonShape::of_text(json.as_bytes()).exceeded().is_none()
    }

    #[test]
    fn containers_and_values_are_bounded() {
        assert!(within(&array_of(r#"{"":0}"#, MAX_CONTAINERS - 1)));
        assert!(!within(&array_of(r#"{"":0}"#, MAX_CONTAINERS)));
        // The array is a value too.
        assert!(within(&array_of("0", MAX_VALUES - 1)));
        assert!(!within(&array_of("0", MAX_VALUES)));
    }

    #[test]
    fn nested_and_empty_arrays_are_counted_exactly() {
        // 1 + 90,000 arrays + 90,000 x 10 zeros = 990,001 values.
        let nested = "[0,0,0,0,0,0,0,0,0,0]";
        assert!(within(&array_of(nested, 90_000)));
        // 1 + 95,000 + 950,000 = 1,045,001 values, under 1,000,000 commas.
        assert!(!within(&array_of(nested, 95_000)));
        // 1 + 50,000 + 949,999 = 1,000,000: an empty array holds nothing.
        let mixed = |zeros| {
            let empty = vec!["[ ]"; 50_000].join(",");
            format!("[{empty},{}]", vec!["0"; zeros].join(","))
        };
        assert!(within(&mixed(949_999)));
        assert!(!within(&mixed(950_000)));
    }

    #[test]
    fn text_inside_strings_is_not_counted() {
        let text = r#"{[,\"\\"#.repeat(MAX_VALUES);
        assert!(within(&format!(r#"{{"a":"{text}"}}"#)));
        // The string really ended: what follows is counted.
        let body = format!(r#"["{text}",{}"#, array_of("[]", MAX_CONTAINERS));
        assert!(!within(&body));
    }

    #[test]
    fn a_text_and_the_value_it_holds_have_one_shape() {
        let text = r#" { "a" : [ ] , "b" : [ 1 , { } , "x,[" ] , "c" : null } "#;
        let shape = JsonShape::of_text(text.as_bytes());
        assert_eq!((shape.containers, shape.values), (4, 7));
        let value: Value = serde_json::from_str(text).unwrap();
        assert_eq!(JsonShape::of_value(&value), shape);
    }

    fn chat(tools: usize) -> ChatRequest {
        serde_json::from_value(json!({
            "model": "m",
            "messages": [{ "role": "user", "content": "x" }],
            "tools": vec![json!({}); tools],
        }))
        .unwrap()
    }

    #[test]
    fn every_embedded_text_counts_with_the_request_itself() {
        let refused = |result: Result<Option<Value>, ProviderError>| {
            matches!(result, Err(ProviderError::UnsupportedInput { .. }))
        };
        let half = array_of("{}", MAX_CONTAINERS / 2);
        let mut json = EmbeddedJson::new(&chat(0), "p");
        assert!(json.parse(&half).unwrap().is_some());
        assert!(refused(json.parse(&half)));
        // A refused text is not held: a small one still fits.
        assert_eq!(json.parse("[1]").unwrap(), Some(json!([1])));

        let mut json = EmbeddedJson::new(&chat(MAX_CONTAINERS / 2), "p");
        assert!(refused(json.parse(&half)));
        let mut json = EmbeddedJson::new(&chat(0), "p");
        assert!(refused(json.parse(&array_of("0", MAX_VALUES))));
    }

    #[test]
    fn invalid_json_is_none_whatever_its_size() {
        let mut json = EmbeddedJson::new(&chat(0), "p");
        let many = array_of("{}", MAX_CONTAINERS);
        // Each is refused by the parser that builds a value.
        let deep = format!("[{many},{}{}]", "[".repeat(200), "]".repeat(200));
        let cut = many[..many.len() - 1].to_owned();
        let number = format!("[{many},1e999]");
        let escape = format!(r#"[{many},"\ud800"]"#);
        for text in [deep, cut, number, escape, "a, [b".repeat(MAX_VALUES)] {
            assert!(serde_json::from_str::<Value>(&text).is_err());
            assert_eq!(json.parse(&text).unwrap(), None);
        }
        // And none of it is held.
        assert!(json.parse(&array_of("{}", MAX_CONTAINERS / 2)).is_ok());
    }

    #[test]
    fn arguments_that_are_no_json_text_are_an_empty_object() {
        let mut json = EmbeddedJson::new(&chat(0), "p");
        for arguments in [None, Some(json!({ "a": 1 })), Some(json!("{"))] {
            assert_eq!(json.arguments(arguments.as_ref()).unwrap(), json!({}));
        }
        let text = json!(r#"{"a":1}"#);
        assert_eq!(json.arguments(Some(&text)).unwrap(), json!({ "a": 1 }));
    }
}
