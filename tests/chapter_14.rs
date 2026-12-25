use mini_sqlite::{
    types::Value,
    vdbe::{Opcode, register_vm::run_register_program},
};
#[test]
fn execute_bytecode() {
    let code = [
        Opcode::LoadConst {
            dest_reg: 0,
            value: Value::Integer(42),
        },
        Opcode::Copy {
            src_reg: 0,
            dest_reg: 1,
        },
        Opcode::ResultRow {
            start_reg: 1,
            count: 1,
        },
        Opcode::Halt,
    ];
    let (rows, trace) = run_register_program(&code, 2).unwrap();
    assert_eq!(rows, vec![vec![Value::Integer(42)]]);
    assert_eq!(trace, vec![0, 1, 2, 3]);
}

#[test]
fn arithmetic_extremes_match_sqlite() {
    use mini_sqlite::sql::{ast::BinaryOp, binder::BoundExpr};
    use mini_sqlite::vdbe::expr_eval::eval_expr;
    let eval = |op, left, right| {
        eval_expr(
            &BoundExpr::Binary {
                left: Box::new(BoundExpr::Literal(left)),
                op,
                right: Box::new(BoundExpr::Literal(right)),
            },
            &vec![],
        )
        .unwrap()
    };
    let n = Value::Integer(i64::MIN);
    let m = Value::Integer(-1);
    assert!(
        matches!(eval(BinaryOp::Div,n.clone(),m.clone()),Value::Real(x) if x==9223372036854775808.0)
    );
    assert_eq!(eval(BinaryOp::Mod, n, m), Value::Integer(0));
    assert!(
        matches!(eval(BinaryOp::Mod,Value::Real(5.5),Value::Integer(2)),Value::Real(x) if x==1.0)
    );
}

#[test]
fn wildcard_is_still_a_wildcard_when_data_starts_with_percent() {
    use mini_sqlite::sql::{ast::BinaryOp, binder::BoundExpr};
    use mini_sqlite::vdbe::expr_eval::eval_expr;
    let expression = BoundExpr::Binary {
        left: Box::new(BoundExpr::Literal(Value::Text("%abc".into()))),
        op: BinaryOp::Like,
        right: Box::new(BoundExpr::Literal(Value::Text("%".into()))),
    };
    assert_eq!(eval_expr(&expression, &vec![]).unwrap(), Value::Integer(1));
}

#[test]
fn numeric_literal_evaluation_preserves_real_sign_bit() {
    use mini_sqlite::{sql::binder::BoundExpr, vdbe::expr_eval::eval_expr};
    let v = eval_expr(&BoundExpr::Literal(Value::from_f64(-0.0)), &vec![]).unwrap();
    assert!(v.bit_identical(&Value::Real(-0.0)));
}
