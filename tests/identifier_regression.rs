//! Reserved/quoted identifiers are schema data, never accidental SQL keywords.
use mini_sqlite::{
    catalog::Catalog,
    database::Database,
    sql::lexer::{Token, tokenize},
};
use std::{path::Path, process::Command};

fn sqlite(path: &Path, sql: &str) -> String {
    let o = Command::new("sqlite3")
        .args(["-batch", "-bail"])
        .arg(path)
        .arg(sql)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap().trim_end().to_string()
}

#[test]
fn keywords_cannot_be_emitted_as_unquoted_schema_identifiers() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("t.db");
    let db = Database::open(&p).unwrap();
    db.execute("CREATE TABLE existing(v INTEGER); INSERT INTO existing VALUES(42)")
        .unwrap();
    let words = [
        "default",
        "between",
        "select",
        "case",
        "check",
        "constraint",
        "references",
        "returning",
        "where",
        "union",
        "autoincrement",
        "with",
        "distinct",
        "current_date",
        "foreign",
        "group",
        "true",
        "false",
    ];
    // Some of SQLite's 147 keywords are contextually accepted by the official
    // grammar. This intentionally smaller grammar requires quoting all of them.
    for word in words {
        for ddl in [
            format!("CREATE TABLE {word}(x TEXT)"),
            format!("CREATE TABLE x({word} TEXT)"),
            format!("CREATE INDEX {word} ON existing(v)"),
        ] {
            assert!(db.execute(&ddl).is_err(), "{ddl}");
        }
    }
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    assert_eq!(
        sqlite(
            &p,
            "PRAGMA integrity_check;SELECT v FROM existing;SELECT count(*) FROM sqlite_schema"
        ),
        "ok\n42\n1"
    );
}

#[test]
fn lexer_preserves_quoteness_and_decodes_escaped_delimiters() {
    let tokens =
        tokenize(r#""default" "a""b" [group] `esc``ape` DEFAULT between plain SELECT"#).unwrap();
    assert!(matches!(&tokens[0].token,Token::QuotedIdent(s) if s=="default"));
    assert!(matches!(&tokens[1].token,Token::QuotedIdent(s) if s=="a\"b"));
    assert!(matches!(&tokens[2].token,Token::QuotedIdent(s) if s=="group"));
    assert!(matches!(&tokens[3].token,Token::QuotedIdent(s) if s=="esc`ape"));
    assert!(matches!(&tokens[4].token,Token::ReservedKeyword(s) if s=="DEFAULT"));
    assert!(matches!(&tokens[5].token,Token::ReservedKeyword(s) if s=="BETWEEN"));
    assert!(matches!(&tokens[6].token,Token::Ident(s) if s=="plain"));
    assert!(matches!(tokens[7].token, Token::Select));
    for bad in [
        "\"unterminated",
        "`unterminated",
        "[unterminated",
        "[a]]b]",
        "\"a\0b\"",
    ] {
        assert!(tokenize(bad).is_err(), "{bad:?}");
    }
}

const DDL: &str = r#"
    CREATE TABLE "select"("default" INTEGER PRIMARY KEY, "a""b" TEXT, `esc``ape` TEXT, [group] INTEGER, "constraint" TEXT, "日本語" TEXT);
    CREATE INDEX "between" ON "select"("a""b");
    CREATE INDEX "UNIQUE" ON "select"([group]);
"#;

#[test]
fn quoted_keywords_and_escaped_names_roundtrip_through_sqlite_schema() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("t.db");
    let db = Database::open(&p).unwrap();
    db.execute(DDL).unwrap();
    db.execute(
        r#"INSERT INTO "select"("default","a""b",`esc``ape`,[group],"constraint","日本語")
        VALUES(1,'same','one',9,'alpha','あ'),(2,'same','two',9,'beta','い')"#,
    )
    .unwrap();
    let select = r#"SELECT "select"."default","a""b",`esc``ape`,[group],"constraint","日本語" FROM "select" ORDER BY "default""#;
    assert_eq!(
        db.execute(select).unwrap().to_sqlite_list(),
        "1|same|one|9|alpha|あ\n2|same|two|9|beta|い"
    );
    assert_eq!(
        db.execute(r#"SELECT "q".* FROM "select" AS "q" ORDER BY "q"."default""#)
            .unwrap()
            .rows
            .len(),
        2
    );
    assert_eq!(
        db.execute(r#"SELECT "default" AS "group" FROM "select" ORDER BY "group""#)
            .unwrap()
            .to_sqlite_list(),
        "1\n2"
    );
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    assert_eq!(
        sqlite(&p, &format!("PRAGMA integrity_check;{select}")),
        "ok\n1|same|one|9|alpha|あ\n2|same|two|9|beta|い"
    );
    let db = Database::open(&p).unwrap();
    db.execute(r#"UPDATE "select" SET "a""b"='changed' WHERE "default"=1; DELETE FROM "select" WHERE "default"=2"#).unwrap();
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    assert_eq!(
        sqlite(&p, &format!("PRAGMA integrity_check;{select}")),
        "ok\n1|changed|one|9|alpha|あ"
    );
}

#[test]
fn external_quoted_schema_and_keyword_fallback_are_handled_fail_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("quoted.db");
    sqlite(&p, DDL);
    let db = Database::open(&p).unwrap();
    db.execute(r#"INSERT INTO "select"("default","a""b") VALUES(1,'x')"#)
        .unwrap();
    db.prepare_for_sqlite3().unwrap();
    drop(db);
    assert_eq!(
        sqlite(&p, r#"PRAGMA integrity_check;SELECT "a""b" FROM "select""#),
        "ok\nx"
    );

    let p = tmp.path().join("fallback.db");
    // SQLite accepts some unquoted keywords as identifiers contextually.
    sqlite(
        &p,
        "CREATE TABLE with(end INTEGER);INSERT INTO with VALUES(5)",
    );
    let before = std::fs::read(&p).unwrap();
    if let Ok(db) = Database::open(&p) {
        assert!(db.execute("INSERT INTO \"with\" VALUES(9)").is_err());
        let snap = db.begin_read_snapshot().unwrap();
        assert!(Catalog::load(&snap).is_err());
    }
    assert_eq!(before, std::fs::read(&p).unwrap());
    assert_eq!(
        sqlite(&p, "PRAGMA integrity_check;SELECT end FROM with"),
        "ok\n5"
    );
}
