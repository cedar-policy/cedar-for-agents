/*
 * Copyright Cedar Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *      https://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! Results of validation that depend on how one call remembers its work: results reused across
//! parameters and calls, union choices, the order in which undeclared members and arguments are
//! checked, and `$ref` cycles that consume no part of the value. Every fixture uses types only.

use mcp_tools_sdk::data::{Input, Output, TypedValue, Value};
use mcp_tools_sdk::description::{
    Parameters, Property, PropertyType, PropertyTypeDef, ToolDescription,
};
use mcp_tools_sdk::err::ValidationError;
use smol_str::SmolStr;
use std::collections::HashMap;
use std::fmt::Write;

// ------------------------------------------------------------------------------------------------
// Helpers
// ------------------------------------------------------------------------------------------------

fn tool(text: &str) -> ToolDescription {
    ToolDescription::from_json_str(text).unwrap()
}

fn input(args: &str) -> Input {
    Input::from_json_str(&format!(
        r#"{{"params": {{"name": "t", "arguments": {args}}}}}"#
    ))
    .unwrap()
}

fn output(results: &str) -> Output {
    Output::from_json_str(&format!(
        r#"{{"result": {{"structuredContent": {results}}}}}"#
    ))
    .unwrap()
}

/// A tool with one input and one output parameter `p` of schema `p`, and tool `$defs` `defs`.
fn p_tool(defs: &str, p: &str) -> ToolDescription {
    let params = format!(r#"{{"type": "object", "properties": {{"p": {p}}}}}"#);
    tool(&format!(
        r#"{{"name": "t", "$defs": {defs}, "inputSchema": {params}, "outputSchema": {params}}}"#
    ))
}

#[test]
fn parameter_definitions_override_tool_definitions_which_override_caller_definitions() {
    let defs = |ty: Option<PropertyType>| -> HashMap<SmolStr, PropertyTypeDef> {
        ty.into_iter()
            .map(|ty| ("N".into(), PropertyTypeDef::new("N".into(), ty, None)))
            .collect()
    };
    for caller in [false, true] {
        for tool_scope in [false, true] {
            for parameter in [false, true] {
                let params = Parameters::new(
                    vec![Property::new(
                        "p".into(),
                        true,
                        PropertyType::Ref { name: "N".into() },
                        None,
                    )],
                    defs(parameter.then_some(PropertyType::String)),
                );
                let tool = ToolDescription::new(
                    "t".into(),
                    params.clone(),
                    params,
                    defs(tool_scope.then_some(PropertyType::Integer)),
                    None,
                );
                let caller_defs = defs(caller.then_some(PropertyType::Bool));
                for (json, should_accept) in [
                    (r#"{"p":"x"}"#, parameter),
                    (r#"{"p":1}"#, tool_scope && !parameter),
                    (r#"{"p":true}"#, caller && !tool_scope && !parameter),
                ] {
                    assert_eq!(
                        tool.validate_input(&input(json), caller_defs.clone())
                            .is_ok(),
                        should_accept
                    );
                    assert_eq!(
                        tool.validate_output(&output(json), caller_defs.clone())
                            .is_ok(),
                        should_accept
                    );
                }
            }
        }
    }
}

/// The error's variant name and its `Display` text.
fn error_text(err: &ValidationError) -> String {
    let debug = format!("{err:?}");
    let variant = debug.split(['(', ' ', '{']).next().unwrap_or_default();
    format!("Err {variant} :: {err}")
}

/// A canonical rendering of a typed value: every map sorted by key, recursively.
fn typed_text(out: &mut String, val: &TypedValue) {
    match val {
        TypedValue::Object {
            properties,
            additional_properties,
            ..
        } => {
            out.push_str("Object {");
            map_text(out, properties.iter().map(|(k, v)| (k.as_str(), v)));
            out.push_str(" | ");
            map_text(
                out,
                additional_properties.iter().map(|(k, v)| (k.as_str(), v)),
            );
            out.push('}');
        }
        TypedValue::Array(items) | TypedValue::Tuple(items) => {
            out.push_str(if matches!(val, TypedValue::Array(_)) {
                "Array["
            } else {
                "Tuple["
            });
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                typed_text(out, item);
            }
            out.push(']');
        }
        TypedValue::Union { index, value } => {
            write!(out, "Union({index}, ").unwrap();
            typed_text(out, value);
            out.push(')');
        }
        TypedValue::Ref { name, val } => {
            write!(out, "Ref({name:?}, ").unwrap();
            typed_text(out, val);
            out.push(')');
        }
        TypedValue::Unknown(raw) => {
            out.push_str("Unknown(");
            raw_text(out, raw);
            out.push(')');
        }
        other => write!(out, "{other:?}").unwrap(),
    }
}

fn map_text<'a>(out: &mut String, entries: impl Iterator<Item = (&'a str, &'a TypedValue)>) {
    let mut entries: Vec<_> = entries.collect();
    entries.sort_by(|left, right| left.0.cmp(right.0));
    for (i, (name, val)) in entries.into_iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        write!(out, "{name:?}: ").unwrap();
        typed_text(out, val);
    }
}

fn raw_text(out: &mut String, val: &Value) {
    match val {
        Value::Map(members) => {
            let mut members: Vec<_> = members.iter().collect();
            members.sort_by(|left, right| left.0.cmp(right.0));
            out.push('{');
            for (i, (name, member)) in members.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write!(out, "{name:?}: ").unwrap();
                raw_text(out, member);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                raw_text(out, item);
            }
            out.push(']');
        }
        other => write!(out, "{other:?}").unwrap(),
    }
}

/// The canonical text of validating `args` as the tool's input.
fn input_text(tool: &ToolDescription, args: &str) -> String {
    match tool.validate_input(&input(args), HashMap::new()) {
        Ok(typed) => {
            let mut out = String::from("Ok {");
            map_text(&mut out, typed.get_args());
            out.push('}');
            out
        }
        Err(err) => error_text(&err),
    }
}

/// The canonical text of validating `results` as the tool's output.
fn output_text(tool: &ToolDescription, results: &str) -> String {
    match tool.validate_output(&output(results), HashMap::new()) {
        Ok(typed) => {
            let mut out = String::from("Ok {");
            map_text(&mut out, typed.get_results());
            out.push('}');
            out
        }
        Err(err) => error_text(&err),
    }
}

/// The same text for input and output validation of `args`, which must agree.
fn both_text(tool: &ToolDescription, args: &str) -> String {
    let as_input = input_text(tool, args);
    assert_eq!(as_input, output_text(tool, args), "{args}");
    as_input
}

fn recursive_text(name: &str) -> String {
    format!(
        "Err RecursiveReference :: Type definition `{name}` refers to itself without consuming any part of the value"
    )
}

// ------------------------------------------------------------------------------------------------
// Results reused across parameters and calls
// ------------------------------------------------------------------------------------------------

/// A tool whose parameters `p` and `q` are both `{"$ref": "#/$defs/T"}`.
fn two_refs(t: &str) -> ToolDescription {
    let params = r##"{"type": "object", "properties": {"p": {"$ref": "#/$defs/T"}, "q": {"$ref": "#/$defs/T"}}}"##;
    tool(&format!(
        r#"{{"name": "t", "$defs": {{"T": {t}}}, "inputSchema": {params}, "outputSchema": {params}}}"#
    ))
}

/// A tool whose parameters `p` and `q` are both `{"anyOf": [{"$ref": "#/$defs/T"}, {"type": "array",
/// "items": {"type": "string"}}]}`, with `T` an array definition. A `$ref` below such a union, whose
/// alternatives can walk the same value (both accept arrays), is remembered.
fn two_refs_in_unions(t: &str) -> ToolDescription {
    let union =
        r##"{"anyOf": [{"$ref": "#/$defs/T"}, {"type": "array", "items": {"type": "string"}}]}"##;
    let params = format!(r#"{{"type": "object", "properties": {{"p": {union}, "q": {union}}}}}"#);
    tool(&format!(
        r#"{{"name": "t", "$defs": {{"T": {t}}}, "inputSchema": {params}, "outputSchema": {params}}}"#
    ))
}

/// A result remembered for `p` is never used for `q`, whose value is a different node, in either
/// parameter order and for inputs and outputs alike. Each failing value gives an error that
/// building the typed value of `q` alone would not reproduce. The `$ref`s are checked directly,
/// and again below unions, where their results are remembered.
#[test]
fn a_remembered_result_is_not_reused_for_another_parameter() {
    let integers = two_refs(r#"{"type": "array", "items": {"type": "integer"}}"#);
    let invalid = "Err InvalidIntegerLiteral :: Invalid Integer Literal: 1.5";
    let text = both_text(&integers, r#"{"p": [1], "q": [1.5]}"#);
    assert!(text.starts_with(invalid), "{text}");
    let text = both_text(&integers, r#"{"p": [1.5], "q": [1]}"#);
    assert!(text.starts_with(invalid), "{text}");
    assert!(both_text(&integers, r#"{"p": [1], "q": [1]}"#).starts_with("Ok "));

    let pair =
        two_refs(r#"{"type": "array", "prefixItems": [{"type": "integer"}], "items": false}"#);
    let size = "Err WrongTupleSize :: ";
    let text = both_text(&pair, r#"{"p": [1], "q": [1, 2]}"#);
    assert!(text.starts_with(size), "{text}");
    let text = both_text(&pair, r#"{"p": [1, 2], "q": [1]}"#);
    assert!(text.starts_with(size), "{text}");
    assert!(both_text(&pair, r#"{"p": [1], "q": [2]}"#).starts_with("Ok "));

    let union = "Err InvalidValueForUnionType :: ";
    for t in [
        r#"{"type": "array", "items": {"type": "integer"}}"#,
        r#"{"type": "array", "prefixItems": [{"type": "integer"}], "items": false}"#,
    ] {
        let tool = two_refs_in_unions(t);
        for args in [
            r#"{"p": [1], "q": [1.5]}"#,
            r#"{"p": [1.5], "q": [1]}"#,
            r#"{"p": [1], "q": [1, 2]}"#,
            r#"{"p": [1, 2], "q": [1]}"#,
        ] {
            let text = both_text(&tool, args);
            // A fraction fails both shapes, so `[1]` beside `[1.5]`, in either order, is refused
            // below the union too; an Ok for it fails the test.
            if text.starts_with("Ok ") && !args.contains("1.5") {
                // Only the integer array accepts `[1, 2]`.
                assert!(t.contains(r#""items": {"#), "{t} {args}: {text}");
            } else {
                assert!(text.starts_with(union), "{t} {args}: {text}");
            }
        }
        assert!(both_text(&tool, r#"{"p": [1], "q": [2]}"#).starts_with("Ok "));
    }
}

/// Consecutive calls on one description give what fresh descriptions give.
#[test]
fn consecutive_calls_give_the_results_of_fresh_descriptions() {
    let text = r##"{"name": "t", "$defs": {"T": {"anyOf": [
        {"type": "array", "prefixItems": [{"$ref": "#/$defs/T"}, {"type": "integer"}], "items": false},
        {"type": "array", "items": {"$ref": "#/$defs/T"}},
        {"type": "string"}]}},
        "inputSchema": {"type": "object", "properties": {"p": {"$ref": "#/$defs/T"}}}}"##;
    let calls = [
        r#"{"p": [[["x", 1], "x"], 2]}"#,
        r#"{"p": [[1.5]]}"#,
        r#"{"p": [[["x", 1], "x"], 2]}"#,
        r#"{"p": [["x"], []]}"#,
    ];
    let shared = tool(text);
    let reused: Vec<String> = calls.iter().map(|c| input_text(&shared, c)).collect();
    let fresh: Vec<String> = calls.iter().map(|c| input_text(&tool(text), c)).collect();
    assert_eq!(reused, fresh);
}

/// For one call the innermost scope wins for every reference, also inside an outer-scope
/// definition.
#[test]
fn the_innermost_definition_wins_for_every_reference_of_a_call() {
    let tool = tool(
        r##"{"name": "t", "$defs": {"N": {"type": "integer"}, "M": {"$ref": "#/$defs/N"}},
            "inputSchema": {"type": "object", "$defs": {"N": {"type": "string"}},
                "properties": {"p": {"$ref": "#/$defs/M"}}}}"##,
    );
    assert!(input_text(&tool, r#"{"p": "x"}"#).starts_with("Ok "));
    assert!(input_text(&tool, r#"{"p": 5}"#).starts_with("Err InvalidValueForType "));
}

/// A union reached at several instance nodes keeps one choice per node.
#[test]
fn a_union_keeps_its_choice_for_each_value() {
    let tool = p_tool(
        "{}",
        r#"{"type": "array", "items": {"anyOf": [{"type": "integer"}, {"type": "string"}]}}"#,
    );
    assert_eq!(
        both_text(&tool, r#"{"p": [1, "x", 2]}"#),
        r#"Ok {"p": Array[Union(0, Integer(1)), Union(1, String("x")), Union(0, Integer(2))]}"#
    );

    // Two object alternatives: phase 2 cannot tell them apart by kind, so phase 1's choice is
    // remembered for each element.
    let objects = p_tool(
        "{}",
        r#"{"type": "array", "items": {"anyOf": [
            {"type": "object", "properties": {"a": {"type": "integer"}}},
            {"type": "object", "properties": {"b": {"type": "string"}}}]}}"#,
    );
    let text = both_text(&objects, r#"{"p": [{"a": 1}, {"b": "x"}, {"a": 2}]}"#);
    assert!(
        text.starts_with(r#"Ok {"p": Array[Union(0, "#) && text.matches("Union(").count() == 3,
        "{text}"
    );
    assert!(
        text.contains(r#"Union(1, Object {"b": String("x")"#),
        "{text}"
    );
}

// ------------------------------------------------------------------------------------------------
// Member and argument order
// ------------------------------------------------------------------------------------------------

/// Undeclared members of an object and unexpected arguments are checked in ascending name
/// order, so the same input always names the same one. Each run parses a fresh input.
#[test]
fn undeclared_members_and_arguments_are_checked_in_name_order() {
    let closed = p_tool("{}", r#"{"type": "object", "properties": {}}"#);
    let open = p_tool("{}", "{}");
    for _ in 0..20 {
        assert_eq!(
            both_text(&closed, r#"{"p": {"y": 1, "z": 1}}"#),
            "Err UnexpectedProperty :: Unexpected property on object: y"
        );
        assert_eq!(
            both_text(&open, r#"{"p": 1, "y": 1, "z": 1}"#),
            "Err UnexpectedProperty :: Unexpected property on object: y"
        );
    }
}

/// An object whose undeclared members are closed tuples `[integer, {"$ref": C}]`, behind a
/// union with `{}`, where `C` is a cycle that consumes nothing. Which member is checked first
/// decides whether the call reaches the cycle, so each value runs 20 times on fresh input.
#[test]
fn a_member_race_has_one_result() {
    let tool = p_tool(
        r##"{"C": {"anyOf": [{"$ref": "#/$defs/C"}, {"type": "integer"}]}}"##,
        r##"{"anyOf": [
            {"type": "object", "additionalProperties":
                {"type": "array", "prefixItems": [{"type": "integer"}, {"$ref": "#/$defs/C"}], "items": false}},
            {}]}"##,
    );
    for _ in 0..20 {
        // `a` fails first, so the object alternative fails and `{}` matches.
        assert_eq!(
            both_text(&tool, r#"{"p": {"a": ["x", 0], "b": [1, 0]}}"#),
            r#"Ok {"p": Union(1, Unknown({"a": [String("x"), Number(Number("0"))], "b": [Number(Number("1")), Number(Number("0"))]}))}"#
        );
        // `a` reaches the cycle first.
        assert_eq!(
            both_text(&tool, r#"{"p": {"a": [1, 0], "b": ["x", 0]}}"#),
            recursive_text("C")
        );
    }
}

// ------------------------------------------------------------------------------------------------
// Reference cycles that consume no part of the value
// ------------------------------------------------------------------------------------------------

const SELF_REFERENCE: &str = r##"{"T": {"anyOf": [{"$ref": "#/$defs/T"}, {"type": "integer"}]}}"##;
const REF_T: &str = r##"{"$ref": "#/$defs/T"}"##;

#[test]
fn a_cycle_that_consumes_nothing_stops_the_call_with_its_name() {
    // The integer alternative is never tried.
    let tool = p_tool(SELF_REFERENCE, REF_T);
    assert_eq!(both_text(&tool, r#"{"p": 5}"#), recursive_text("T"));

    // A ring across scopes: each scope alone has no cycle, so the description loads.
    let params = r##"{"type": "object", "$defs": {"B": {"$ref": "#/$defs/A"}},
        "properties": {"p": {"$ref": "#/$defs/A"}}}"##;
    let ring = self::tool(&format!(
        r##"{{"name": "t", "$defs": {{"A": {{"$ref": "#/$defs/B"}}}}, "inputSchema": {params}, "outputSchema": {params}}}"##
    ));
    assert_eq!(both_text(&ring, r#"{"p": 5}"#), recursive_text("A"));

    let err = ring
        .validate_input(&input(r#"{"p": 5}"#), HashMap::new())
        .unwrap_err();
    match err {
        ValidationError::RecursiveReference(details) => assert_eq!(details.name(), "A"),
        other => panic!("{other:?}"),
    }

    // The integer alternative first: 5 never reaches the cycle, "x" does.
    let tool = p_tool(
        r##"{"T": {"anyOf": [{"type": "integer"}, {"$ref": "#/$defs/T"}]}}"##,
        REF_T,
    );
    assert_eq!(
        both_text(&tool, r#"{"p": 5}"#),
        r#"Ok {"p": Ref("T", Union(0, Integer(5)))}"#
    );
    assert_eq!(both_text(&tool, r#"{"p": "x"}"#), recursive_text("T"));

    // A cycle through an array element consumes part of the value.
    let tool = p_tool(
        r##"{"T": {"anyOf": [{"type": "array", "items": {"$ref": "#/$defs/T"}}, {"type": "integer"}]}}"##,
        REF_T,
    );
    assert_eq!(
        both_text(&tool, r#"{"p": [[1]]}"#),
        r#"Ok {"p": Ref("T", Union(0, Array[Ref("T", Union(0, Array[Ref("T", Union(1, Integer(1)))]))]))}"#
    );
}

/// A cycle after a tuple element that fails is never reached.
#[test]
fn a_cycle_after_a_failing_element_is_not_reached() {
    let defs = r##"{"C": {"anyOf": [{"$ref": "#/$defs/C"}, {"type": "integer"}]}}"##;
    let tuple = r##"{"type": "array", "prefixItems": [{"type": "integer"}, {"$ref": "#/$defs/C"}], "items": false}"##;
    let in_union = p_tool(defs, &format!(r#"{{"anyOf": [{tuple}, {{}}]}}"#));
    assert_eq!(
        both_text(&in_union, r#"{"p": ["x", 5]}"#),
        r#"Ok {"p": Union(1, Unknown([String("x"), Number(Number("5"))]))}"#
    );
    let bare = p_tool(defs, tuple);
    assert_eq!(
        both_text(&bare, r#"{"p": ["x", 5]}"#),
        "Err InvalidValueForType :: Value does not match expected type"
    );
    assert_eq!(both_text(&bare, r#"{"p": [1, 5]}"#), recursive_text("C"));
}

/// A call that stopped at a cycle leaves nothing behind for the next call on the same
/// description and thread.
#[test]
fn a_call_after_a_stopped_call_is_not_affected() {
    let tool = p_tool(
        r##"{"T": {"anyOf": [{"type": "integer"}, {"$ref": "#/$defs/T"}]}}"##,
        REF_T,
    );
    for _ in 0..3 {
        assert_eq!(both_text(&tool, r#"{"p": "x"}"#), recursive_text("T"));
        assert_eq!(
            both_text(&tool, r#"{"p": 7}"#),
            r#"Ok {"p": Ref("T", Union(0, Integer(7)))}"#
        );
    }
}

/// One definition's clone inserted under two names is two definitions: the cycle is found at
/// the first name whose `$ref` repeats.
#[test]
fn two_names_for_one_definition_are_two_definitions() {
    let refer = |name: &str| PropertyType::Union {
        types: vec![
            PropertyType::Ref {
                name: SmolStr::new(name),
            },
            PropertyType::Integer,
        ],
    };
    let shared = PropertyTypeDef::new(SmolStr::new("A"), refer("B"), None);
    let defs = HashMap::from([
        (SmolStr::new("A"), shared.clone()),
        (SmolStr::new("C"), shared),
        (
            SmolStr::new("B"),
            PropertyTypeDef::new(SmolStr::new("B"), refer("C"), None),
        ),
    ]);
    let p = Property::new(
        SmolStr::new("p"),
        true,
        PropertyType::Ref {
            name: SmolStr::new("A"),
        },
        None,
    );
    let tool = ToolDescription::new(
        SmolStr::new("t"),
        Parameters::new(vec![p], defs),
        Parameters::new(Vec::new(), HashMap::new()),
        HashMap::new(),
        None,
    );
    assert_eq!(input_text(&tool, r#"{"p": "s"}"#), recursive_text("B"));
}

// ------------------------------------------------------------------------------------------------
// A property name declared twice
// ------------------------------------------------------------------------------------------------

/// An object type built in code can declare one name twice. Only the first declaration is
/// matched against the member, as on `main`: the second is never checked against it, and a
/// required second declaration is missing.
#[test]
fn a_property_name_declared_twice_is_matched_by_its_first_declaration() {
    let twice = |first_required: bool| PropertyType::Object {
        properties: vec![
            Property::new(
                SmolStr::new("x"),
                first_required,
                PropertyType::Integer,
                None,
            ),
            Property::new(
                SmolStr::new("x"),
                !first_required,
                PropertyType::String,
                None,
            ),
        ],
        additional_properties: None,
    };
    let tool_of = |p: PropertyType, defs: HashMap<SmolStr, PropertyTypeDef>| {
        ToolDescription::new(
            SmolStr::new("t"),
            Parameters::new(vec![Property::new(SmolStr::new("p"), true, p, None)], defs),
            Parameters::new(Vec::new(), HashMap::new()),
            HashMap::new(),
            None,
        )
    };

    let closed = tool_of(twice(true), HashMap::new());
    assert_eq!(
        input_text(&closed, r#"{"p": {"x": 1, "y": 2}}"#),
        "Err UnexpectedProperty :: Unexpected property on object: y"
    );

    let defs = HashMap::from([(
        SmolStr::new("T"),
        PropertyTypeDef::new(SmolStr::new("T"), twice(true), None),
    )]);
    let behind_ref = tool_of(
        PropertyType::Ref {
            name: SmolStr::new("T"),
        },
        defs,
    );
    let text = input_text(&behind_ref, r#"{"p": {"x": 1}}"#);
    assert!(
        text.starts_with("Ok ") && text.contains("Integer(1)"),
        "{text}"
    );

    let second_required = tool_of(twice(false), HashMap::new());
    assert_eq!(
        input_text(&second_required, r#"{"p": {"x": 1}}"#),
        "Err MissingRequiredProperty :: Validation failed because required property x is missing."
    );
}
