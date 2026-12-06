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

//! Tests of the memoized validator: visit, key and memo counts against their bounds, memo scope
//! and lifetime, and reference cycles that consume no part of the value.
//!
//! The bounds are stated in four measures of one call: `V`, the number of value nodes in the
//! arguments (every array, object, string, number, boolean and null node, not the argument map);
//! `S`, the number of checked schema node positions, all definitions included; `U`, the larger of
//! 1 and the largest number of alternatives of any union; and `L`, the number of nodes on the
//! longest simple chain of `$ref`, union and constrained nodes with no array, tuple or object step
//! between them. Phase 1 visits at most `V × S × U` nodes and phase 2 at most `V × (L + U)`, where
//! both bounds' `V` counts each argument's value nodes once for each parameter declaration that
//! checks it (with unique parameter names, the plain `V`).

use super::test_support::{self, cycle_fixture, cycle_fixtures, run_fixture, CycleFixture};
use super::CheckedType;
use crate::data::{Input, Output, TypedValue, Value};
use crate::description::{Parameters, Property, PropertyType, PropertyTypeDef, ToolDescription};
use crate::err::ValidationError;
use crate::validation::visits::{self, Counts};

use cool_asserts::assert_matches;
use smol_str::SmolStr;
use std::collections::{HashMap, HashSet};

// ------------------------------------------------------------------------------------------------
// The measures of a fixture
// ------------------------------------------------------------------------------------------------

/// `V`, `S`, `U` and `L` for one call (see the module documentation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Measures {
    v: u64,
    s: u64,
    u: u64,
    l: u64,
}

fn value_nodes(val: &Value) -> u64 {
    1 + match val {
        Value::Array(items) => items.iter().map(value_nodes).sum(),
        Value::Map(members) => members.values().map(value_nodes).sum(),
        _ => 0,
    }
}

/// Every `CheckedType` node under `ty`, `ty` included.
fn nodes<'a>(ty: &'a CheckedType, out: &mut Vec<&'a CheckedType>) {
    out.push(ty);
    match ty {
        CheckedType::Constrained { inner, .. } => nodes(inner, out),
        CheckedType::Array { element, prefix } => {
            nodes(element, out);
            prefix.iter().for_each(|ty| nodes(ty, out));
        }
        CheckedType::Tuple { types } | CheckedType::Union { types } => {
            types.iter().for_each(|ty| nodes(ty, out));
        }
        CheckedType::Object {
            properties,
            additional,
        } => {
            properties.iter().for_each(|p| nodes(&p.ty, out));
            if let Some(ty) = additional {
                nodes(ty, out);
            }
        }
        _ => (),
    }
}

/// The longest simple chain of `Ref`, `Union` and `Constrained` nodes starting at `ty`, with no
/// `Array`, `Tuple` or `Object` step between them.
fn chain(
    ty: &CheckedType,
    defs: &HashMap<SmolStr, PropertyTypeDef>,
    on_path: &mut HashSet<*const CheckedType>,
) -> u64 {
    let at = std::ptr::from_ref(ty);
    if !matches!(
        ty,
        CheckedType::Ref { .. } | CheckedType::Union { .. } | CheckedType::Constrained { .. }
    ) || !on_path.insert(at)
    {
        return 0;
    }
    let rest = match ty {
        CheckedType::Ref { name } => defs
            .get(name)
            .map_or(0, |def| chain(&def.checked, defs, on_path)),
        CheckedType::Union { types } => types
            .iter()
            .map(|ty| chain(ty, defs, on_path))
            .max()
            .unwrap_or(0),
        CheckedType::Constrained { inner, .. } => chain(inner, defs, on_path),
        _ => 0,
    };
    on_path.remove(&at);
    1 + rest
}

/// The measures of validating `values` against the parameters `params` with the merged
/// definitions `defs`.
fn measures(
    params: &[Property],
    defs: &HashMap<SmolStr, PropertyTypeDef>,
    values: &[Value],
) -> Measures {
    let mut all = Vec::new();
    for property in params {
        nodes(&property.checked, &mut all);
    }
    for def in defs.values() {
        nodes(&def.checked, &mut all);
    }
    let u = all
        .iter()
        .filter_map(|ty| match ty {
            CheckedType::Union { types } => Some(types.len() as u64),
            _ => None,
        })
        .max()
        .unwrap_or(1)
        .max(1);
    let l = all
        .iter()
        .map(|ty| chain(ty, defs, &mut HashSet::new()))
        .max()
        .unwrap_or(0);
    Measures {
        v: values.iter().map(value_nodes).sum(),
        s: all.len() as u64,
        u,
        l,
    }
}

