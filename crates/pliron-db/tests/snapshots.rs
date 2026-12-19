use anyhow::Result;
use pliron_db::{
    Database, Snapshot, SnapshotId, Use,
    model::{AttrInfo, BlockInfo, Model, OpInfo, Pos, RegionInfo, ValueDef, ValueInfo},
};

const SOURCE: &str = "module @m {\r\n  π = a; b π, π\n}";

fn model() -> Model {
    Model {
        root: 0,
        ops: vec![
            OpInfo {
                opid: "module".into(),
                regions: vec![0],
                symbol: Some("m".into()),
                pos: Some(Pos { line: 1, column: 1 }),
                ..Default::default()
            },
            OpInfo {
                opid: "a".into(),
                parent_block: Some(0),
                results: vec![0],
                pos: Some(Pos { line: 2, column: 7 }),
                attrs: vec![AttrInfo {
                    key: "attr".into(),
                    text: "a\nb…".into(),
                    truncated: true,
                }],
                ..Default::default()
            },
            OpInfo {
                opid: "b".into(),
                parent_block: Some(0),
                operands: vec![0, 0],
                successors: vec![1],
                pos: Some(Pos {
                    line: 2,
                    column: 10,
                }),
                ..Default::default()
            },
        ],
        regions: vec![RegionInfo {
            parent_op: 0,
            blocks: vec![0, 1],
        }],
        blocks: vec![
            BlockInfo {
                ops: vec![1, 2],
                ..Default::default()
            },
            BlockInfo {
                args: vec![1],
                ..Default::default()
            },
        ],
        values: vec![
            ValueInfo {
                def: ValueDef::Result { op: 1, index: 0 },
                ty: "i32".into(),
                given_name: Some("π".into()),
            },
            ValueInfo {
                def: ValueDef::Arg { block: 1, index: 0 },
                ty: "i32".into(),
                given_name: None,
            },
            ValueInfo {
                def: ValueDef::Detached { unresolved: true },
                ty: "?".into(),
                given_name: None,
            },
        ],
    }
}

#[test]
fn reopen_without_inputs_and_traverse() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("ir.db");
    let id = Database::open(&path)?
        .import_json(SOURCE.as_bytes(), serde_json::to_vec(&model())?.as_slice())?;
    let ir = Snapshot::open(&path, id)?;
    assert_eq!(ir.summary().lines, 3);
    assert_eq!(ir.line(1)?, "module @m {\r\n");
    assert_eq!(ir.line(2)?, "  π = a; b π, π\n");
    assert_eq!(ir.line(3)?, "}");
    assert_eq!(ir.ops_on_line(2)?.collect::<Result<Vec<_>>>()?, [1, 2]);
    let root = ir.op(ir.summary().root)?;
    let region = ir.region(root.regions[0])?;
    let entry = ir.block(region.blocks[0])?;
    let branch = ir.op(entry.ops[1])?;
    assert_eq!(ir.block(branch.successors[0])?.args, [1]);
    assert_eq!(ir.op(entry.ops[0])?, model().ops[1]);
    for (i, expected) in model().values.into_iter().enumerate() {
        assert_eq!(ir.value(i as u32)?, expected);
    }
    assert_eq!(
        ir.uses(branch.operands[0])?.collect::<Result<Vec<_>>>()?,
        [
            Use {
                user: 2,
                operand: 0
            },
            Use {
                user: 2,
                operand: 1
            }
        ]
    );
    assert_eq!(ir.uses(1)?.count(), 0);
    assert!(ir.line(0).is_err());
    assert!(ir.line(4).is_err());
    assert!(ir.op(3).is_err());
    assert!(ir.uses(3).is_err());
    Ok(())
}

