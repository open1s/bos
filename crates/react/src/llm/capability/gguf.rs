//! Minimal GGUF metadata reader for model-declared context facts.
//!
//! GGUF metadata describes the model file, not the runtime allocation. A
//! `context_length` from a GGUF file is therefore recorded as model-scoped
//! advertised evidence; it is never treated as the running server's limit.

use std::collections::BTreeMap;

use serde_json::Value;

use super::resolver::CAP_CONTEXT_TOTAL;
use super::types::{CapabilityEvidence, CapabilityScope, CapabilitySource, EvidenceConfidence};
use chrono::{DateTime, Utc};

/// One scalar metadata value read from a GGUF header.
#[derive(Debug, Clone, PartialEq)]
pub enum GgufValue {
    /// Unsigned integer metadata.
    Unsigned(u64),
    /// Signed integer metadata.
    Signed(i64),
    /// Floating-point metadata.
    Float(f64),
    /// Boolean metadata.
    Bool(bool),
    /// String metadata.
    String(String),
}

impl GgufValue {
    /// Read the value as a positive token count.
    pub fn as_tokens(&self) -> Option<u64> {
        match self {
            Self::Unsigned(value) => (*value > 0).then_some(*value),
            Self::Signed(value) => u64::try_from(*value).ok().filter(|value| *value > 0),
            Self::String(value) => value.trim().parse::<u64>().ok().filter(|value| *value > 0),
            _ => None,
        }
    }
}

/// Error decoding a GGUF metadata block.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GgufError {
    /// The file is shorter than its header or a value claims.
    #[error("truncated GGUF metadata")]
    Truncated,
    /// The magic bytes are not `GGUF`.
    #[error("not a GGUF file")]
    BadMagic,
    /// The GGUF version is not one this reader knows.
    #[error("unsupported GGUF version {0}")]
    UnsupportedVersion(u32),
    /// A metadata key or value is not UTF-8.
    #[error("GGUF string is not UTF-8")]
    BadUtf8,
    /// A metadata value has an unknown type code.
    #[error("unsupported GGUF value type {0}")]
    UnsupportedValueType(u32),
}

/// Decode the header metadata map of a GGUF file. Tensor data is not read.
pub fn read_metadata(bytes: &[u8]) -> Result<BTreeMap<String, GgufValue>, GgufError> {
    let mut cursor = Cursor { bytes, offset: 0 };
    if cursor.take(4)? != b"GGUF" {
        return Err(GgufError::BadMagic);
    }
    let version = cursor.u32()?;
    if !(1..=3).contains(&version) {
        return Err(GgufError::UnsupportedVersion(version));
    }
    let _tensor_count = cursor.u64()?;
    let kv_count = cursor.u64()?;
    let mut metadata = BTreeMap::new();
    for _ in 0..kv_count {
        let key = cursor.string()?;
        let (value, _) = cursor.value()?;
        if let Some(value) = value {
            metadata.insert(key, value);
        }
    }
    Ok(metadata)
}

/// Convert GGUF metadata into model-scoped evidence.
///
/// Only architecture declarations (`<arch>.context_length`,
/// `general.context_length`) are used for context; `general.name` and other
/// fields remain metadata and are not turned into limits.
pub fn evidence_from_metadata(
    metadata: &BTreeMap<String, GgufValue>,
    path: &str,
    observed_at: Option<DateTime<Utc>>,
) -> Vec<CapabilityEvidence> {
    let mut evidence = Vec::new();
    let source = CapabilitySource::new("gguf.metadata", "GGUF metadata").at(path.to_string());
    for (key, value) in metadata {
        let is_context = key.ends_with(".context_length") || key == "general.context_length";
        if is_context && let Some(tokens) = value.as_tokens() {
            evidence.push(CapabilityEvidence {
                capability: CAP_CONTEXT_TOTAL.to_string(),
                value: Value::from(tokens),
                raw_value: serde_json::to_value(match value {
                    GgufValue::Unsigned(number) => serde_json::json!(number),
                    GgufValue::Signed(number) => serde_json::json!(number),
                    GgufValue::Float(number) => serde_json::json!(number),
                    GgufValue::Bool(flag) => serde_json::json!(flag),
                    GgufValue::String(text) => serde_json::json!(text),
                })
                .ok(),
                source: source.clone(),
                scope: CapabilityScope::Model,
                confidence: EvidenceConfidence::Advertised,
                observed_at,
                stale: false,
            });
        }
    }
    evidence
}

