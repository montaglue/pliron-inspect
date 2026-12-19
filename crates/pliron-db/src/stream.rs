//! Deserialize the engine's existing wire format without collecting its four
//! arrays into Vecs. Each sequence feeds the same writer as a borrowed Model.
use std::{fmt, io::BufRead, marker::PhantomData};

use anyhow::{Result, ensure};
use serde::{
    Deserializer,
    de::{DeserializeOwned, DeserializeSeed, Error, IgnoredAny, MapAccess, SeqAccess, Visitor},
};

use crate::import::Writer;

pub(crate) fn read(mut reader: impl BufRead, writer: &mut Writer) -> Result<u32> {
    // A single raw engine response starts with the PLSP marker. Keep even
    // very long lines streaming all the way into the model visitor.
    let marker = crate::model::LINE_MARKER.as_bytes();
    if reader.fill_buf()?.first() == marker.first() {
        let mut prefix = vec![0; marker.len()];
        reader.read_exact(&mut prefix)?;
        ensure!(prefix == marker, "invalid pliron-lsp protocol marker");
    }
    let mut de = serde_json::Deserializer::from_reader(reader);
    let root = de.deserialize_map(ModelVisitor(writer, Level::Root))?;
    de.end()?;
    Ok(root)
}

#[derive(Clone, Copy, PartialEq)]
enum Level {
    Root,
    Result,
    Model,
}
struct ModelVisitor<'a, 'db>(&'a mut Writer<'db>, Level);

impl<'de> DeserializeSeed<'de> for ModelVisitor<'_, '_> {
    type Value = u32;
    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<u32, D::Error> {
        de.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for ModelVisitor<'_, '_> {
    type Value = u32;

    fn expecting(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        fmt.write_str("a pliron-lsp Model or analysis result")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<u32, M::Error> {
        const FIELDS: [&str; 9] = [
            "root", "ops", "regions", "blocks", "values", "model", "spans", "opRanges", "result",
        ];
        let mut seen = [false; FIELDS.len()];
        let mut root = None;
        let mut model = None;
        while let Some(key) = map.next_key::<String>()? {
            let Some(index) = FIELDS.iter().position(|name| *name == key) else {
                map.next_value::<IgnoredAny>()?;
                continue;
            };
            if std::mem::replace(&mut seen[index], true) {
                return Err(M::Error::duplicate_field(FIELDS[index]));
            }
            match key.as_str() {
                "root" => root = Some(map.next_value()?),
                "model" if self.1 != Level::Model => {
                    model = Some(map.next_value_seed(ModelVisitor(self.0, Level::Model))?)
                }
                "result" if self.1 == Level::Root => {
                    model = Some(map.next_value_seed(ModelVisitor(self.0, Level::Result))?)
                }
                "model" | "result" => {
                    return Err(M::Error::custom("unexpected nested model envelope"));
                }
                "ops" => map.next_value_seed(Rows::new(|r| self.0.op(r)))?,
                "regions" => map.next_value_seed(Rows::new(|r| self.0.region(r)))?,
                "blocks" => map.next_value_seed(Rows::new(|r| self.0.block(r)))?,
                "values" => map.next_value_seed(Rows::new(|r| self.0.value(r)))?,
                "spans" => {
                    map.next_value_seed(Rows::new(|r| self.0.events.engine(&self.0.lines, r)))?
                }
                "opRanges" => {
                    map.next_value_seed(Rows::new(|r| self.0.events.lsp(&self.0.lines, r)))?
                }
                _ => unreachable!(),
            }
        }
        if seen[8] && seen[..8].contains(&true) {
            return Err(M::Error::custom("mixed result and model fields"));
        }
        if let Some(id) = model {
            if seen[..5].contains(&true) {
                return Err(M::Error::custom("mixed bare and nested model fields"));
            }
            return Ok(id);
        }
        for i in 0..5 {
            if !seen[i] {
                return Err(M::Error::missing_field(FIELDS[i]));
            }
        }
        root.ok_or_else(|| M::Error::missing_field("root"))
    }
}

struct Rows<T, F>(F, PhantomData<T>);

impl<T, F: FnMut(&T) -> Result<()>> Rows<T, F> {
    fn new(append: F) -> Self {
        Self(append, PhantomData)
    }
}

impl<'de, T: DeserializeOwned, F: FnMut(&T) -> Result<()>> DeserializeSeed<'de> for Rows<T, F> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<(), D::Error> {
        de.deserialize_seq(self)
    }
}

impl<'de, T: DeserializeOwned, F: FnMut(&T) -> Result<()>> Visitor<'de> for Rows<T, F> {
    type Value = ();
    fn expecting(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        fmt.write_str("an array of IR records")
    }

    fn visit_seq<S: SeqAccess<'de>>(mut self, mut seq: S) -> Result<(), S::Error> {
        while let Some(row) = seq.next_element::<T>()? {
            (self.0)(&row).map_err(S::Error::custom)?;
        }
        Ok(())
    }
}
