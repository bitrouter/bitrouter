//! Native Decisions evidence must survive raw JSON and SDK wire serialization.

use bitrouter_ai::decisions::{DecisionAnswer, DecisionRequest};

#[test]
fn decisions_answer_numbers_remain_typed_with_precise_json_input()
-> Result<(), Box<dyn std::error::Error>> {
    let raw = r#"{"type":"predicate","name":null,"probability":0.95000000000000001}"#;
    for answer in [
        serde_json::from_str::<DecisionAnswer>(raw)?,
        serde_json::from_value::<DecisionAnswer>(serde_json::from_str(raw)?)?,
    ] {
        let DecisionAnswer::Predicate { probability, .. } = answer else {
            return Err("wrong answer type".into());
        };
        assert_eq!(probability, 0.95);
    }
    Ok(())
}

#[test]
fn decisions_numeric_evidence_survives_raw_json_and_wire_serialization()
-> Result<(), Box<dyn std::error::Error>> {
    let raw = r#"{
        "model":"fixture",
        "input":[{"role":"user","content":[{"type":"input_json","data":{
            "a":18446744073709551616,
            "b":18446744073709551617,
            "above_u128":340282366920938463463374607431768211457,
            "below_i128":-170141183460469231731687303715884105729,
            "decimal":0.12345678901234567890123456789
        }}]}],
        "questions":[{"type":"predicate","instructions":[
            {"type":"input_json","data":{"threshold":1.234567890123456789e+40}}
        ]}]
    }"#;
    let direct: DecisionRequest = serde_json::from_str(raw)?;
    let forwarded = serde_json::to_string(&direct)?;
    let round_trip: DecisionRequest = serde_json::from_str(&forwarded)?;
    assert_eq!(direct, round_trip);
    let mut covered = Vec::new();
    direct.visit_text(|_, _, text| covered.push(text.to_owned()));
    let covered = covered.join("\n");
    for (field, exact) in [
        ("a", "18446744073709551616"),
        ("b", "18446744073709551617"),
        ("above_u128", "340282366920938463463374607431768211457"),
        ("below_i128", "-170141183460469231731687303715884105729"),
        ("decimal", "0.12345678901234567890123456789"),
        ("threshold", "1.234567890123456789e+40"),
    ] {
        assert!(
            forwarded.contains(&format!("\"{field}\":{exact}")),
            "changed forwarded numeric evidence"
        );
        assert!(
            covered.contains(exact),
            "changed request-check numeric evidence"
        );
    }
    Ok(())
}

#[test]
fn decisions_json_data_keeps_private_serializer_keys_as_ordinary_data()
-> Result<(), Box<dyn std::error::Error>> {
    use bitrouter_ai::decisions::json::JsonData;
    let data = JsonData::from_json(
        r#"{
        "$serde_json_lenient::private::Number":"opaque",
        "$serde_json::private::Number":"opaque",
        "nested":{"$serde_json_lenient::private::Number":"not-a-number"},
        "id":18446744073709551617
    }"#,
    )?;
    assert!(
        data.get()
            .contains("\"$serde_json_lenient::private::Number\":\"opaque\"")
    );
    assert!(
        data.get()
            .contains("\"$serde_json::private::Number\":\"opaque\"")
    );
    assert!(data.get().contains("\"id\":18446744073709551617"));
    assert_eq!(serde_json::to_string(&data)?, data.get());
    Ok(())
}
