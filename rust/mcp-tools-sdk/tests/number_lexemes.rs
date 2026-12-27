use mcp_tools_sdk::data::{Input, Output, TypedValue, Value};
use mcp_tools_sdk::description::ToolDescription;

const VALUES: &[(&str, Option<i64>)] = &[
    ("0", Some(0)),
    ("-0", Some(0)),
    ("0e5", None),
    ("1E+02", None),
    ("-3.1400", None),
    ("12345678901234567890123", None),
    ("123456789012345678901234", None),
    ("1e-999999999999999999999999999999", None),
    ("9223372036854775807", Some(i64::MAX)),
    ("9223372036854775808", None),
    ("-9223372036854775808", Some(i64::MIN)),
    ("-9223372036854775809", None),
];

fn tool(schema: &str) -> ToolDescription {
    ToolDescription::from_json_str(&format!(
        r#"{{"name":"t","inputSchema":{schema},"outputSchema":{schema}}}"#
    ))
    .unwrap()
}

fn messages(fields: &str) -> (Input, Output) {
    let input = format!(r#"{{"params":{{"name":"t","arguments":{fields}}}}}"#);
    let output = format!(r#"{{"result":{{"structuredContent":{fields}}}}}"#);
    (
        Input::from_json_str(&input).unwrap(),
        Output::from_json_str(&output).unwrap(),
    )
}

#[test]
fn preserves_lexemes_in_inputs_and_outputs() {
    let schema = tool(
        r#"{"type":"object","properties":{"n":{"type":"array","items":{"type":"number"}},"box😀":{}},"required":["n","box😀"]}"#,
    );
    let numbers = VALUES.iter().map(|(s, _)| *s).collect::<Vec<_>>().join(",");
    let fields =
        format!(r#"{{"\u006e":[{numbers}],"box\uD83D\uDE00":{{"\u006b\u0030":[{numbers}]}}}}"#);
    let (input, output) = messages(&fields);
    let input = schema.validate_input(&input, Default::default()).unwrap();
    let output = schema.validate_output(&output, Default::default()).unwrap();
    for (typed, unknown) in [
        (input.get_arg("n").unwrap(), input.get_arg("box😀").unwrap()),
        (
            output.get_result("n").unwrap(),
            output.get_result("box😀").unwrap(),
        ),
    ] {
        let TypedValue::Array(items) = typed else {
            panic!("expected typed array")
        };
        let TypedValue::Unknown(Value::Map(map)) = unknown else {
            panic!("expected unknown map")
        };
        assert_eq!(map.len(), 1);
        let Some(Value::Array(raw)) = map.get("k0") else {
            panic!("expected decoded key k0")
        };
        assert_eq!(items.len(), VALUES.len());
        assert_eq!(raw.len(), VALUES.len());
        for ((item, value), &(expected, integer)) in items.iter().zip(raw).zip(VALUES) {
            let TypedValue::Number(number) = item else {
                panic!("expected typed number")
            };
            let Value::Number(untyped) = value else {
                panic!("expected unknown number")
            };
            assert_eq!(number.as_str(), expected, "typed literal changed");
            assert_eq!(untyped.as_str(), expected, "unknown literal changed");
            assert_eq!(
                number.to_i64(),
                integer,
                "typed integer conversion of {expected}"
            );
            assert_eq!(
                untyped.to_i64(),
                integer,
                "unknown integer conversion of {expected}"
            );
        }
    }
}

#[test]
fn integer_errors_keep_the_original_token() {
    let schema = tool(r#"{"type":"object","properties":{"n":{"type":"integer"}}}"#);
    let (input, output) = messages(r#"{"\u006e":1E+02}"#);
    let errors = [
        schema
            .validate_input(&input, Default::default())
            .unwrap_err(),
        schema
            .validate_output(&output, Default::default())
            .unwrap_err(),
    ];
    for error in errors {
        assert!(
            format!("{error:?}").starts_with("InvalidIntegerLiteral("),
            "expected the integer literal error variant, got {error:?}"
        );
        assert_eq!(error.to_string(), "Invalid Integer Literal: 1E+02");
    }
}

#[test]
fn constraint_errors_keep_original_numbers_in_inputs_and_outputs() {
    let schema = tool(r#"{"type":"object","properties":{"n":{"const":{"k":101}}}}"#);
    let (input, output) = messages(r#"{"\u006e":{"\u006b":1E+02}}"#);
    let errors = [
        schema
            .validate_input(&input, Default::default())
            .unwrap_err(),
        schema
            .validate_output(&output, Default::default())
            .unwrap_err(),
    ];
    for error in errors {
        let mcp_tools_sdk::err::ValidationError::ConstraintViolated(detail) = error else {
            panic!("expected const to refuse the object")
        };
        assert_eq!(detail.keyword(), "const");
        assert_eq!(detail.value(), r#"{"k":1E+02}"#);
    }
}