struct Cursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], GgufError> {
        let end = self.offset.checked_add(len).ok_or(GgufError::Truncated)?;
        if end > self.bytes.len() {
            return Err(GgufError::Truncated);
        }
        let slice = &self.bytes[self.offset..end];
        self.offset = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, GgufError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, GgufError> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("four bytes"),
        ))
    }

    fn u64(&mut self) -> Result<u64, GgufError> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().expect("eight bytes"),
        ))
    }

    fn string(&mut self) -> Result<String, GgufError> {
        let len = usize::try_from(self.u64()?).map_err(|_| GgufError::Truncated)?;
        String::from_utf8(self.take(len)?.to_vec()).map_err(|_| GgufError::BadUtf8)
    }

    /// Read a value. Arrays return `None` because they are not scalar facts;
    /// their elements are still consumed so the cursor advances correctly.
    fn value(&mut self) -> Result<(Option<GgufValue>, u32), GgufError> {
        let kind = self.u32()?;
        let value = match kind {
            0 => Some(GgufValue::Unsigned(u64::from(self.u8()?))),
            1 => Some(GgufValue::Signed(i64::from(self.u8()? as i8))),
            2 => Some(GgufValue::Unsigned(u64::from(u16::from_le_bytes(
                self.take(2)?.try_into().expect("two bytes"),
            )))),
            3 => Some(GgufValue::Signed(i64::from(i16::from_le_bytes(
                self.take(2)?.try_into().expect("two bytes"),
            )))),
            4 => Some(GgufValue::Unsigned(u64::from(self.u32()?))),
            5 => Some(GgufValue::Signed(i64::from(self.u32()? as i32))),
            6 => Some(GgufValue::Float(f32::from_le_bytes(
                self.take(4)?.try_into().expect("four bytes"),
            ) as f64)),
            7 => Some(GgufValue::Bool(self.u8()? != 0)),
            8 => Some(GgufValue::String(self.string()?)),
            9 => {
                let item_kind = self.u32()?;
                let len = self.u64()?;
                for _ in 0..len {
                    let _ = self.read_typed(item_kind)?;
                }
                None
            }
            10 => Some(GgufValue::Unsigned(self.u64()?)),
            11 => Some(GgufValue::Signed(self.u64()? as i64)),
            12 => Some(GgufValue::Float(f64::from_le_bytes(
                self.take(8)?.try_into().expect("eight bytes"),
            ))),
            other => return Err(GgufError::UnsupportedValueType(other)),
        };
        Ok((value, kind))
    }

    fn read_typed(&mut self, kind: u32) -> Result<Option<GgufValue>, GgufError> {
        let value = match kind {
            0 => Some(GgufValue::Unsigned(u64::from(self.u8()?))),
            1 => Some(GgufValue::Signed(i64::from(self.u8()? as i8))),
            2 => Some(GgufValue::Unsigned(u64::from(u16::from_le_bytes(
                self.take(2)?.try_into().expect("two bytes"),
            )))),
            3 => Some(GgufValue::Signed(i64::from(i16::from_le_bytes(
                self.take(2)?.try_into().expect("two bytes"),
            )))),
            4 => Some(GgufValue::Unsigned(u64::from(self.u32()?))),
            5 => Some(GgufValue::Signed(i64::from(self.u32()? as i32))),
            6 => Some(GgufValue::Float(f32::from_le_bytes(
                self.take(4)?.try_into().expect("four bytes"),
            ) as f64)),
            7 => Some(GgufValue::Bool(self.u8()? != 0)),
            8 => Some(GgufValue::String(self.string()?)),
            10 => Some(GgufValue::Unsigned(self.u64()?)),
            11 => Some(GgufValue::Signed(self.u64()? as i64)),
            12 => Some(GgufValue::Float(f64::from_le_bytes(
                self.take(8)?.try_into().expect("eight bytes"),
            ))),
            9 => {
                let nested = self.u32()?;
                let len = self.u64()?;
                for _ in 0..len {
                    let _ = self.read_typed(nested)?;
                }
                None
            }
            other => return Err(GgufError::UnsupportedValueType(other)),
        };
        Ok(value)
    }
}

/// Write a minimal GGUF header for tests and fixtures.
#[cfg(test)]
pub(crate) fn fixture(words: &[(&str, u32)]) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"GGUF");
    bytes.extend_from_slice(&3u32.to_le_bytes());
    bytes.extend_from_slice(&0u64.to_le_bytes());
    bytes.extend_from_slice(&(words.len() as u64).to_le_bytes());
    for (key, value) in words {
        bytes.extend_from_slice(&(key.len() as u64).to_le_bytes());
        bytes.extend_from_slice(key.as_bytes());
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gguf_context_is_model_scoped_advertised_evidence() {
        let bytes = fixture(&[
            ("llama.context_length", 8192),
            ("llama.attention.head_count", 32),
            ("general.name", 0),
        ]);
        let metadata = read_metadata(&bytes).unwrap();
        let evidence = evidence_from_metadata(&metadata, "model.gguf", None);
        assert_eq!(evidence.len(), 1);
        assert_eq!(evidence[0].tokens(), Some(8192));
        assert_eq!(evidence[0].scope, CapabilityScope::Model);
        assert_eq!(evidence[0].confidence, EvidenceConfidence::Advertised);
    }

    #[test]
    fn malformed_gguf_is_an_explicit_error_not_a_default() {
        assert_eq!(read_metadata(b"NOPE").unwrap_err(), GgufError::BadMagic);
        assert_eq!(
            read_metadata(b"GGUF\x03\0").unwrap_err(),
            GgufError::Truncated
        );
    }
}
