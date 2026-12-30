//! CRDT document core (task 3), built on top of Loro.
//!
//! See `docs/adr/0001-crdt-choice.md` for the library choice rationale.
//!
//! The document is a single rich-text stream. Local methods (`insert`, `delete`,
//! `format`, `unformat`) apply a change and return the operation bytes — a Loro
//! incremental update — that must be published to other peers. `apply_remote`
//! consumes those bytes. The wire format is a Loro update rather than a custom
//! position-based encoding because only the former converges under concurrent
//! edits (see the ADR).
//!
//! All positions are Unicode scalar indices.

use anyhow::{Result, anyhow};
use loro::{ExportMode, LoroDoc, LoroText, LoroValue, TextDelta, VersionVector};
use std::collections::BTreeMap;

/// Root container name holding the document text.
const TEXT_CONTAINER: &str = "text";

/// Attribute key for bold text.
pub const ATTR_BOLD: &str = "bold";
/// Attribute key for italic text.
pub const ATTR_ITALIC: &str = "italic";
/// Attribute key for a hyperlink; the value is the URL.
pub const ATTR_LINK: &str = "link";

/// Value of a text attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttrValue {
    Bool(bool),
    Str(String),
}

impl From<bool> for AttrValue {
    fn from(value: bool) -> Self {
        AttrValue::Bool(value)
    }
}

impl From<&str> for AttrValue {
    fn from(value: &str) -> Self {
        AttrValue::Str(value.to_owned())
    }
}

impl From<String> for AttrValue {
    fn from(value: String) -> Self {
        AttrValue::Str(value)
    }
}

/// A set of attributes applied to a range of text.
///
/// Iteration order is deterministic (sorted by key), which [`Document::export`]
/// relies on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attrs(BTreeMap<String, AttrValue>);

impl Attrs {
    /// Empty attribute set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Bold text.
    pub fn bold() -> Self {
        Self::new().with_bool(ATTR_BOLD, true)
    }

    /// Italic text.
    pub fn italic() -> Self {
        Self::new().with_bool(ATTR_ITALIC, true)
    }

    /// Hyperlink with the given URL.
    pub fn link(url: &str) -> Self {
        Self::new().with_str(ATTR_LINK, url)
    }

    /// Sets a boolean attribute (e.g. `bold`).
    pub fn with_bool(mut self, key: &str, value: bool) -> Self {
        self.0.insert(key.to_owned(), AttrValue::Bool(value));
        self
    }

    /// Sets a string attribute (e.g. `link`).
    pub fn with_str(mut self, key: &str, value: &str) -> Self {
        self.0.insert(key.to_owned(), AttrValue::Str(value.to_owned()));
        self
    }

    /// Whether the set is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Iterates over attributes in deterministic (sorted by key) order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &AttrValue)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v))
    }
}

/// A collaborative rich-text document (CRDT).
///
/// The document is a handle over a shared Loro log: clone it via `Arc` (the
/// session layer does this in task 4) — the inner [`LoroDoc`] has interior
/// mutability, so all methods take `&self`.
pub struct Document {
    inner: LoroDoc,
    text: LoroText,
}

impl Default for Document {
    fn default() -> Self {
        Self::new()
    }
}

impl Document {
    /// Creates a new empty document with a unique peer id.
    pub fn new() -> Self {
        let inner = LoroDoc::new();
        let text = inner.get_text(TEXT_CONTAINER);
        Self { inner, text }
    }

    /// Inserts `text` at the Unicode position `pos` and applies `attrs` to the
    /// inserted range. Returns the operation bytes (Loro update) to publish.
    pub fn insert(&self, pos: usize, text: &str, attrs: &Attrs) -> Result<Vec<u8>> {
        let before = self.inner.oplog_vv();
        self.text
            .insert(pos, text)
            .map_err(|e| anyhow!("insert at {pos}: {e}"))?;
        if !attrs.is_empty() {
            let end = pos + text.chars().count();
            self.mark_range(pos, end, attrs)?;
        }
        self.updates_since(before)
    }

    /// Deletes `len` characters starting at the Unicode position `pos`.
    /// Returns the operation bytes (Loro update) to publish.
    pub fn delete(&self, pos: usize, len: usize) -> Result<Vec<u8>> {
        let before = self.inner.oplog_vv();
        self.text
            .delete(pos, len)
            .map_err(|e| anyhow!("delete [{pos}, +{len}): {e}"))?;
        self.updates_since(before)
    }

    /// Applies `attrs` to the range `[pos, pos + len)`.
    /// Returns the operation bytes (Loro update) to publish.
    pub fn format(&self, pos: usize, len: usize, attrs: &Attrs) -> Result<Vec<u8>> {
        let before = self.inner.oplog_vv();
        if len > 0 && !attrs.is_empty() {
            self.mark_range(pos, pos + len, attrs)?;
        }
        self.updates_since(before)
    }

    /// Removes the given attribute keys from the range `[pos, pos + len)`.
    /// Returns the operation bytes (Loro update) to publish.
    pub fn unformat(&self, pos: usize, len: usize, keys: &[&str]) -> Result<Vec<u8>> {
        let before = self.inner.oplog_vv();
        if len > 0 {
            for key in keys {
                self.text
                    .unmark(pos..pos + len, key)
                    .map_err(|e| anyhow!("unformat {key} at [{pos}, +{len}): {e}"))?;
            }
        }
        self.updates_since(before)
    }

