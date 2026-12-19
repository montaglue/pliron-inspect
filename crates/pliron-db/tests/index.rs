use anyhow::Result;
use pliron_db::{
    Database, EdgeKind, NodeId as Id, NodeKind, Snapshot, SourceSpan,
    model::{Model, OpInfo, Pos, Span, SpanKind, ValueDef, ValueInfo},
};
use serde_json::json;

fn op() -> Model {
    Model {
        ops: vec![OpInfo {
            opid: "llvm.add".into(),
            operands: vec![0, 0],
            results: vec![1],
            ..Default::default()
        }],
        values: vec![
            ValueInfo {
                def: ValueDef::Detached { unresolved: true },
                ty: "i32".into(),
                given_name: Some("x".into()),
            },
            ValueInfo {
                def: ValueDef::Result { op: 0, index: 0 },
                ty: "i32".into(),
                given_name: Some("π".into()),
            },
        ],
        ..Default::default()
    }
}

#[test]
fn engine_spans_cover_multibyte_tokens_and_preserve_operand_slots() -> Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let source = "π = llvm.add x, x : i32";
    let p = |column| Pos { line: 1, column };
    let span = |a, b, kind| Span {
        start: p(a),
        end: p(b),
        kind,
    };
    let spans = [
        span(14, 15, SpanKind::OperandUse { value: 0 }),
        span(17, 18, SpanKind::OperandUse { value: 0 }),
        span(1, 2, SpanKind::ResultDef { value: 1 }),
        span(
            21,
            24,
            SpanKind::Type {
                name_end: p(24),
                text: "i32".into(),
            },
        ),
        span(
            1,
            24,
            SpanKind::Op {
                op: 0,
                name_start: p(5),
                name_end: p(13),
            },
        ),
    ];
    let db = Database::open(file.path())?;
    let id = db.import_with_spans(source.as_bytes(), &op(), &spans)?;
    let ir = db.snapshot(id)?;
    let root = Id::Operation(0);
    assert_eq!(ir.operation_text(0)?.as_deref(), Some(source));
    assert_eq!(ir.text(ir.node(root)?.name_span.unwrap())?, "llvm.add");
    assert_eq!(ir.node_text(Id::Value(1))?.as_deref(), Some("π"));
    assert_eq!(ir.node(Id::Value(1))?.parent, Some(root));
    assert_eq!(
        ir.operations_named("llvm.add")?
            .collect::<Result<Vec<_>>>()?,
        [0]
    );
    assert_eq!(
        ir.edges(root, EdgeKind::Operand)?
            .collect::<Result<Vec<_>>>()?,
        [Id::Value(0); 2]
    );
    assert_eq!(ir.edge(root, EdgeKind::Operand, 1)?, Id::Value(0));
    assert!(ir.edge(root, EdgeKind::Operand, 2).is_err());
    assert_eq!(
        ir.children(root)?.collect::<Result<Vec<_>>>()?,
        [Id::Value(1), Id::Syntax(0), Id::Syntax(1), Id::Syntax(2)]
    );
    assert_eq!(ir.node(Id::Syntax(0))?.kind, NodeKind::Operand);
    assert_eq!(ir.edge(Id::Syntax(0), EdgeKind::RefersTo, 0)?, Id::Value(0));
    assert_eq!(ir.nodes_at_offset(14)?, [Id::Syntax(0), root]);
    assert_eq!(ir.nodes_at_offset(15)?, [root]);
    assert!(ir.nodes_at_offset(source.len() as u64)?.is_empty());
    assert!(ir.text(SourceSpan { start: 1, end: 2 }).is_err());
    assert!(ir.text(SourceSpan { start: 0, end: 99 }).is_err());
    Ok(())
}

