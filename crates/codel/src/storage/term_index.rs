//! Per-segment numeric term index: `value -> doc ordinals`, without the column.
//!
//! A writer that has just changed one file asks the store which documents sit
//! behind a path hash. Answering that from the [`doc_values`](super::doc_values)
//! numeric column costs an inflate plus a 16-bytes-per-row sorted index rebuild
//! for the whole column, even when the answer is forty rows: measured at 96 ms
//! for one path on the 467k-document graph segment, on every save.
//!
//! The term index is that answer, kept as its own segment section
//! ([`SectionType::TermIndex`](super::segment::SectionType::TermIndex)) so a
//! lookup inflates a few kilobytes and builds no per-row structure. It is
//! advisory in exactly the way the `.sidx` side-car is: a segment without one
//! (an older segment, or a column whose values are too scattered to index)
//! falls back to the column, and nothing depends on the section being there.
//!
//! ## Wire format
//!
//! The section payload is `\"CTI1\"`, the length of the uncompressed body as a
//! `u32`, and the body behind one zstd frame:
//!
//! ```text
//! u32            field count
//! per field:
//!   u16          name length, UTF-8 name follows
//!   u32          row count the index was built over
//!   u32          term count
//!   terms × i64  term values (LE), ascending by their f64 reading
//!   (terms + 1) × u32   byte offset of each posting list, then the end offset
//!   postings     per term: varint count, varint first ordinal, varint deltas
//! ```
//!
//! Values keep the column's own encoding — the `i64` bit pattern of the number
//! — and keep the column's order, the `f64` reading of those bits, so a term
//! lookup and a range bisect agree with [`NumericColumn::range_doc_ids`].
//!
//! ## Which columns get one
//!
//! A column is indexed when its terms are repeated enough for the posting list
//! to be the smaller way to say it: at least four rows per term. A path column
//! holds a few thousand terms over a few hundred thousand rows and is the
//! intended case; a fingerprint column holds a term per row and is left alone,
//! which is what stops the index from adding a posting list per document.
//!
//! [`NumericColumn::range_doc_ids`]: super::doc_values::NumericColumn::range_doc_ids

use super::doc_values::NumericColumn;
use super::{Result, StorageError};
use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use std::io::Cursor;

/// Magic of the term-index section payload.
const MAGIC: &[u8; 4] = b"CTI1";

/// Rows per term a column needs before an index is worth its bytes.
const MIN_ROWS_PER_TERM: u64 = 4;

/// Term index for one segment: one posting list per distinct numeric value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TermIndex {
    fields: Vec<FieldTerms>,
}

/// Posting lists of one numeric field.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FieldTerms {
    field: String,
    doc_count: u32,
    /// Term values, ascending by their `f64` reading. Ascending lets a lookup
    /// bisect, and equality is all a term lookup needs.
    values: Vec<i64>,
    /// `offsets[i]..offsets[i + 1]` is term `i`'s posting list in `postings`.
    offsets: Vec<u32>,
    postings: Vec<u8>,
}

impl TermIndex {
    /// Build an index over `columns`, keeping only the columns worth one.
    ///
    /// Returns `None` when no column qualifies: an index over a column of
    /// distinct values would cost a posting list per row and answer nothing no
    /// other read cannot.
    #[must_use]
    pub fn build(
        columns: &std::collections::BTreeMap<String, super::doc_values::Column>,
    ) -> Option<Self> {
        let fields: Vec<FieldTerms> = columns
            .iter()
            .filter_map(|(name, column)| match column {
                super::doc_values::Column::Numeric(numeric) => FieldTerms::build(name, numeric),
                _ => None,
            })
            .collect();
        if fields.is_empty() {
            return None;
        }
        Some(Self { fields })
    }

    /// Index of `field`, when this segment carries one.
    #[must_use]
    pub fn field(&self, field: &str) -> Option<&FieldTerms> {
        self.fields.iter().find(|entry| entry.field == field)
    }

    /// Fields this index answers for, in encoded order.
    pub fn field_names(&self) -> impl Iterator<Item = &str> {
        self.fields.iter().map(|entry| entry.field.as_str())
    }

