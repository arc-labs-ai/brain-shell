use super::*;

#[test]
fn yaml_preserves_signed_128_bit_numbers_in_nested_values() {
    let id = i128::MIN;
    let value = serde_json::from_str(&format!("[{{\"balance\": {id}}}]")).unwrap();
    let mut bytes = Vec::new();
    dispatch(&Spy::new(value), &ctx(OutputFormat::Yaml, true), &mut bytes).unwrap();
    assert_eq!(bytes, format!("- balance: {id}\n").as_bytes());
}

#[test]
fn yaml_keeps_distinct_decimal_values_that_round_to_the_same_float() {
    let decimals = "[0.123456789012345678901,0.123456789012345678902]";
    let value = serde_json::from_str(decimals).unwrap();
    let mut bytes = Vec::new();
    dispatch(&Spy::new(value), &ctx(OutputFormat::Yaml, true), &mut bytes).unwrap();
    let yaml = String::from_utf8(bytes).unwrap();
    assert_eq!(yaml, format!("{decimals}\n"));
}
