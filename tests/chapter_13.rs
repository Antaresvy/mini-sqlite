use mini_sqlite::sql::{TruthValue, cmp_int_real};
use std::cmp::Ordering;
#[test]
fn null_logic_and_exact_comparison() {
    assert_eq!(
        TruthValue::Unknown.and(TruthValue::False),
        TruthValue::False
    );
    assert_eq!(TruthValue::Unknown.or(TruthValue::True), TruthValue::True);
    assert!(!TruthValue::Unknown.is_true());
    assert_eq!(
        cmp_int_real(9007199254740993, 9007199254740992.0),
        Ordering::Greater
    );
}

#[test]
fn binding_uses_declared_rowid_before_implicit_rowid_and_requires_wildcard_source() {
    use mini_sqlite::catalog::{Catalog, ColumnMeta, TableMeta, TypeAffinity};
    use mini_sqlite::sql::{
        Statement,
        binder::{BoundExpr, bind_select},
        parse_one_statement,
    };
    use mini_sqlite::types::{PageId, RowId};
    let table = |name: &str, column: &str, page: u32| TableMeta {
        name: name.to_owned(),
        root_page: PageId::new(page).unwrap(),
        sql: String::new(),
        columns: vec![ColumnMeta {
            name: column.to_owned(),
            declared_type: String::new(),
            affinity: TypeAffinity::Blob,
            not_null: false,
            primary_key: false,
            is_rowid_alias: false,
            unique: false,
        }],
        rowid_alias_col: None,
        schema_rowid: RowId::new(i64::from(page)),
    };
    let catalog = Catalog {
        raw_entries: vec![],
        tables: vec![table("t", "x", 2), table("s", "rowid", 3)],
        indexes: vec![],
    };
    let Statement::Select(select) =
        parse_one_statement("SELECT a.rowid,a.* FROM t a JOIN s a ON 1").unwrap()
    else {
        panic!("expected SELECT");
    };
    let bound = bind_select(&catalog, &select).unwrap();
    assert!(
        matches!(&bound.projection[0].1, BoundExpr::Column(c) if c.scope_idx == 1 && c.col_idx == 0)
    );
    let Statement::Select(no_source) = parse_one_statement("SELECT *,1").unwrap() else {
        panic!("expected SELECT");
    };
    assert!(bind_select(&catalog, &no_source).is_err());
}

#[test]
fn affinity_and_binding_observe_signed_limits_and_contextual_names() {
    use mini_sqlite::{
        catalog::{Catalog, TypeAffinity},
        sql::{
            Statement,
            affinity::apply_affinity,
            binder::{BoundExpr, bind_select},
            parse_one_statement,
        },
        types::Value,
    };
    assert!(
        apply_affinity(&Value::Real(-0.0), TypeAffinity::Numeric).bit_identical(&Value::Real(-0.0))
    );
    assert_eq!(
        apply_affinity(&Value::Real(i64::MIN as f64), TypeAffinity::Integer),
        Value::Integer(i64::MIN)
    );
    let Statement::Select(q) =
        parse_one_statement("SELECT 0 AS true WHERE true LIMIT -1 OFFSET -4").unwrap()
    else {
        panic!()
    };
    let bound = bind_select(&Catalog::default(), &q).unwrap();
    assert_eq!(bound.limit, None);
    assert_eq!(bound.offset, Some(0));
    assert!(matches!(
        bound.filter,
        Some(BoundExpr::Literal(Value::Integer(0)))
    ));
}

#[test]
fn implicit_rowid_names_precede_aliases_but_declared_names_shadow_them() {
    use mini_sqlite::{
        catalog::Catalog,
        sql::{
            Statement,
            binder::{BoundExpr, bind_select},
            parse_one_statement,
        },
        storage::{FileStorage, Pager},
    };
    use std::{process::Command, sync::Arc};
    let f = tempfile::NamedTempFile::new().unwrap();
    assert!(
        Command::new("sqlite3")
            .arg(f.path())
            .arg("CREATE TABLE t(x); CREATE TABLE s(oid TEXT,_rowid_ TEXT)")
            .status()
            .unwrap()
            .success()
    );
    let p = Pager::open(Arc::new(FileStorage::open_main_db(f.path()).unwrap())).unwrap();
    let cat = Catalog::load(&p).unwrap();
    for name in ["rowid", "_rowid_", "oid"] {
        let Statement::Select(q) =
            parse_one_statement(&format!("SELECT 7 AS {name},x FROM t WHERE {name}=7")).unwrap()
        else {
            panic!()
        };
        let b = bind_select(&cat, &q).unwrap();
        assert!(
            matches!(b.filter,Some(BoundExpr::Binary{left,..}) if matches!(left.as_ref(),BoundExpr::Column(c) if c.is_rowid_alias))
        );
    }
    let Statement::Select(q) = parse_one_statement("SELECT oid,_rowid_,s.rowid FROM s").unwrap()
    else {
        panic!()
    };
    let b = bind_select(&cat, &q).unwrap();
    assert!(matches!(&b.projection[0].1,BoundExpr::Column(c) if !c.is_rowid_alias && c.col_idx==0));
    assert!(matches!(&b.projection[1].1,BoundExpr::Column(c) if !c.is_rowid_alias && c.col_idx==1));
    assert!(matches!(&b.projection[2].1,BoundExpr::Column(c) if c.is_rowid_alias));
}