    /// Encode as the `TermIndex` section payload, zstd-compressed.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut body = Vec::new();
        body.write_u32::<LittleEndian>(self.fields.len() as u32)
            .expect("vec write");
        for field in &self.fields {
            body.write_u16::<LittleEndian>(field.field.len() as u16)
                .expect("vec write");
            body.extend_from_slice(field.field.as_bytes());
            body.write_u32::<LittleEndian>(field.doc_count)
                .expect("vec write");
            body.write_u32::<LittleEndian>(field.values.len() as u32)
                .expect("vec write");
            for value in &field.values {
                body.write_i64::<LittleEndian>(*value).expect("vec write");
            }
            for offset in &field.offsets {
                body.write_u32::<LittleEndian>(*offset).expect("vec write");
            }
            body.extend_from_slice(&field.postings);
        }
        let compressed = zstd::encode_all(&body[..], super::doc_values::DV_ZSTD_LEVEL)
            .unwrap_or_else(|_| zstd::encode_all(&body[..], 1).unwrap_or_else(|_| body.clone()));
        let mut out = Vec::with_capacity(compressed.len() + 8);
        out.extend_from_slice(MAGIC);
        out.write_u32::<LittleEndian>(body.len() as u32)
            .expect("vec write");
        out.extend_from_slice(&compressed);
        out
    }

    /// Decode a `TermIndex` section payload.
    ///
    /// # Errors
    ///
    /// A payload that does not start with the magic, declares a body longer
    /// than its frame, or whose postings run past the body. A damaged index
    /// fails the lookup rather than answering from a half-parsed one.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 8 || &bytes[..4] != MAGIC {
            return Err(StorageError::Other(anyhow::anyhow!(
                "term index magic mismatch"
            )));
        }
        let declared = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
        let body = zstd::decode_all(&bytes[8..])
            .map_err(|e| StorageError::Other(anyhow::anyhow!("term index zstd decompress: {e}")))?;
        if body.len() != declared {
            return Err(StorageError::Other(anyhow::anyhow!(
                "term index body is {} bytes, header says {declared}",
                body.len()
            )));
        }
        let mut cur = Cursor::new(&body[..]);
        let map_io = |e: std::io::Error| StorageError::Other(anyhow::anyhow!("term index: {e}"));
        let field_count = cur.read_u32::<LittleEndian>().map_err(map_io)?;
        let mut fields = Vec::new();
        for _ in 0..field_count {
            let name_len = cur.read_u16::<LittleEndian>().map_err(map_io)? as usize;
            let name_start = cur.position() as usize;
            let name_end = name_start + name_len;
            let name = body
                .get(name_start..name_end)
                .ok_or_else(|| {
                    StorageError::Other(anyhow::anyhow!("term index: field name runs past body"))
                })
                .and_then(|raw| {
                    String::from_utf8(raw.to_vec()).map_err(|e| {
                        StorageError::Other(anyhow::anyhow!("term index field name utf8: {e}"))
                    })
                })?;
            cur.set_position(name_end as u64);
            let doc_count = cur.read_u32::<LittleEndian>().map_err(map_io)?;
            let term_count = cur.read_u32::<LittleEndian>().map_err(map_io)? as usize;
            let mut values = Vec::with_capacity(term_count);
            for _ in 0..term_count {
                values.push(cur.read_i64::<LittleEndian>().map_err(map_io)?);
            }
            let mut offsets = Vec::with_capacity(term_count + 1);
            for _ in 0..=term_count {
                offsets.push(cur.read_u32::<LittleEndian>().map_err(map_io)?);
            }
            let postings_start = cur.position() as usize;
            let postings_len = offsets.last().copied().unwrap_or(0) as usize;
            let postings_end = postings_start + postings_len;
            let postings = body
                .get(postings_start..postings_end)
                .ok_or_else(|| {
                    StorageError::Other(anyhow::anyhow!("term index: postings run past body"))
                })?
                .to_vec();
            cur.set_position(postings_end as u64);
            fields.push(FieldTerms {
                field: name,
                doc_count,
                values,
                offsets,
                postings,
            });
        }
        Ok(Self { fields })
    }
}

