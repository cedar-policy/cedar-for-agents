// Copyright Cedar Contributors
// SPDX-License-Identifier: Apache-2.0

use crate::data::{Input, Output, TypedValue};
use crate::description::ToolDescription;
use crate::err::ValidationError;
use std::cell::Cell;
use std::collections::HashMap;

thread_local! {
    static CONVERSIONS: Cell<usize> = const { Cell::new(0) };
    static BORROWED_ELEMENTS: Cell<usize> = const { Cell::new(0) };
}

pub(in crate::validation) fn converted() {
    CONVERSIONS.with(|n| n.set(n.get() + 1));
}

pub(super) fn visited_element() {
    BORROWED_ELEMENTS.with(|n| n.set(n.get() + 1));
}

fn take_counts() -> (usize, usize) {
    (
        CONVERSIONS.with(Cell::take),
        BORROWED_ELEMENTS.with(Cell::take),
    )
}

fn check_both(
    defs: &str,
    schema: &str,
    argument: &str,
    expected_counts: (usize, usize),
    check: impl Fn(Result<&TypedValue, &ValidationError>),
) {
    let parameters = format!(r#"{{"type":"object","properties":{{"p":{schema}}}}}"#);
    let tool = ToolDescription::from_json_str(&format!(
        r#"{{"name":"t","$defs":{defs},"inputSchema":{parameters},"outputSchema":{parameters}}}"#
    ))
    .unwrap();
    let input = Input::from_json_str(&format!(
        r#"{{"params":{{"name":"t","arguments":{{"p":{argument}}}}}}}"#
    ))
    .unwrap();
    let output = Output::from_json_str(&format!(
        r#"{{"result":{{"structuredContent":{{"p":{argument}}}}}}}"#
    ))
    .unwrap();

    take_counts();
    let from_input = tool.validate_input(&input, HashMap::new());
    check(from_input.as_ref().map(|v| v.get_arg("p").unwrap()));
    assert_eq!(
        take_counts(),
        expected_counts,
        "input conversion and element counts"
    );

    let from_output = tool.validate_output(&output, HashMap::new());
    check(from_output.as_ref().map(|v| v.get_result("p").unwrap()));
    assert_eq!(
        take_counts(),
        expected_counts,
        "output conversion and element counts"
    );
}

#[test]
fn public_array_uses_borrowed_elements_and_preserves_union_choices() {
    let schema = r#"{"type":"array","items":{"anyOf":[{"type":"integer"},{"type":"number"}]}}"#;
    check_both("{}", schema, "[1,1E+02,-0]", (0, 3), |result| {
        let Ok(TypedValue::Array(items)) = result else {
            panic!("expected a typed array")
        };
        let [a, b, c] = items.as_slice() else {
            panic!("expected three items")
        };
        assert!(
            matches!(a, TypedValue::Union { index: 0, value } if matches!(value.as_ref(), TypedValue::Integer(1)))
        );
        assert!(
            matches!(b, TypedValue::Union { index: 1, value } if matches!(value.as_ref(), TypedValue::Number(n) if n.as_str() == "1E+02"))
        );
        assert!(
            matches!(c, TypedValue::Union { index: 0, value } if matches!(value.as_ref(), TypedValue::Integer(0)))
        );
    });
}

#[test]
fn unsupported_union_uses_ordinary_validation_before_any_borrowed_element() {
    let schema = r#"{"type":"array","items":{"anyOf":[{"type":"integer"},{"type":"boolean"},{"type":"null"}]}}"#;
    check_both("{}", schema, r#"[1,"bad"]"#, (1, 0), |result| {
        assert!(matches!(
            result,
            Err(ValidationError::InvalidValueForUnionType)
        ));
    });
}

#[test]
fn checked_constraints_and_prefixes_reach_ordinary_validation() {
    let cases = [
        (
            r#"{"type":"array","items":{"type":"integer","minimum":2}}"#,
            "[2,1]",
            "1",
        ),
        (
            r#"{"type":"array","prefixItems":[{"type":"integer","minimum":2}],"items":{"type":"integer"}}"#,
            "[1,3]",
            "1",
        ),
    ];
    for (schema, argument, expected_value) in cases {
        check_both("{}", schema, argument, (1, 0), |result| {
            assert!(
                matches!(result, Err(ValidationError::ConstraintViolated(reason))
                if reason.keyword() == "minimum" && reason.value() == expected_value)
            );
        });
    }
}

fn check_indices(result: Result<&TypedValue, &ValidationError>, want: &[usize]) {
    let Ok(TypedValue::Array(items)) = result else {
        panic!("expected a typed array, got {result:?}")
    };
    let got: Vec<usize> = items
        .iter()
        .map(|item| match item {
            TypedValue::Union { index, .. } => *index,
            other => panic!("expected a union, got {other:?}"),
        })
        .collect();
    assert_eq!(got, want);
}

