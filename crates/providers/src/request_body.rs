//! The JSON body of a model request.

use std::fmt;
use std::sync::Arc;

use bytes::Bytes;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::{to_raw_value, RawValue};
use serde_json::Value;

/// A request body, written once. Every copy shares the text, so each attempt sends the same bytes; a cached prompt is
/// found by them.
#[derive(Clone)]
pub struct RequestBody(Arc<RawValue>);

impl RequestBody {
    pub fn new(body: &Value) -> Self {
        Self(to_raw_value(body).expect("every JSON value can be written").into())
    }

    pub fn text(&self) -> &str {
        self.0.get()
    }

    pub fn json(&self) -> Value {
        serde_json::from_str(self.text()).expect("the text was written from a JSON value")
    }

    pub(crate) fn bytes(&self) -> Bytes {
        Bytes::from_owner(self.clone())
    }
}

impl AsRef<[u8]> for RequestBody {
    fn as_ref(&self) -> &[u8] {
        self.text().as_bytes()
    }
}

/// Without the content: it is long, and private.
impl fmt::Debug for RequestBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RequestBody({} bytes)", self.text().len())
    }
}

impl Serialize for RequestBody {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

/// Reads any format that can hold a JSON value; a raw value only comes out of JSON text.
impl<'de> Deserialize<'de> for RequestBody {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Value::deserialize(deserializer).map(|body| Self::new(&body))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_body_is_a_plain_json_value_in_every_frame_and_keeps_its_bytes() {
        let value = json!({ "model": "m", "temperature": 0.7, "input": ["ä\n", { "n": 12345678901234567890_u64 }] });
        let body = RequestBody::new(&value);
        assert_eq!(body.text(), value.to_string());
        assert_eq!(body.json(), value);
        assert_eq!(body.bytes(), value.to_string().as_bytes());

        let frame = json!({ "op": "open", "body": value }).to_string();
        assert_eq!(json!({ "op": "open", "body": body }).to_string(), frame);
        #[derive(Serialize, Deserialize)]
        struct Frame {
            body: RequestBody,
            op: String,
        }
        let written = serde_json::to_string(&Frame { body: body.clone(), op: "open".into() }).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&written).unwrap().to_string(), frame);
        for read in
            [serde_json::from_str(&frame).unwrap(), serde_json::from_value::<Frame>(frame.parse().unwrap()).unwrap()]
        {
            assert_eq!(read.body.text(), body.text());
        }
    }

    #[test]
    fn copies_share_the_text() {
        let body = RequestBody::new(&json!({ "input": "text" }));
        assert_eq!(body.clone().text().as_ptr(), body.text().as_ptr());
        assert_eq!(body.bytes().as_ptr(), body.text().as_ptr());
    }

    #[test]
    fn a_log_line_does_not_show_the_prompt() {
        assert_eq!(format!("{:?}", RequestBody::new(&json!({ "input": "private" }))), "RequestBody(19 bytes)");
    }
}
