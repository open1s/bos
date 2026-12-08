//! Field schema handed to the planner.
//!
//! Upstream `xerj-query::planner` threads a `xerj_common::types::Schema` through
//! every recursive plan so a sub-plan can pick a scan strategy (BKD range scan
//! for a numeric point field, FST prefix scan for a keyword field, …). The
//! planner in this port keeps that parameter and that intent; the type here is
//! the minimal field description it needs, so codel does not take a dependency
//! on xerj's schema crate (mappings, dynamic templates, doc-value formats).
//!
//! A schema is a name → [`Field`] map. [`Schema::empty`] is what a caller passes
//! when it has no mapping at all: planning then assumes every field is indexed
//! and searchable, which is the permissive choice a schemaless index needs.

use std::collections::BTreeMap;

/// How a field's values are indexed, which is what a scan strategy keys on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FieldKind {
    /// Tokenized text: match/phrase queries run against postings.
    #[default]
    Text,
    /// A single verbatim token: term/prefix/wildcard queries run against the FST.
    Keyword,
    /// A number: range queries may use a point tree.
    Numeric,
    /// A date: range queries resolve bounds through the date math parser.
    Date,
    /// A boolean.
    Boolean,
    /// Indexed but not searchable (stored only).
    Stored,
}

/// One field in the schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    /// Field name as it appears in a query.
    pub name: String,
    /// How values are indexed.
    pub kind: FieldKind,
    /// Whether full-text queries may search this field.
    pub searchable: bool,
}

impl Field {
    /// A searchable field of `kind` named `name`.
    #[must_use]
    pub fn new(name: impl Into<String>, kind: FieldKind) -> Self {
        Self {
            name: name.into(),
            kind,
            searchable: true,
        }
    }

    /// The same field, excluded from full-text search.
    #[must_use]
    pub fn not_searchable(mut self) -> Self {
        self.searchable = false;
        self
    }
}

/// Name → [`Field`] mapping used for planning.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Schema {
    fields: BTreeMap<String, Field>,
}

impl Schema {
    /// A schema that knows no fields.
    ///
    /// Planning treats an unknown field as indexed and searchable, so an empty
    /// schema is the right argument for a schemaless index.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Build a schema from its fields.
    #[must_use]
    pub fn from_fields(fields: impl IntoIterator<Item = Field>) -> Self {
        let mut schema = Self::default();
        for field in fields {
            schema.fields.insert(field.name.clone(), field);
        }
        schema
    }

    /// Add or replace one field.
    pub fn insert(&mut self, field: Field) {
        self.fields.insert(field.name.clone(), field);
    }

    /// Look a field up by name.
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&Field> {
        self.fields.get(name)
    }

    /// How `name` is indexed, or `None` when the schema does not describe it.
    #[must_use]
    pub fn kind(&self, name: &str) -> Option<FieldKind> {
        self.fields.get(name).map(|field| field.kind)
    }

    /// Whether full-text queries may search `name`. An unknown field is
    /// searchable, because a schemaless index indexes everything it is given.
    #[must_use]
    pub fn is_searchable(&self, name: &str) -> bool {
        self.fields.get(name).is_none_or(|field| field.searchable)
    }

    /// Number of described fields.
    #[must_use]
    pub fn len(&self) -> usize {
        self.fields.len()
    }

    /// `true` when no field is described.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// Iterate the described fields in name order.
    pub fn iter(&self) -> impl Iterator<Item = &Field> {
        self.fields.values()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_field_is_searchable_so_a_schemaless_index_can_plan() {
        let schema = Schema::empty();
        assert!(schema.is_searchable("anything"));
        assert_eq!(schema.kind("anything"), None);
        assert!(schema.is_empty());
    }

    #[test]
    fn a_declared_field_reports_its_kind_and_searchability() {
        let schema = Schema::from_fields([
            Field::new("path", FieldKind::Keyword),
            Field::new("source", FieldKind::Text).not_searchable(),
        ]);
        assert_eq!(schema.kind("path"), Some(FieldKind::Keyword));
        assert!(schema.is_searchable("path"));
        assert!(!schema.is_searchable("source"));
        assert_eq!(schema.len(), 2);
        assert_eq!(
            schema
                .iter()
                .map(|field| field.name.as_str())
                .collect::<Vec<_>>(),
            ["path", "source"]
        );
    }
}