impl FieldTerms {
    /// Build the posting lists of `column` when it repeats enough to be worth
    /// them, else `None`.
    fn build(field: &str, column: &NumericColumn) -> Option<Self> {
        if column.sorted.is_empty() {
            return None;
        }
        let term_count = Self::count_terms(&column.sorted);
        if term_count == 0 || term_count * MIN_ROWS_PER_TERM > column.live_count {
            return None;
        }
        let mut values = Vec::with_capacity(term_count as usize);
        let mut offsets = Vec::with_capacity(term_count as usize + 1);
        let mut postings = Vec::new();
        let mut ordinals: Vec<u32> = Vec::new();
        let mut start = 0usize;
        while start < column.sorted.len() {
            let value = column.sorted[start].0;
            let mut end = start;
            while end < column.sorted.len() && column.sorted[end].0 == value {
                end += 1;
            }
            ordinals.clear();
            ordinals.extend(column.sorted[start..end].iter().map(|(_, doc)| *doc));
            ordinals.sort_unstable();
            offsets.push(u32::try_from(postings.len()).ok()?);
            values.push(value);
            write_u64_varint(&mut postings, ordinals.len() as u64);
            let mut previous = 0u32;
            for (position, ordinal) in ordinals.iter().enumerate() {
                if position == 0 {
                    write_u64_varint(&mut postings, u64::from(*ordinal));
                } else {
                    write_u64_varint(&mut postings, u64::from(*ordinal - previous));
                }
                previous = *ordinal;
            }
            start = end;
        }
        offsets.push(u32::try_from(postings.len()).ok()?);
        Some(Self {
            field: field.to_string(),
            doc_count: column.doc_count,
            values,
            offsets,
            postings,
        })
    }

    /// Number of distinct values, which `sorted` groups adjacently.
    fn count_terms(sorted: &[(i64, u32)]) -> u64 {
        let mut terms = 0u64;
        let mut previous: Option<i64> = None;
        for (value, _) in sorted {
            if previous != Some(*value) {
                terms += 1;
                previous = Some(*value);
            }
        }
        terms
    }

    /// Distinct values this field is indexed by, ascending by `f64` reading.
    #[must_use]
    pub fn terms(&self) -> &[i64] {
        &self.values
    }

    /// Rows the index was built over.
    #[must_use]
    pub fn doc_count(&self) -> u32 {
        self.doc_count
    }

    /// Ordinals of the rows whose value is `term`, or empty when no row holds
    /// it. `term` is the column's own encoding of the number.
    ///
    /// The answer is sorted by ordinal, which is the order the postings were
    /// written in: a caller resolving rows wants them stable, and the sort cost
    /// nothing at build time.
    #[must_use]
    pub fn doc_ids(&self, term: i64) -> Vec<u32> {
        let target = f64::from_bits(term as u64);
        let position = self
            .values
            .partition_point(|value| f64::from_bits(*value as u64) < target);
        let Some(value) = self.values.get(position) else {
            return Vec::new();
        };
        if f64::from_bits(*value as u64) != target {
            return Vec::new();
        }
        self.posting_list(position)
    }

    /// Ordinals of term `index`.
    fn posting_list(&self, index: usize) -> Vec<u32> {
        let (Some(start), Some(end)) = (self.offsets.get(index), self.offsets.get(index + 1))
        else {
            return Vec::new();
        };
        let (start, end) = (*start as usize, *end as usize);
        let Some(bytes) = self.postings.get(start..end) else {
            return Vec::new();
        };
        let mut cur = Cursor::new(bytes);
        let Ok(count) = read_u64_varint(&mut cur) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
        let mut previous = 0u32;
        for position in 0..count {
            let Ok(raw) = read_u64_varint(&mut cur) else {
                return Vec::new();
            };
            let ordinal = if position == 0 {
                u32::try_from(raw).unwrap_or(u32::MAX)
            } else {
                previous.saturating_add(u32::try_from(raw).unwrap_or(u32::MAX))
            };
            if ordinal == u32::MAX {
                return Vec::new();
            }
            out.push(ordinal);
            previous = ordinal;
        }
        out
    }
}