#[test]
fn utf16_ranges_across_pages_and_deferred_indexing() -> Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let src = format!("🦀llvm.add\r\n{}end!", "line\n".repeat(600));
    let db = Database::open(file.path())?;
    let id = db.import_source(src.as_bytes())?;
    let prior = db.snapshot(id)?;
    assert_eq!(prior.summary().root_node(), None);
    let range = |start| {
        json!({"opRanges":[{"start":{"line":0,"character":start},"end":{"line":601,"character":3}}],"model":op()}).to_string()
    };
    assert!(db.index_json(id, range(1).as_bytes()).is_err());
    assert_eq!(db.snapshot(id)?.summary().root_node(), None);
    db.index_json(id, range(2).as_bytes())?;
    assert!(db.index_json(id, range(2).as_bytes()).is_err());
    assert_eq!(prior.summary().root_node(), None);
    drop(prior);
    drop(db);
    let ir = Snapshot::open(file.path(), id)?;
    assert_eq!(ir.summary().root_node(), Some(Id::Operation(0)));
    assert_eq!(ir.operation_text(0)?.unwrap(), src[4..src.len() - 1]);
    assert_eq!(ir.nodes_at_offset(2000)?, [Id::Operation(0)]);
    assert_eq!(
        ir.text(SourceSpan {
            start: 0,
            end: ir.summary().bytes
        })?,
        src
    );
    Ok(())
}

#[test]
fn engine_result_indexes_region_braces_and_nested_attributes() -> Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let db = Database::open(file.path())?;
    let source = "abc {attr}\n";
    let event =
        |a, b, kind| json!({"start":{"line":1,"column":a},"end":{"line":1,"column":b},"kind":kind});
    let input = json!({"spans":[
        event(6,10,json!({"kind":"attr","name_end":{"line":1,"column":10}})),
        event(5,10,json!({"kind":"region","closed":true})),
        event(1,11,json!({"kind":"op","op":0,"name_start":{"line":1,"column":1},"name_end":{"line":1,"column":4}}))
    ],"model":Model{ops:vec![OpInfo{opid:"abc".into(),..Default::default()}],..Default::default()}});
    let ir = db.snapshot(db.import_json(source.as_bytes(), input.to_string().as_bytes())?)?;
    assert_eq!(
        ir.nodes_at_offset(6)?,
        [Id::Syntax(1), Id::Syntax(0), Id::Operation(0)]
    );
    assert_eq!(ir.node_text(Id::Syntax(0))?.unwrap(), "{attr}");
    let attr = ir.node(Id::Syntax(1))?;
    assert_eq!(attr.parent, Some(Id::Syntax(0)));
    assert_eq!(attr.kind, NodeKind::Attribute);
    assert_eq!(ir.text(attr.name_span.unwrap())?, "attr");
    assert_eq!(ir.nodes_at_offset(9)?, [Id::Syntax(0), Id::Operation(0)]);
    Ok(())
}

#[test]
fn annotations_are_transactional_and_snapshot_local() -> Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let db = Database::open(file.path())?;
    let id = db.import_model(&b"x"[..], &op())?;
    let second = db.import_model(&b"x"[..], &op())?;
    let before = db.snapshot(id)?;
    let key = "analysis.info";
    let root = Id::Operation(0);
    let data = json!({"depth":2,"tags":["hot","φ"]});
    db.annotate(id, |a| {
        a.set(root, key, data.clone())?;
        a.link(root, "alias", Id::Value(1))
    })?;
    assert!(before.property(root, key)?.is_none());
    assert!(before.operation_span(0)?.is_none());
    assert!(db.snapshot(second)?.property(root, key)?.is_none());
    assert!(
        db.annotate(id, |a| {
            a.remove(root, key)?;
            a.link(root, "alias", Id::Block(42))
        })
        .is_err()
    );
    let updated = db.snapshot(id)?;
    assert_eq!(updated.property(root, key)?, Some(data));
    assert_eq!(
        updated.links(root, "alias")?.collect::<Result<Vec<_>>>()?,
        [Id::Value(1)]
    );
    assert_eq!(
        updated
            .nodes_with_property(key)?
            .collect::<Result<Vec<_>>>()?,
        [root]
    );
    db.annotate(id, |a| {
        a.remove(root, key)?;
        a.unlink(root, "alias", Id::Value(1))
    })?;
    let after = db.snapshot(id)?;
    assert_eq!(after.nodes_with_property(key)?.count(), 0);
    assert_eq!(after.links(root, "alias")?.count(), 0);
    assert_eq!(after.op(0)?, op().ops[0]);
    Ok(())
}