#[test]
fn object_null_borrowed_with_indices() {
    check_both(
        "{}",
        r#"{"type":"array","items":{"anyOf":[{"type":"object","properties":{"k0":{"type":"integer"}}},{"type":"null"}]}}"#,
        r#"[{"k0":1},null,{"k0":2}]"#,
        (0, 3),
        |r| check_indices(r, &[0, 1, 0]),
    );
}

#[test]
fn ref_object_null_borrowed_with_indices() {
    check_both(
        r#"{"O":{"type":"object","properties":{"k0":{"type":"integer"}},"required":["k0"]}}"#,
        r##"{"type":"array","items":{"anyOf":[{"$ref":"#/$defs/O"},{"type":"null"}]}}"##,
        r#"[null,{"k0":1},null]"#,
        (0, 3),
        |r| {
            check_indices(r, &[1, 0, 1]);
            let Ok(TypedValue::Array(items)) = r else {
                unreachable!()
            };
            assert!(matches!(&items[1], TypedValue::Union { value, .. }
                if matches!(value.as_ref(), TypedValue::Ref { name, .. } if name.as_str() == "O")));
        },
    );
}

#[test]
fn ref_object_null_error_keeps_result() {
    check_both(
        r#"{"O":{"type":"object","properties":{"k0":{"type":"integer"}},"required":["k0"]}}"#,
        r##"{"type":"array","items":{"anyOf":[{"$ref":"#/$defs/O"},{"type":"null"}]}}"##,
        r#"[null,{"k1":1}]"#,
        (0, 2),
        |r| assert!(r.is_err(), "{r:?}"),
    );
}

#[test]
fn grammar_edges_take_ordinary_path() {
    // $ref to a union, two object arms, a same-kind union with a $ref arm, a parameter $ref to an array.
    let defs = r#"{"U":{"anyOf":[{"type":"integer"},{"type":"null"}]},"I":{"type":"integer"},"A":{"type":"array","items":{"type":"integer"}}}"#;
    for (schema, arg) in [
        (
            r##"{"type":"array","items":{"$ref":"#/$defs/U"}}"##,
            "[1,null]",
        ),
        (
            r#"{"type":"array","items":{"anyOf":[{"type":"object","properties":{"a":{"type":"integer"}}},{"type":"object","properties":{"b":{"type":"integer"}}}]}}"#,
            r#"[{"a":1}]"#,
        ),
        (
            r##"{"type":"array","items":{"anyOf":[{"$ref":"#/$defs/I"},{"type":"number"}]}}"##,
            "[1,2.5]",
        ),
        (r##"{"$ref":"#/$defs/A"}"##, "[1,2]"),
    ] {
        check_both(defs, schema, arg, (1, 0), |r| {
            assert!(r.is_ok(), "{schema}: {r:?}")
        });
    }
    // Same-kind plain scalars and a [string, $ref O] disjoint pair are borrowed.
    let defs = r#"{"O":{"type":"object","properties":{"k0":{"type":"integer"}}}}"#;
    check_both(
        "{}",
        r#"{"type":"array","items":{"anyOf":[{"type":"integer"},{"type":"number"}]}}"#,
        "[1,2.5]",
        (0, 2),
        |r| check_indices(r, &[0, 1]),
    );
    check_both(
        defs,
        r##"{"type":"array","items":{"anyOf":[{"type":"string"},{"$ref":"#/$defs/O"}]}}"##,
        r#"[{"k0":1},"s"]"#,
        (0, 2),
        |r| check_indices(r, &[1, 0]),
    );
}

#[test]
fn closed_object_names_the_smallest_undeclared_member() {
    // The borrowed path names the undeclared member with the smallest name, as the general path
    // does, not the first one in the value.
    check_both(
        "{}",
        r#"{"type":"array","items":{"type":"object","properties":{"k":{"type":"integer"}},"additionalProperties":false}}"#,
        r#"[{"z":1,"a":2}]"#,
        (0, 1),
        |result| {
            let Err(err) = result else {
                panic!("expected an error, got {result:?}")
            };
            assert!(
                matches!(err, ValidationError::UnexpectedProperty(_)),
                "{err:?}"
            );
            assert_eq!(err.to_string(), "Unexpected property on object: a");
        },
    );
}

#[test]
fn additional_properties_schema_selects_the_ordinary_path() {
    for (keyword, counts) in [
        ("false", (0, 1)),
        ("true", (0, 1)),
        ("null", (0, 1)),
        (r#"{"type":"integer"}"#, (1, 0)),
    ] {
        let schema = format!(
            r#"{{"type":"array","items":{{"type":"object","properties":{{"k0":{{"type":"integer"}}}},"additionalProperties":{keyword}}}}}"#
        );
        check_both("{}", &schema, r#"[{"k0":1}]"#, counts, |result| {
            assert!(result.is_ok(), "{result:?}");
        });
    }
}