fn write_u64_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn read_u64_varint(cur: &mut Cursor<&[u8]>) -> Result<u64> {
    let mut out = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = cur
            .read_u8()
            .map_err(|e| StorageError::Other(anyhow::anyhow!("term index varint: {e}")))?;
        out |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(out);
        }
    }
    Err(StorageError::Other(anyhow::anyhow!(
        "term index varint longer than 64 bits"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(values: &[Option<i64>]) -> NumericColumn {
        NumericColumn::from_iter(values.iter().copied())
    }

    #[test]
    fn postings_answer_every_term_and_nothing_else() {
        // Four rows per term, so the column clears the density a posting list
        // has to be worth its bytes.
        let col = column(&[
            Some(7),
            Some(9),
            Some(7),
            Some(11),
            Some(9),
            Some(11),
            Some(7),
            Some(11),
            Some(7),
            Some(9),
            Some(11),
            Some(9),
            None,
            None,
        ]);
        let index = FieldTerms::build("path", &col).expect("repeated values get an index");
        assert_eq!(index.doc_ids(7), vec![0, 2, 6, 8]);
        assert_eq!(index.doc_ids(9), vec![1, 4, 9, 11]);
        assert_eq!(index.doc_ids(11), vec![3, 5, 7, 10]);
        assert!(index.doc_ids(8).is_empty());
        assert!(index.doc_ids(0).is_empty());
        assert_eq!(index.terms().len(), 3);
        assert_eq!(index.doc_count(), 14);
    }

    #[test]
    fn round_trip_through_the_section_payload() {
        // Terms arrive as the f64 bit pattern of the number, the encoding
        // `shard.rs` hands to a term lookup, so negatives and wide values are
        // exercised the way the store writes them.
        let neg = (-3.0f64).to_bits() as i64;
        let pos = (4.0f64).to_bits() as i64;
        let wide = (1e12f64).to_bits() as i64;
        let col = column(&[
            Some(neg),
            Some(pos),
            Some(neg),
            Some(wide),
            Some(pos),
            Some(neg),
            Some(wide),
            Some(pos),
            Some(neg),
            Some(wide),
            Some(pos),
            Some(wide),
        ]);
        let field = FieldTerms::build("s", &col).expect("indexed");
        let index = TermIndex {
            fields: vec![field, FieldTerms::build("t", &col).expect("indexed")],
        };
        let decoded = TermIndex::decode(&index.encode()).expect("decodes");
        assert_eq!(decoded, index);
        let s = decoded.field("s").expect("s is indexed");
        assert_eq!(s.doc_ids(neg), vec![0, 2, 5, 8]);
        assert_eq!(s.doc_ids(wide), vec![3, 6, 9, 11]);
        assert!(s.doc_ids(0).is_empty());
        assert!(decoded.field("absent").is_none());
    }

    #[test]
    fn a_column_of_distinct_values_gets_no_index() {
        let col = column(&[Some(1), Some(2), Some(3), Some(4), Some(5)]);
        assert!(FieldTerms::build("f", &col).is_none());
    }

    #[test]
    fn an_index_decodes_even_when_a_term_is_absent_from_the_column() {
        // Regression guard for the bisect: a term between two indexed values
        // and a term past the last one both answer empty, not the neighbour.
        let col = column(&[
            Some(10),
            Some(10),
            Some(20),
            Some(20),
            Some(30),
            Some(30),
            Some(10),
            Some(10),
            Some(20),
            Some(20),
            Some(30),
            Some(30),
        ]);
        let field = FieldTerms::build("p", &col).expect("indexed");
        assert!(field.doc_ids(15).is_empty());
        assert!(field.doc_ids(31).is_empty());
        assert!(field.doc_ids(0).is_empty());
        assert_eq!(field.doc_ids(30), vec![4, 5, 10, 11]);
    }

    #[test]
    fn a_damaged_payload_is_an_error_not_a_guess() {
        let col = column(&[Some(1), Some(1), Some(1), Some(1)]);
        let field = FieldTerms::build("p", &col).expect("indexed");
        let packed = TermIndex {
            fields: vec![field],
        }
        .encode();
        assert!(TermIndex::decode(&packed[..6]).is_err());
        let mut wrong_magic = packed.clone();
        wrong_magic[0] = b'X';
        assert!(TermIndex::decode(&wrong_magic).is_err());
        let mut wrong_body = packed;
        wrong_body[4] = wrong_body[4].wrapping_add(1);
        assert!(TermIndex::decode(&wrong_body).is_err());
    }
}