#[test]
fn reject_invalid_spans_without_publishing_indexes() -> Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let db = Database::open(file.path())?;
    for (index, start, end) in [(3, 1, 2), (0, 2, 1), (0, 1, 5), (0, 0, 1)] {
        let input = json!({"model":op(),"spans":[{"start":{"line":1,"column":start},
            "end":{"line":1,"column":end},"kind":{"kind":"operand_use","value":index}}]});
        assert!(
            db.import_json(&b"x"[..], input.to_string().as_bytes())
                .is_err()
        );
    }
    assert_eq!(db.snapshots()?.count(), 0);
    Ok(())
}

#[test]
fn protocol_envelope_and_annotations_survive_compaction() -> Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let source = "🦀 x\r\n";
    let packet = json!({"id":1,"kind":"analyze","result":{
        "model":op(),
        "spans":[{"start":{"line":1,"column":3},"end":{"line":2,"column":1},
                  "kind":{"kind":"operand_use","value":0}}]
    }});
    let mut db = Database::open(file.path())?;
    let wire = format!("{}{packet}\n", pliron_db::model::LINE_MARKER);
    let id = db.import_json(source.as_bytes(), wire.as_bytes())?;
    let token = Id::Syntax(0);
    db.annotate(id, |a| {
        a.set(token, "test.value", json!({"v":1}))?;
        a.set(token, "test.checked", json!(true))?;
        a.set(Id::Operation(0), "test.other", json!(false))?;
        a.link(token, "test.definition", Id::Value(0))
    })?;
    db.compact()?;
    drop(db);
    let ir = Snapshot::open(file.path(), id)?;
    let mut output = Vec::new();
    ir.write_text(
        SourceSpan {
            start: 0,
            end: ir.summary().bytes,
        },
        &mut output,
    )?;
    assert_eq!(output, source.as_bytes());
    assert_eq!(ir.node_text(token)?.unwrap(), "x\r\n");
    assert_eq!(
        ir.properties(token)?.collect::<Result<Vec<_>>>()?,
        [
            ("test.checked".into(), json!(true)),
            ("test.value".into(), json!({"v":1}))
        ]
    );
    assert_eq!(
        ir.links(token, "test.definition")?
            .collect::<Result<Vec<_>>>()?,
        [Id::Value(0)]
    );
    Ok(())
}

#[test]
fn interval_index_finds_every_containing_node_across_length_classes() -> Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    let db = Database::open(file.path())?;
    let source = "t".repeat(66000);
    let lengths = [1u32, 16, 17, 255, 256, 257, 4096, 4097, 65536, 65537];
    let spans = lengths.map(|len| Span {
        start: Pos { line: 1, column: 2 },
        end: Pos {
            line: 1,
            column: 2 + len,
        },
        kind: SpanKind::Keyword,
    });
    let ir = db.snapshot(db.import_with_spans(source.as_bytes(), &op(), &spans)?)?;
    for offset in lengths.into_iter().flat_map(|len| [len, len + 1]) {
        let actual = ir
            .nodes_at_offset(u64::from(offset))?
            .into_iter()
            .map(|id| ir.node_span(id).map(|s| s.unwrap().end - 1))
            .collect::<Result<Vec<_>>>()?;
        let expected = lengths
            .into_iter()
            .filter(|len| *len >= offset)
            .map(u64::from)
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }
    Ok(())
}