    /// Full-content replace: clear the document then insert `text` with `attrs`.
    ///
    /// Used by the frontend adapter when a precise delta is hard to form
    /// (task 6.2). Returns a single Loro update covering both the delete and
    /// the insert (idempotent under replication).
    pub fn set_text(&self, text: &str, attrs: &Attrs) -> Result<Vec<u8>> {
        let before = self.inner.oplog_vv();
        let len = self.len();
        if len > 0 {
            self.text
                .delete(0, len)
                .map_err(|e| anyhow!("set_text clear: {e}"))?;
        }
        if !text.is_empty() {
            self.text
                .insert(0, text)
                .map_err(|e| anyhow!("set_text insert: {e}"))?;
            if !attrs.is_empty() {
                let end = text.chars().count();
                self.mark_range(0, end, attrs)?;
            }
        }
        self.updates_since(before)
    }

    /// Applies a remote operation — bytes produced by [`Document::insert`],
    /// [`Document::delete`], [`Document::format`] or [`Document::unformat`] on
    /// another peer. Idempotent: re-applying the same bytes changes nothing.
    pub fn apply_remote(&self, op_bytes: &[u8]) -> Result<()> {
        if op_bytes.is_empty() {
            return Ok(());
        }
        self.inner
            .import(op_bytes)
            .map_err(|e| anyhow!("apply_remote: {e}"))?;
        Ok(())
    }

    /// Current plain text content.
    pub fn text(&self) -> String {
        self.text.to_string()
    }

    /// Current text length in Unicode scalar values.
    pub fn len(&self) -> usize {
        self.text.len_unicode()
    }

    /// Current rich-text state as delta segments: each inserted chunk together
    /// with the attributes active in it. Used to inspect marks (bold/italic/
    /// link) and by the frontend adapter (task 6).
    pub fn delta(&self) -> Vec<TextDelta> {
        self.text.to_delta()
    }

    /// Whether the document text is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Exports a full self-contained snapshot (state + history) for
    /// persistence. Restored with [`Document::load`].
    pub fn save(&self) -> Result<Vec<u8>> {
        self.inner
            .export(ExportMode::Snapshot)
            .map_err(|e| anyhow!("save snapshot: {e}"))
    }

    /// Restores a document from bytes produced by [`Document::save`].
    pub fn load(bytes: &[u8]) -> Result<Self> {
        let inner = LoroDoc::new();
        inner
            .import(bytes)
            .map_err(|e| anyhow!("load snapshot: {e}"))?;
        let text = inner.get_text(TEXT_CONTAINER);
        Ok(Self { inner, text })
    }

    /// Deterministic byte fingerprint of the current visible state (text +
    /// marks). Two documents with identical visible content produce identical
    /// bytes; used to verify convergence in tests.
    pub fn export(&self) -> Vec<u8> {
        // Layout (all integers little-endian):
        //   u32 segment_count
        //   segment: u32 text_len, text bytes, u16 attr_count
        //   attr:    u16 key_len, key bytes, u8 tag, payload
        //            tag 0 = bool (u8), 1 = str (u32 len + bytes),
        //            2 = other (Debug repr, u32 len + bytes)
        let delta = self.text.to_delta();
        let mut out = Vec::new();
        out.extend_from_slice(&(delta.len() as u32).to_le_bytes());
        for segment in &delta {
            // The current state contains only inserts; retain/delete appear in diffs.
            let TextDelta::Insert { insert, attributes } = segment else {
                continue;
            };
            out.extend_from_slice(&(insert.len() as u32).to_le_bytes());
            out.extend_from_slice(insert.as_bytes());
            let attrs: BTreeMap<&String, &LoroValue> = attributes
                .as_ref()
                .map(|map| map.iter().collect())
                .unwrap_or_default();
            out.extend_from_slice(&(attrs.len() as u16).to_le_bytes());
            for (key, value) in attrs {
                out.extend_from_slice(&(key.len() as u16).to_le_bytes());
                out.extend_from_slice(key.as_bytes());
                match value {
                    LoroValue::Bool(b) => {
                        out.push(0);
                        out.push(u8::from(*b));
                    }
                    LoroValue::String(s) => {
                        out.push(1);
                        let bytes = s.as_str().as_bytes();
                        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                        out.extend_from_slice(bytes);
                    }
                    other => {
                        out.push(2);
                        let repr = format!("{other:?}").into_bytes();
                        out.extend_from_slice(&(repr.len() as u32).to_le_bytes());
                        out.extend_from_slice(&repr);
                    }
                }
            }
        }
        out
    }

    /// Applies `attrs` to `[start, end)` as Loro marks.
    fn mark_range(&self, start: usize, end: usize, attrs: &Attrs) -> Result<()> {
        for (key, value) in attrs.iter() {
            let value = match value {
                AttrValue::Bool(b) => LoroValue::from(*b),
                AttrValue::Str(s) => LoroValue::from(s.as_str()),
            };
            self.text
                .mark(start..end, key, value)
                .map_err(|e| anyhow!("mark {key} [{start}, +{}): {e}", end - start))?;
        }
        Ok(())
    }

    /// Exports the history added since `before` as operation bytes.
    fn updates_since(&self, before: VersionVector) -> Result<Vec<u8>> {
        self.inner
            .export(ExportMode::updates(&before))
            .map_err(|e| anyhow!("export updates: {e}"))
    }
}