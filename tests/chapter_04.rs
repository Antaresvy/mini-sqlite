use mini_sqlite::{
    format::{decode_record, encode_record},
    types::Value,
};
#[test]
fn record_roundtrip() {
    let v = vec![
        Value::Null,
        Value::Integer(-32769),
        Value::Text("编码".into()),
    ];
    let p = encode_record(&v).unwrap();
    assert!(
        decode_record(&p)
            .unwrap()
            .iter()
            .zip(v.iter())
            .all(|(a, b)| a.bit_identical(b))
    );
    assert!(decode_record(&p[..p.len() - 1]).is_err());
}

#[test]
fn record_keeps_real_negative_zero_sign_bit() {
    let v = Value::from_f64(-0.0);
    let encoded = encode_record(std::slice::from_ref(&v)).unwrap();
    assert!(decode_record(&encoded).unwrap()[0].bit_identical(&Value::Real(-0.0)));
}