fn tool_measures(tool: &ToolDescription, input: &Input) -> Measures {
    let mut defs = tool.type_defs.type_defs.clone();
    defs.extend(tool.inputs.type_defs.type_defs.clone());
    let values: Vec<Value> = input.get_args().map(|(_, v)| v.to_owned()).collect();
    measures(&tool.inputs.properties, &defs, &values)
}

// ------------------------------------------------------------------------------------------------
// Shapes that a validator without memoization takes exponential or quadratic time on
// ------------------------------------------------------------------------------------------------

fn ref_tool(defs: &str) -> String {
    format!(
        r##"{{"name": "t", "$defs": {defs}, "inputSchema": {{"type": "object", "properties": {{"p": {{"$ref": "#/$defs/T"}}}}}}}}"##
    )
}

fn call(arg: &str) -> String {
    format!(r#"{{"params": {{"name": "t", "arguments": {{"p": {arg}}}}}}}"#)
}

/// A reproduction: its name, the tool and the argument of `p`.
pub(super) struct Shape {
    pub(super) name: String,
    pub(super) tool: String,
    pub(super) arg: String,
}

/// A recursive `anyOf` whose first alternative fails `minItems` on every level, so a validator
/// that retries alternatives without remembering results takes `2^depth` steps.
pub(super) fn failing_first_alternative(depth: usize) -> Shape {
    Shape {
        name: format!("failing first alternative, depth {depth}"),
        tool: ref_tool(
            r##"{"T": {"anyOf": [
                {"type": "array", "items": {"$ref": "#/$defs/T"}, "minItems": 2},
                {"type": "array", "items": {"$ref": "#/$defs/T"}}]}}"##,
        ),
        arg: format!("{}{}", "[".repeat(depth), "]".repeat(depth)),
    }
}

/// A recursive tagged union whose `const` tag is declared after its recursive children.
pub(super) fn tagged_union(depth: usize) -> Shape {
    Shape {
        name: format!("tagged union, depth {depth}"),
        tool: r##"{"name": "t", "$defs": {"Node": {"anyOf": [
            {"type": "object", "properties": {
                "children": {"type": "array", "items": {"$ref": "#/$defs/Node"}},
                "kind": {"type": "string", "const": "group"}}, "required": ["kind"]},
            {"type": "object", "properties": {
                "children": {"type": "array", "items": {"$ref": "#/$defs/Node"}},
                "kind": {"type": "string", "const": "list"}}, "required": ["kind"]}]}},
            "inputSchema": {"type": "object", "properties": {"p": {"$ref": "#/$defs/Node"}}}}"##
            .to_string(),
        arg: format!(
            "{}{}",
            r#"{"kind": "list", "children": ["#.repeat(depth),
            "]}".repeat(depth)
        ),
    }
}

/// `const` on every level of `depth` nested arrays around one array of `width` empty arrays.
pub(super) fn const_chain(depth: usize, width: usize) -> Shape {
    Shape {
        name: format!("const chain, depth {depth}, width {width}"),
        tool: ref_tool(
            r##"{"T": {"type": "array", "items": {"$ref": "#/$defs/T"}, "const": []}}"##,
        ),
        arg: format!(
            "{}[{}]{}",
            "[".repeat(depth),
            vec!["[]"; width].join(","),
            "]".repeat(depth)
        ),
    }
}

/// A chain of `depth` nested arrays, `uniqueItems` on every level.
pub(super) fn unique_chain(depth: usize) -> Shape {
    Shape {
        name: format!("uniqueItems chain, depth {depth}"),
        tool: ref_tool(
            r##"{"T": {"type": "array", "items": {"$ref": "#/$defs/T"}, "uniqueItems": true}}"##,
        ),
        arg: format!("{}{}", "[".repeat(depth), "]".repeat(depth)),
    }
}

