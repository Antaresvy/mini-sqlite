use mini_sqlite::sql::{Token, tokenize};
#[test]
fn quote_and_token() {
    let t = tokenize("SELECT 'don''t'").unwrap();
    assert!(matches!(&t[0].token, Token::Select));
    assert!(matches!(&t[1].token,Token::String(x) if x=="don't"));
    assert!(tokenize("SELECT 'unfinished").is_err());
}

#[test]
fn lexer_distinguishes_quoted_identifiers_from_reserved_words() {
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
}

#[test]
fn true_and_false_are_contextual_identifiers() {
    let tokens = tokenize("true FALSE").unwrap();
    assert!(matches!(&tokens[0].token,Token::Ident(name) if name=="true"));
    assert!(matches!(&tokens[1].token,Token::Ident(name) if name=="FALSE"));
}