#[test]
fn indexes_are_scoped_and_preserve_duplicates() -> Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let db = Database::open(file.path())?;
    let first = db.import_model(SOURCE.as_bytes(), &model())?;
    let before = db.snapshot(first)?;
    let mut changed = model();
    changed.ops[1].symbol = Some("m".into());
    changed.ops[1].pos = Some(Pos {
        line: 2,
        column: 12,
    });
    changed.ops[2].operands.clear();
    let second = db.import_model(SOURCE.as_bytes(), &changed)?;
    let after = db.snapshot(second)?;
    assert_eq!(before.lookup_symbol("m")?.collect::<Result<Vec<_>>>()?, [0]);
    assert_eq!(
        after.lookup_symbol("m")?.collect::<Result<Vec<_>>>()?,
        [0, 1]
    );
    assert_eq!(after.lookup_symbol("missing")?.count(), 0);
    assert_eq!(after.ops_on_line(2)?.collect::<Result<Vec<_>>>()?, [2, 1]);
    assert_eq!(before.uses(0)?.count(), 2);
    assert_eq!(after.uses(0)?.count(), 0);
    assert_eq!(
        db.snapshots()?.collect::<Result<Vec<_>>>()?,
        [
            (first, before.summary().clone()),
            (second, after.summary().clone())
        ]
    );
    assert!(db.snapshot(SnapshotId(42)).is_err());
    Ok(())
}

#[test]
fn failed_imports_publish_nothing() -> Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let db = Database::open(file.path())?;
    let source = SOURCE.as_bytes();
    let mut invalid = model();
    invalid.ops[0].symbol = Some("bad".into());
    invalid.ops[1].results.push(4);
    assert!(db.import_model(source, &invalid).is_err());
    let mut json = serde_json::to_vec(&model())?;
    json.push(b'x');
    assert!(db.import_json(source, json.as_slice()).is_err());
    assert!(
        db.import_json(source, &b"{\"root\":0,\"ops\":[]}"[..])
            .is_err()
    );
    assert!(db.import_model(source, &Model::default()).is_err());
    assert!(db.import_model(&b"one line"[..], &model()).is_err());
    assert_eq!(db.snapshots()?.count(), 0);
    let id = db.import_model(source, &model())?;
    assert_eq!(db.snapshot(id)?.lookup_symbol("bad")?.count(), 0);
    Ok(())
}

#[test]
fn seek_between_pages_and_oversized_rows() -> Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let db = Database::open(file.path())?;
    let mut m = model();
    let mut source = format!("{SOURCE}\n");
    for id in 3..1200 {
        let name = if id == 533 {
            "α".repeat(70_000)
        } else {
            format!("op{id}")
        };
        source.push_str(&name);
        source.push('\n');
        m.ops.push(OpInfo {
            opid: name,
            ..Default::default()
        });
    }
    let id = db.import_json(source.as_bytes(), serde_json::to_vec(&m)?.as_slice())?;
    let ir = db.snapshot(id)?;
    assert_eq!(ir.summary().lines, 1200);
    for i in [1199, 256, 255, 532, 534, 533, 3, 1100, 100] {
        assert_eq!(ir.op(i)?, m.ops[i as usize]);
        assert_eq!(ir.line(i + 1)?, format!("{}\n", m.ops[i as usize].opid));
    }
    Ok(())
}

#[test]
fn read_only_listing_and_child_pages() -> Result<()> {
    use pliron_db::NodeId;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("archive.pldb");
    assert!(Database::list_snapshots(&path).is_err());
    assert!(!path.exists());
    let db = Database::open(&path)?;
    let first = db.import_model(SOURCE.as_bytes(), &model())?;
    let second = db.import_source("other".as_bytes())?;
    drop(db);
    let entries = Database::list_snapshots(&path)?;
    assert_eq!(
        entries.iter().map(|e| e.0).collect::<Vec<_>>(),
        [first, second]
    );
    let s = Snapshot::open(&path, first)?;
    let parent = NodeId::Block(0);
    let (a, next) = s.children_page(parent, None, 1)?;
    assert_eq!(a, [NodeId::Operation(1)]);
    assert!(next.is_some());
    let (b, end) = s.children_page(parent, next, 1)?;
    assert_eq!(b, [NodeId::Operation(2)]);
    assert!(end.is_none());
    assert!(s.children_page(parent, None, 0).is_err());
    Ok(())
}