/// First-match backtracking with types only: exponential in depth for a validator that retries
/// alternatives without remembering results, even with no value keyword.
pub(super) fn backtracking(depth: usize) -> Shape {
    Shape {
        name: format!("backtracking, depth {depth}"),
        tool: ref_tool(
            r##"{"T": {"anyOf": [
                {"type": "array", "prefixItems": [{"$ref": "#/$defs/T"}, {"type": "integer"}], "items": false},
                {"type": "array", "items": {"$ref": "#/$defs/T"}},
                {"type": "string"}]}}"##,
        ),
        arg: format!("{}\"x\"{}", "[".repeat(depth), ",\"x\"]".repeat(depth)),
    }
}

fn integer_ref() -> Shape {
    Shape {
        name: "T integer".to_string(),
        tool: ref_tool(r#"{"T": {"type": "integer"}}"#),
        arg: "5".to_string(),
    }
}

/// A cycle that consumes no part of the value. Without the in-progress set the call would
/// recurse until its phase 1 counter passes the bound.
fn self_reference() -> Shape {
    Shape {
        name: "self reference in a union".to_string(),
        tool: ref_tool(r##"{"T": {"anyOf": [{"$ref": "#/$defs/T"}, {"type": "integer"}]}}"##),
        arg: "5".to_string(),
    }
}

/// Run `f` on a thread with a stack large enough for the deepest reproduction in a debug build.
pub(super) fn deep<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(1 << 29)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap_or_else(|e| std::panic::resume_unwind(e))
}

/// Validate `shape` with its bounds set before the call, so a count that passes its bound
/// panics at once with the shape's name. Returns the measures, the counts and the result.
fn bounded(shape: &Shape) -> (Measures, Counts, Result<TypedValue, ValidationError>) {
    let tool = ToolDescription::from_json_str(&shape.tool).unwrap();
    let input = Input::from_json_str(&call(&shape.arg)).unwrap();
    let m = tool_measures(&tool, &input);
    let phase1 = m.v * m.s * m.u;
    visits::bound(
        &shape.name,
        Counts {
            phase1,
            phase2: m.v * (m.l + m.u),
            key_nodes: m.v,
            memo_hits: phase1,
        },
    );
    let result = tool
        .validate_input(&input, HashMap::new())
        .map(|typed| typed.get_arg("p").cloned().unwrap_or(TypedValue::Null));
    let counts = visits::take();
    println!(
        "{}: V {} S {} U {} L {}; phase 1 {} of {phase1}, phase 2 {} of {}, key nodes {} of {}, memo hits {}",
        shape.name,
        m.v,
        m.s,
        m.u,
        m.l,
        counts.phase1,
        counts.phase2,
        m.v * (m.l + m.u),
        counts.key_nodes,
        m.v,
        counts.memo_hits
    );
    (m, counts, result)
}

#[test]
fn visit_and_key_counts_stay_within_their_bounds() {
    deep(|| {
        // Smallest first, so a blow-up shows on a small fixture.
        let (m, counts, result) = bounded(&integer_ref());
        assert!(result.is_ok());
        assert_eq!(
            m,
            Measures {
                v: 1,
                s: 2,
                u: 1,
                l: 1
            }
        );
        assert_eq!((counts.phase1, counts.phase2), (2, 2), "{counts:?}");

        // A cycle that consumes nothing stops at its first repeat, within the phase 1 bound.
        let (m, counts, result) = bounded(&self_reference());
        assert_eq!((m.v, m.u), (1, 2));
        assert_matches!(
            result,
            Err(ValidationError::RecursiveReference(r)) if r.name() == "T"
        );
        assert!(counts.phase1 <= m.v * m.s * m.u, "{counts:?}");

        let (m, counts, result) = bounded(&failing_first_alternative(24));
        assert!(result.is_ok());
        assert_eq!((m.v, m.l, m.u), (24, 3, 2));
        // `$ref`, union and the second alternative's array on every level.
        assert_eq!(counts.phase2, 72, "{counts:?}");
        assert!(counts.memo_hits > 0, "{counts:?}");

        let (m, _, result) = bounded(&tagged_union(24));
        assert!(result.is_ok());
        assert_eq!(m.v, 3 * 24);
        let (m, _, result) = bounded(&backtracking(20));
        assert!(result.is_ok());
        assert_eq!(m.v, 2 * 20 + 1);

        for (small, large) in [
            (
                failing_first_alternative(1000),
                failing_first_alternative(2000),
            ),
            (tagged_union(1000), tagged_union(2000)),
            (unique_chain(4000), unique_chain(8000)),
        ] {
            let (_, low, result) = bounded(&small);
            assert!(result.is_ok(), "{}", small.name);
            let (m, high, result) = bounded(&large);
            assert!(result.is_ok(), "{}", large.name);
            if large.name.contains("uniqueItems") {
                assert_eq!((m.v, m.u, m.l), (8000, 1, 2));
                assert!(high.phase2 <= 24_000, "{high:?}");
                assert!(high.key_nodes <= 8000, "{high:?}");
            }
            // Doubling the depth at most doubles each count, plus a constant.
            for (name, low, high) in [
                ("phase 1", low.phase1, high.phase1),
                ("phase 2", low.phase2, high.phase2),
                ("key nodes", low.key_nodes, high.key_nodes),
                ("memo hits", low.memo_hits, high.memo_hits),
            ] {
                assert!(
                    high <= 2 * low + 16,
                    "{}: {name} {low} -> {high}",
                    large.name
                );
            }
        }

        let (_, counts, result) = bounded(&backtracking(200));
        assert!(result.is_ok());
        assert!(counts.memo_hits > 0, "{counts:?}");

        let (m, counts, result) = bounded(&const_chain(400, 250_000));
        assert_eq!(m.v, 250_401);
        assert_matches!(
            result,
            Err(ValidationError::ConstraintViolated(v)) if v.keyword() == "const"
        );
        assert!(counts.key_nodes <= m.v, "{counts:?}");
        assert!(counts.key_nodes > 0, "{counts:?}");
    });
}

/// A parameter name declared eight times as a `$ref` to a scalar definition with a value keyword.
/// Such a definition is checked directly each time it is reached, keyword check included, so phase
/// 1 checks the argument once for each declaration: 24 visits, more than the 10 of `V × S × U`
/// with the plain `V`. Both bounds hold with `V` counted once for each declaration, phase 2's
/// exactly.
#[test]
fn a_constrained_leaf_definition_reached_from_eight_declarations_stays_within_the_bounds() {
    let defs = ToolDescription::from_json_str(
        r#"{"name": "c", "$defs": {"L": {"type": "integer", "minimum": 0}}, "inputSchema": {"type": "object", "properties": {}}}"#,
    )
    .unwrap()
    .type_defs
    .type_defs
    .clone();
    let params: Vec<Property> = (0..8)
        .map(|_| {
            Property::new(
                SmolStr::new("p"),
                true,
                PropertyType::Ref {
                    name: SmolStr::new("L"),
                },
                None,
            )
        })
        .collect();
    let tool = ToolDescription::new(
        SmolStr::new("t"),
        Parameters::new(params.clone(), HashMap::new()),
        Parameters::new(Vec::new(), HashMap::new()),
        defs.clone(),
        None,
    );
    let input = Input::from_json_str(&call("5")).unwrap();
    let values: Vec<Value> = input.get_args().map(|(_, v)| v.to_owned()).collect();
    let m = measures(&params, &defs, &values);
    assert_eq!(
        m,
        Measures {
            v: 1,
            s: 10,
            u: 1,
            l: 2
        }
    );
    let _ = visits::take();
    let result = tool.validate_input(&input, HashMap::new());
    let counts = visits::take();
    assert!(result.is_ok(), "{result:?}");
    assert_eq!((counts.phase1, counts.phase2), (24, 24), "{counts:?}");
    let v = 8 * m.v;
    assert!(counts.phase1 <= v * m.s * m.u, "{counts:?}");
    assert!(counts.phase2 <= v * (m.l + m.u), "{counts:?}");
}

// ------------------------------------------------------------------------------------------------
// Memo scope and lifetime
// ------------------------------------------------------------------------------------------------

fn two_param_tool(schema: &str, defs: &str) -> ToolDescription {
    let params = format!(r#"{{"type": "object", "properties": {{"p": {schema}, "q": {schema}}}}}"#);
    ToolDescription::from_json_str(&format!(
        r#"{{"name": "t", "$defs": {defs}, "inputSchema": {params}, "outputSchema": {params}}}"#
    ))
    .unwrap()
}

fn violation(result: Result<(), ValidationError>) -> Option<(String, String)> {
    match result {
        Err(ValidationError::ConstraintViolated(v)) => {
            Some((v.keyword().to_string(), v.value().to_string()))
        }
        Ok(()) => None,
        Err(other) => panic!("unexpected {other:?}"),
    }
}

/// Validate `p` and `q` as inputs and as outputs; both must give the same outcome.
fn run_pq(tool: &ToolDescription, p: &str, q: &str) -> Option<(String, String)> {
    let input = Input::from_json_str(&format!(
        r#"{{"params": {{"name": "t", "arguments": {{"p": {p}, "q": {q}}}}}}}"#
    ))
    .unwrap();
    let output = Output::from_json_str(&format!(
        r#"{{"result": {{"structuredContent": {{"p": {p}, "q": {q}}}}}}}"#
    ))
    .unwrap();
    let as_input = violation(test_support::checked_input(tool, &input, HashMap::new()).map(|_| ()));
    let as_output =
        violation(test_support::checked_output(tool, &output, HashMap::new()).map(|_| ()));
    assert_eq!(as_input, as_output, "p={p} q={q}");
    as_input
}

/// A union whose alternatives can walk the same value keeps the choice phase 1 made for each value
/// it is reached at, also where a value keyword decides the choice.
#[test]
fn a_union_keeps_its_choice_for_each_value_with_keywords() {
    let tool = ToolDescription::from_json_str(
        r#"{"name": "t", "inputSchema": {"type": "object", "properties": {"p": {"type": "array", "items": {"anyOf": [
            {"type": "object", "properties": {"a": {"type": "integer", "minimum": 0}}},
            {"type": "object", "properties": {"a": {"type": "integer"}}}]}}}}}"#,
    )
    .unwrap();
    let got = test_support::input_text(&test_support::checked_input(
        &tool,
        &Input::from_json_str(&call(r#"[{"a": 1}, {"a": -1}, {"a": 2}]"#)).unwrap(),
        HashMap::new(),
    ));
    assert!(got.starts_with("Ok "), "{got}");
    let indices: Vec<&str> = got
        .match_indices("Union(")
        .map(|(at, _)| &got[at..at + 8])
        .collect();
    assert_eq!(indices, ["Union(0,", "Union(1,", "Union(0,"], "{got}");
}

#[test]
fn memo_does_not_leak_between_parameters_or_calls() {
    let refs = two_param_tool(
        r##"{"$ref": "#/$defs/T"}"##,
        r#"{"T": {"type": "array", "items": {"type": "integer", "minimum": 0}}}"#,
    );
    let minimum = Some(("minimum".to_string(), "-1".to_string()));
    assert_eq!(run_pq(&refs, "[1]", "[-1]"), minimum);
    assert_eq!(run_pq(&refs, "[-1]", "[1]"), minimum);
    assert_eq!(run_pq(&refs, "[1]", "[1]"), None);
    let consts = two_param_tool(r#"{"const": 1}"#, "{}");
    assert_eq!(
        run_pq(&consts, "1", "2"),
        Some(("const".to_string(), "2".to_string()))
    );
    assert_eq!(run_pq(&consts, "1", "1"), None);

    // The same below unions whose alternatives can walk the same value, where the `$ref`'s
    // result is remembered: the failing parameter's union refuses it.
    let in_unions = two_param_tool(
        r##"{"anyOf": [{"$ref": "#/$defs/T"}, {"type": "array", "items": {"type": "string"}}]}"##,
        r#"{"T": {"type": "array", "items": {"type": "integer", "minimum": 0}}}"#,
    );
    let text = |p: &str, q: &str| {
        let input = Input::from_json_str(&format!(
            r#"{{"params": {{"name": "t", "arguments": {{"p": {p}, "q": {q}}}}}}}"#
        ))
        .unwrap();
        test_support::input_text(&test_support::checked_input(
            &in_unions,
            &input,
            HashMap::new(),
        ))
    };
    for (p, q) in [("[1]", "[-1]"), ("[-1]", "[1]")] {
        let got = text(p, q);
        assert!(
            got.starts_with("Err InvalidValueForUnionType"),
            "p={p} q={q}: {got}"
        );
    }
    assert!(text("[1]", "[1]").starts_with("Ok "));

    // Consecutive calls on one description give what two fresh descriptions give. Each call runs
    // under its counter bounds, so a memo that stops working fails at once instead of running for
    // about 2^30 steps.
    let shape = failing_first_alternative(30);
    let tool = ToolDescription::from_json_str(&shape.tool).unwrap();
    let inputs = [
        call(&shape.arg),
        call("[[[1]]]"),
        call(&shape.arg),
        call("[[], [[]]]"),
    ];
    let within_bounds = |tool: &ToolDescription, input: &str| {
        let input = Input::from_json_str(input).unwrap();
        let m = tool_measures(tool, &input);
        let phase1 = m.v * m.s * m.u;
        visits::bound(
            &shape.name,
            Counts {
                phase1,
                phase2: m.v * (m.l + m.u),
                key_nodes: m.v,
                memo_hits: phase1,
            },
        );
        let text = test_support::input_text(&tool.validate_input(&input, HashMap::new()));
        let _ = visits::take();
        text
    };
    let reused: Vec<String> = inputs.iter().map(|i| within_bounds(&tool, i)).collect();
    let fresh: Vec<String> = inputs
        .iter()
        .map(|i| within_bounds(&ToolDescription::from_json_str(&shape.tool).unwrap(), i))
        .collect();
    assert_eq!(reused, fresh);

    // Resolution: the innermost scope wins for every reference of the call, also inside an
    // outer-scope definition.
    let tool = ToolDescription::from_json_str(
        r##"{"name": "t", "$defs": {"N": {"type": "integer"}, "M": {"$ref": "#/$defs/N"}},
            "inputSchema": {"type": "object", "$defs": {"N": {"type": "string"}},
                "properties": {"p": {"$ref": "#/$defs/M"}}}}"##,
    )
    .unwrap();
    let run = |arg: &str| {
        test_support::checked_input(
            &tool,
            &Input::from_json_str(&call(arg)).unwrap(),
            HashMap::new(),
        )
    };
    assert!(run(r#""x""#).is_ok());
    assert_matches!(run("5"), Err(ValidationError::InvalidValueForType));
}

// ------------------------------------------------------------------------------------------------
// Reference cycles that consume no part of the value
// ------------------------------------------------------------------------------------------------

pub(super) fn recursive_text(name: &str) -> String {
    format!(
        "Err RecursiveReference :: Type definition `{name}` refers to itself without consuming any part of the value"
    )
}

/// The error of validating fixture `name`.
fn fixture_error(name: &str) -> ValidationError {
    let fixture = cycle_fixture(name);
    let tool = ToolDescription::from_json_str(&fixture.tool).unwrap();
    if fixture.output {
        let output = Output::from_json_str(&format!(
            r#"{{"result": {{"structuredContent": {{"p": {}}}}}}}"#,
            fixture.value
        ))
        .unwrap();
        tool.validate_output(&output, HashMap::new()).unwrap_err()
    } else {
        tool.validate_input(
            &Input::from_json_str(&call(&fixture.value)).unwrap(),
            HashMap::new(),
        )
        .unwrap_err()
    }
}

fn failed_minimum_then(arg: &str) -> String {
    run_fixture(
        &CycleFixture {
            value: arg.to_string(),
            ..cycle_fixture("failed_minimum_reaches_cycle")
        },
        || (),
    )
}

#[test]
fn recursive_reference_names_the_repeated_definition_and_leaves_no_state_behind() {
    for (fixture, name) in [
        ("self_reference_in_union", "T"),
        ("ring_across_scopes", "A"),
        ("self_reference_with_keyword", "T"),
        ("self_reference_in_union_output", "T"),
        ("ring_across_scopes_output", "A"),
        ("self_reference_with_keyword_output", "T"),
        ("integer_first_reaches_cycle", "T"),
        ("failed_minimum_reaches_cycle", "T"),
        ("member_race_cycle_first", "C"),
    ] {
        let err = fixture_error(fixture);
        assert_matches!(&err, ValidationError::RecursiveReference(r) if r.name() == name, "{fixture}");
        assert_eq!(
            err.to_string(),
            format!(
                "Type definition `{name}` refers to itself without consuming any part of the value"
            ),
            "{fixture}"
        );
        // A later call on the same thread is not affected by the stopped one.
        assert!(
            failed_minimum_then("10").starts_with("Ok t {\"p\": Ref(\"T\", Union(0, "),
            "{fixture}"
        );
    }
    // 5 fails `minimum` and then reaches the cycle; 10 passes. Run 5, 10, 5 and 12 on one
    // description and one thread.
    let fixture = cycle_fixture("failed_minimum_reaches_cycle");
    let tool = ToolDescription::from_json_str(&fixture.tool).unwrap();
    let run = |arg: &str| {
        test_support::input_text(
            &tool.validate_input(&Input::from_json_str(&call(arg)).unwrap(), HashMap::new()),
        )
    };
    assert_eq!(run("5"), recursive_text("T"));
    assert!(
        run("10").starts_with("Ok t {\"p\": Ref(\"T\", Union(0, Integer(10)"),
        "{}",
        run("10")
    );
    assert_eq!(run("5"), recursive_text("T"));
    assert!(run("12").starts_with("Ok t {\"p\": Ref(\"T\", Union(0, Integer(12)"));
}

/// A union definition with a value keyword whose alternatives include a `$ref` to itself. The
/// keyword sits on the definition's own node, over the union, so the definition has a child
/// schema and keeps the in-progress check: the call stops at the repeated `$ref`, within its
/// counter bounds.
#[test]
fn a_self_referencing_constrained_union_definition_is_recursive() {
    deep(|| {
        let shape = Shape {
            name: "self-referencing constrained union definition".to_string(),
            tool: ref_tool(
                r##"{"T": {"anyOf": [{"$ref": "#/$defs/T"}, {"type": "integer"}], "minimum": 0}}"##,
            ),
            arg: "5".to_string(),
        };
        let (_, _, result) = bounded(&shape);
        assert_matches!(
            result,
            Err(ValidationError::RecursiveReference(e)) if e.name() == "T"
        );
    });
}

/// The result each fixture of `cycle_fixtures.txt` must give, as a prefix of its canonical text.
pub(super) fn expected_result(fixture: &str) -> String {
    let ok_ref = |index: usize| format!("Ok t {{\"p\": Ref(\"T\", Union({index}, ");
    let ok_union = |index: usize| format!("Ok t {{\"p\": Union({index}, ");
    match fixture {
        "self_reference_in_union"
        | "self_reference_with_keyword"
        | "self_reference_in_union_output"
        | "self_reference_with_keyword_output"
        | "integer_first_reaches_cycle"
        | "failed_minimum_reaches_cycle" => recursive_text("T"),
        "ring_across_scopes" | "ring_across_scopes_output" => recursive_text("A"),
        "integer_first_accepts" | "cycle_through_array" => ok_ref(0),
        // The tuple's first element fails `minimum`, so its second element, the cycle, is never
        // reached: the union moves on to `{}`, and the bare tuple reports the failure.
        "unreached_cycle_in_union" => ok_union(1),
        "unreached_cycle_in_tuple" => {
            "Err ConstraintViolated :: Value violates the `minimum` constraint: -1".to_string()
        }
        // Members are visited in name order: `a` fails `minimum` first in the first value and
        // reaches the cycle first in the second.
        "member_race_failing_first" => ok_union(1),
        "member_race_cycle_first" => recursive_text("C"),
        other => panic!("no expectation for {other}"),
    }
}

/// Every fixture of `cycle_fixtures.txt` gives its expected result. The member races run 20 times
/// each, to show their result does not depend on map iteration order.
#[test]
fn cycle_fixtures_give_their_expected_results() {
    for fixture in cycle_fixtures() {
        let expected = expected_result(&fixture.name);
        let runs = if fixture.name.starts_with("member_race") {
            20
        } else {
            1
        };
        for _ in 0..runs {
            let result = run_fixture(&fixture, || ());
            assert!(result.starts_with(&expected), "{}: {result}", fixture.name);
        }
    }
}
