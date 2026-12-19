//! Adapter for existing callers of the pliron-lsp protocol. Reading a full
//! record here explicitly collects its lists. Graph queries can skip them.
pub use pliron_lsp_protocol::*;

use crate::{EdgeKind as E, NodeId as Id, NodeKind as K, Snapshot};
use anyhow::{Result, bail};

fn pos((line, column): (u32, u32)) -> Pos {
    Pos { line, column }
}

impl Snapshot {
    fn ids(&self, id: Id, kind: E) -> Result<Vec<u32>> {
        self.edges(id, kind)?.map(|r| Ok(r?.parts().1)).collect()
    }

    pub fn op(&self, i: u32) -> Result<OpInfo> {
        let id = Id::Operation(i);
        let record = self.record(id)?;
        let K::Operation {
            name,
            symbol,
            traits,
            location,
            attributes,
            notes,
        } = record.kind
        else {
            bail!("invalid operation record")
        };
        Ok(OpInfo {
            opid: name,
            symbol,
            traits,
            pos: location.map(pos),
            notes,
            attrs: attributes
                .into_iter()
                .map(|a| AttrInfo {
                    key: a.key,
                    text: a.text,
                    truncated: a.truncated,
                })
                .collect(),
            parent_block: record.parent.map(|p| p.parts().1),
            regions: self.ids(id, E::Region)?,
            operands: self.ids(id, E::Operand)?,
            results: self.ids(id, E::Result)?,
            successors: self.ids(id, E::Successor)?,
        })
    }

    pub fn region(&self, i: u32) -> Result<RegionInfo> {
        let id = Id::Region(i);
        let Some(Id::Operation(parent_op)) = self.record(id)?.parent else {
            bail!("invalid region parent")
        };
        Ok(RegionInfo {
            parent_op,
            blocks: self.ids(id, E::Block)?,
        })
    }

    pub fn block(&self, i: u32) -> Result<BlockInfo> {
        let id = Id::Block(i);
        let record = self.record(id)?;
        let Some(Id::Region(region)) = record.parent else {
            bail!("invalid block parent")
        };
        let K::Block { label, location } = record.kind else {
            bail!("invalid block record")
        };
        Ok(BlockInfo {
            label,
            pos: location.map(pos),
            region,
            args: self.ids(id, E::Argument)?,
            ops: self.ids(id, E::Operation)?,
        })
    }

    pub fn value(&self, i: u32) -> Result<ValueInfo> {
        let r = self.record(Id::Value(i))?;
        let (def, ty, given_name) = match (r.kind, r.parent) {
            (K::Result { index, ty, name }, Some(Id::Operation(op))) => {
                (ValueDef::Result { op, index }, ty, name)
            }
            (K::BlockArgument { index, ty, name }, Some(Id::Block(block))) => {
                (ValueDef::Arg { block, index }, ty, name)
            }
            (
                K::Detached {
                    unresolved,
                    ty,
                    name,
                },
                None,
            ) => (ValueDef::Detached { unresolved }, ty, name),
            _ => bail!("invalid value record"),
        };
        Ok(ValueInfo {
            def,
            ty,
            given_name,
        })
    }
}
