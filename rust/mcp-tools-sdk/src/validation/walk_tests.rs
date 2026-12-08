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

//! Tests of the memoized validator's work: visit and memo counts against their bounds, and the
//! alternatives a union visits.
//!
//! The bounds are stated in four measures of one call: `V`, the number of value nodes in the
//! arguments (every array, object, string, number, boolean and null node, not the argument map);
//! `S`, the number of `PropertyType` node positions, all definitions included; `U`, the larger of
//! 1 and the largest number of alternatives of any union; and `L`, the number of nodes on the
//! longest simple chain of `$ref` and union nodes with no array, tuple or object step between
//! them. Phase 1 visits at most `V × S × U` nodes and phase 2 at most `V × (L + U)`, where both
//! bounds' `V` counts each argument's value nodes once for each parameter declaration that checks
//! it (with unique parameter names, the plain `V`). Phase 2 counts as a visit each failed kind test
//! or scalar check it repeats to find a choice phase 1 did not remember.

use super::visits::{self, Counts};
use crate::constraints::CheckedType;
use crate::data::{Input, TypedValue, Value};
use crate::description::{Parameters, Property, PropertyType, PropertyTypeDef, ToolDescription};
use crate::err::ValidationError;

use cool_asserts::assert_matches;
use smol_str::SmolStr;
use std::collections::{HashMap, HashSet};

#[test]
fn a_single_definition_scope_is_borrowed() {
    let single = HashMap::from([(
        SmolStr::new("N"),
        PropertyTypeDef::new("N".into(), PropertyType::Integer, None),
    )]);
    let empty = HashMap::new();
    let mut caller = HashMap::new();
    assert!(std::ptr::eq(
        super::definitions_for_call(&mut caller, &single, &empty),
        &single
    ));
    assert!(std::ptr::eq(
        super::definitions_for_call(&mut caller, &empty, &single),
        &single
    ));
}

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

/// The longest simple chain of `Ref` and `Union` nodes starting at `ty`, with no `Array`,
/// `Tuple` or `Object` step between them.
fn chain(
    ty: &CheckedType,
    defs: &HashMap<SmolStr, PropertyTypeDef>,
    on_path: &mut HashSet<*const CheckedType>,
) -> u64 {
    let at = std::ptr::from_ref(ty);
    if !matches!(ty, CheckedType::Ref { .. } | CheckedType::Union { .. }) || !on_path.insert(at) {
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
// Shapes that a validator without memoization takes exponential time on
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
struct Shape {
    name: String,
    tool: String,
    arg: String,
}

/// First-match backtracking: the first alternative walks the whole first element before its
/// second element fails, so a validator that retries alternatives without remembering results
/// takes `2^depth` steps.
fn backtracking(depth: usize) -> Shape {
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

/// A recursive tagged union whose tag is declared after its recursive children and fails the
/// first alternative's type, so the first alternative walks every child before it fails.
fn tagged_union(depth: usize) -> Shape {
    Shape {
        name: format!("tagged union, depth {depth}"),
        tool: r##"{"name": "t", "$defs": {"Node": {"anyOf": [
            {"type": "object", "properties": {
                "children": {"type": "array", "items": {"$ref": "#/$defs/Node"}},
                "kind": {"type": "integer"}}, "required": ["kind"]},
            {"type": "object", "properties": {
                "children": {"type": "array", "items": {"$ref": "#/$defs/Node"}},
                "kind": {"type": "string"}}, "required": ["kind"]}]}},
            "inputSchema": {"type": "object", "properties": {"p": {"$ref": "#/$defs/Node"}}}}"##
            .to_string(),
        arg: format!(
            "{}{}",
            r#"{"kind": "list", "children": ["#.repeat(depth),
            "]}".repeat(depth)
        ),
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
fn deep<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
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
            key_nodes: 0,
            memo_hits: phase1,
        },
    );
    let result = tool
        .validate_input(&input, HashMap::new())
        .map(|typed| typed.get_arg("p").cloned().unwrap_or(TypedValue::Null));
    let counts = visits::take();
    println!(
        "{}: V {} S {} U {} L {}; phase 1 {} of {phase1}, phase 2 {} of {}, memo hits {}",
        shape.name,
        m.v,
        m.s,
        m.u,
        m.l,
        counts.phase1,
        counts.phase2,
        m.v * (m.l + m.u),
        counts.memo_hits
    );
    (m, counts, result)
}

#[test]
fn visit_counts_stay_within_their_bounds() {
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

        let (m, counts, result) = bounded(&backtracking(20));
        assert!(result.is_ok());
        assert_eq!((m.v, m.u, m.l), (2 * 20 + 1, 3, 2));
        // Every value node is reached through the `$ref`, the union and one more node: the
        // second alternative's array, or the string. That is `V × (L + 1)`, within the bound.
        assert_eq!(counts.phase2, 3 * m.v, "{counts:?}");
        assert!(counts.memo_hits > 0, "{counts:?}");

        let (m, _, result) = bounded(&tagged_union(24));
        assert!(result.is_ok());
        assert_eq!(m.v, 3 * 24);

        for (small, large) in [
            (backtracking(1000), backtracking(2000)),
            (tagged_union(1000), tagged_union(2000)),
        ] {
            let (_, low, result) = bounded(&small);
            assert!(result.is_ok(), "{}", small.name);
            let (_, high, result) = bounded(&large);
            assert!(result.is_ok(), "{}", large.name);
            // Doubling the depth at most doubles each count, plus a constant.
            for (name, low, high) in [
                ("phase 1", low.phase1, high.phase1),
                ("phase 2", low.phase2, high.phase2),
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
    });
}

// ------------------------------------------------------------------------------------------------
// Unions
// ------------------------------------------------------------------------------------------------

/// The alternatives of the union that is the type of parameter `p`.
fn alternatives(tool: &ToolDescription) -> &[CheckedType] {
    match &*tool.inputs.properties[0].checked {
        CheckedType::Union { types } => types,
        other => panic!("not a union: {other:?}"),
    }
}

#[test]
fn a_union_takes_its_first_match_and_visits_no_later_alternative() {
    for alternatives_json in [
        r#"[{"type": "integer"}, {"type": "number"}]"#,
        r##"[{"$ref": "#/$defs/I"}, {"$ref": "#/$defs/N"}]"##,
    ] {
        let tool = ToolDescription::from_json_str(&format!(
            r#"{{"name": "t", "$defs": {{"I": {{"type": "integer"}}, "N": {{"type": "number"}}}},
                "inputSchema": {{"type": "object", "properties": {{"p": {{"oneOf": {alternatives_json}}}}}}}}}"#
        ))
        .unwrap();
        let second = std::ptr::from_ref(&alternatives(&tool)[1]) as usize;
        let run = |arg: &str| {
            visits::log();
            let result = tool
                .validate_input(&Input::from_json_str(&call(arg)).unwrap(), HashMap::new())
                .map(|typed| typed.get_arg("p").cloned());
            (result, visits::take_log())
        };

        let (result, log) = run("5");
        assert_matches!(
            result,
            Ok(Some(TypedValue::Union { index: 0, .. })),
            "{alternatives_json}"
        );
        assert!(!log.contains(&second), "{alternatives_json}: {log:?}");

        let (result, log) = run("5.5");
        assert_matches!(
            result,
            Ok(Some(TypedValue::Union { index: 1, .. })),
            "{alternatives_json}"
        );
        assert!(log.contains(&second), "{alternatives_json}");

        let (result, _) = run(r#""x""#);
        assert_matches!(
            result,
            Err(ValidationError::InvalidValueForUnionType),
            "{alternatives_json}"
        );
    }
}

// ------------------------------------------------------------------------------------------------
// What a call remembers: union choices phase 2 cannot find again, and `$ref` results another path
// of the call can reach
// ------------------------------------------------------------------------------------------------

/// A tool whose parameter `p` is `{"anyOf": alternatives}`, with tool `$defs` `defs`.
fn union_tool(defs: &str, alternatives: &str) -> String {
    format!(
        r#"{{"name": "t", "$defs": {defs}, "inputSchema": {{"type": "object", "properties": {{"p": {{"anyOf": {alternatives}}}}}}}}}"#
    )
}

/// What validating `arg` as parameter `p` of `tool` left in the walk: the number of `$ref`
/// results and union choices remembered, the memo hits, and the result.
struct Remembered {
    memo: usize,
    choices: usize,
    memo_hits: u64,
    result: Result<TypedValue, ValidationError>,
}

impl Remembered {
    /// The index the union of `p` chose, if the call succeeded with a union value.
    fn index(&self) -> Option<usize> {
        match &self.result {
            Ok(TypedValue::Union { index, .. }) => Some(*index),
            _ => None,
        }
    }
}

fn remembered(tool: &str, arg: &str) -> Remembered {
    let tool = ToolDescription::from_json_str(tool).unwrap();
    let input = Input::from_json_str(&call(arg)).unwrap();
    let mut defs = tool.type_defs.type_defs.clone();
    defs.extend(tool.inputs.type_defs.type_defs.clone());
    let mut args: Vec<(&str, Value)> = input
        .get_args()
        .map(|(name, val)| (name, val.to_owned()))
        .collect();
    args.sort_unstable_by(|left, right| left.0.cmp(right.0));
    let _ = visits::take();
    let mut walk = super::Walk::new(&defs, crate::data::scratch::Ordinary);
    let result = walk
        .parameters(&tool.inputs, &args)
        .map_err(super::Failure::into_error)
        .map(|mut typed| typed.remove("p").unwrap_or(TypedValue::Null));
    Remembered {
        memo: walk.memo.len(),
        choices: walk.choices.len(),
        memo_hits: visits::take().memo_hits,
        result,
    }
}

/// When each alternative accepts one JSON kind and no two the same kind, phase 2 takes the
/// alternative of the value's kind, so phase 1 remembers no choice.
#[test]
fn a_union_of_disjoint_kinds_remembers_no_choice() {
    let tool = union_tool("{}", r#"[{"type": "null"}, {"type": "integer"}]"#);
    for (arg, want) in [("null", 0), ("5", 1)] {
        let got = remembered(&tool, arg);
        assert_eq!(got.index(), Some(want), "{arg}: {:?}", got.result);
        assert_eq!((got.memo, got.choices), (0, 0), "{arg}");
    }
    for arg in ["1.5", r#""x""#] {
        assert_matches!(
            remembered(&tool, arg).result,
            Err(ValidationError::InvalidValueForUnionType),
            "{arg}"
        );
    }

    let tool = union_tool(
        "{}",
        r#"[{"type": "integer"}, {"type": "string"},
            {"type": "object", "properties": {"a": {"type": "integer"}}}]"#,
    );
    for (arg, want) in [("5", 0), (r#""s""#, 1), (r#"{"a": 1}"#, 2)] {
        let got = remembered(&tool, arg);
        assert_eq!(got.index(), Some(want), "{arg}: {:?}", got.result);
        assert_eq!((got.memo, got.choices), (0, 0), "{arg}");
    }
}

/// Integer, float and number accept the same JSON kind, so a union of them is decided by its
/// first match in declared order: phase 2 repeats the scalar checks in that order.
#[test]
fn a_union_of_one_kind_keeps_its_first_match() {
    let int_num = union_tool("{}", r#"[{"type": "integer"}, {"type": "number"}]"#);
    // Both accept 1, integer first; integer refuses 1.5 and a number past `i64`.
    for (arg, want) in [("1", 0), ("1.5", 1), ("9223372036854775808", 1)] {
        let got = remembered(&int_num, arg);
        assert_eq!(got.index(), Some(want), "{arg}: {:?}", got.result);
        assert_eq!(got.choices, 0, "{arg}");
    }
    let num_int = union_tool("{}", r#"[{"type": "number"}, {"type": "integer"}]"#);
    let got = remembered(&num_int, "5");
    assert_eq!(got.index(), Some(0), "{:?}", got.result);
    assert_eq!(got.choices, 0);
}

/// A union whose alternatives can walk the same value's children remembers the choice phase 1
/// made, even where some alternatives are scalars.
#[test]
fn a_union_whose_alternatives_can_walk_one_value_remembers_its_choice() {
    let objects = union_tool(
        "{}",
        r#"[{"type": "object", "properties": {"a": {"type": "integer"}}},
            {"type": "object", "properties": {"b": {"type": "string"}}}]"#,
    );
    let got = remembered(&objects, r#"{"b": "x"}"#);
    assert_eq!(got.index(), Some(1), "{:?}", got.result);
    assert_eq!(got.choices, 1);

    let mixed = union_tool(
        "{}",
        r#"[{"type": "integer"}, {"type": "number"},
            {"type": "array", "items": {"type": "integer"}}]"#,
    );
    let got = remembered(&mixed, "[1]");
    assert_eq!(got.index(), Some(2), "{:?}", got.result);
    assert_eq!(got.choices, 1);
    let got = remembered(&mixed, "1.5");
    assert_eq!(got.index(), Some(1), "{:?}", got.result);
}

/// Two tuple alternatives whose first item is `{"$ref": "#/$defs/D"}` and whose second item
/// fails in the first alternative, so both walk the first item.
fn twice_through(def: &str) -> String {
    union_tool(
        &format!(r#"{{"D": {def}}}"#),
        r##"[{"type": "array", "prefixItems": [{"$ref": "#/$defs/D"}, {"type": "integer"}], "items": false},
            {"type": "array", "prefixItems": [{"$ref": "#/$defs/D"}, {"type": "string"}], "items": false}]"##,
    )
}

/// Below a union whose alternatives can walk the same value, a `$ref` to a definition with
/// children is remembered and the second alternative reuses it. A `$ref` to a scalar definition
/// is checked directly, and nothing is remembered below a union of disjoint kinds.
#[test]
fn a_ref_is_remembered_only_where_another_path_reaches_it() {
    for (def, first) in [
        (
            r#"{"type": "array", "items": {"type": "integer"}}"#,
            "[1, 2]",
        ),
        (
            r#"{"type": "object", "properties": {"a": {"type": "integer"}}}"#,
            r#"{"a": 1}"#,
        ),
    ] {
        let got = remembered(&twice_through(def), &format!(r#"[{first}, "s"]"#));
        assert_eq!(got.index(), Some(1), "{def}: {:?}", got.result);
        assert_eq!(got.memo, 1, "{def}");
        assert!(got.memo_hits > 0, "{def}");
    }

    let got = remembered(&twice_through(r#"{"type": "integer"}"#), r#"[1, "s"]"#);
    assert_eq!(got.index(), Some(1), "{:?}", got.result);
    assert_eq!((got.memo, got.memo_hits), (0, 0));

    let object = r#"{"O": {"type": "object", "properties": {"a": {"type": "integer"}}}}"#;
    let disjoint = union_tool(
        object,
        r##"[{"type": "null"}, {"type": "array", "items": {"$ref": "#/$defs/O"}}]"##,
    );
    let got = remembered(&disjoint, r#"[{"a": 1}, {"a": 2}]"#);
    assert_eq!(got.index(), Some(1), "{:?}", got.result);
    assert_eq!((got.memo, got.choices), (0, 0));

    let branching = union_tool(
        object,
        r##"[{"type": "array", "items": {"$ref": "#/$defs/O"}}, {"type": "array"}]"##,
    );
    let got = remembered(&branching, r#"[{"a": 1}, {"a": 2}]"#);
    assert_eq!(got.index(), Some(0), "{:?}", got.result);
    assert_eq!((got.memo, got.choices), (2, 1));
}

/// A parameter name declared eight times (possible through the Rust API): phase 2 builds the
/// argument once for each declaration, so its `V` counts the argument eight times, while phase 1
/// remembers each `$ref` below the repeated name and stays within the plain `V`.
#[test]
fn a_parameter_name_declared_eight_times_stays_within_the_bounds() {
    deep(|| {
        let reference = || PropertyType::Ref {
            name: SmolStr::new("T"),
        };
        let t = PropertyType::Object {
            properties: vec![Property::new(SmolStr::new("x"), false, reference(), None)],
            additional_properties: None,
        };
        let defs = HashMap::from([(
            SmolStr::new("T"),
            PropertyTypeDef::new(SmolStr::new("T"), t, None),
        )]);
        let params: Vec<Property> = (0..8)
            .map(|_| Property::new(SmolStr::new("p"), true, reference(), None))
            .collect();
        let tool = ToolDescription::new(
            SmolStr::new("t"),
            Parameters::new(params.clone(), HashMap::new()),
            Parameters::new(Vec::new(), HashMap::new()),
            defs.clone(),
            None,
        );
        let depth = 200;
        let arg = format!("{}{{}}{}", r#"{"x": "#.repeat(depth), "}".repeat(depth));
        let input = Input::from_json_str(&call(&arg)).unwrap();
        let values: Vec<Value> = input.get_args().map(|(_, v)| v.to_owned()).collect();
        let m = measures(&params, &defs, &values);
        assert_eq!(
            m,
            Measures {
                v: 201,
                s: 10,
                u: 1,
                l: 1
            }
        );
        let phase1 = m.v * m.s * m.u;
        let phase2 = 8 * m.v * (m.l + m.u);
        assert_eq!((phase1, phase2), (2010, 3216));
        visits::bound(
            "eight declarations of p",
            Counts {
                phase1,
                phase2,
                key_nodes: 0,
                memo_hits: phase1,
            },
        );
        let result = tool.validate_input(&input, HashMap::new());
        let counts = visits::take();
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(counts.phase2, phase2, "{counts:?}");
        assert!(counts.memo_hits > 0, "{counts:?}");
    });
}

/// A parameter name declared eight times as a `$ref` to a leaf definition, one with no child
/// schema. A leaf definition is checked directly each time it is reached, not remembered, so phase
/// 1 checks the argument once for each declaration: 16 visits, more than the 9 of `V × S × U` with
/// the plain `V`. Both bounds hold with `V` counted once for each declaration.
#[test]
fn a_leaf_definition_reached_from_eight_declarations_stays_within_the_bounds() {
    let defs = caller_defs(r#"{"L": {"type": "integer"}}"#);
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
            s: 9,
            u: 1,
            l: 1
        }
    );
    let _ = visits::take();
    let result = tool.validate_input(&input, HashMap::new());
    let counts = visits::take();
    assert!(result.is_ok(), "{result:?}");
    assert_eq!((counts.phase1, counts.phase2), (16, 16), "{counts:?}");
    let v = 8 * m.v;
    assert!(counts.phase1 <= v * m.s * m.u, "{counts:?}");
    assert!(counts.phase2 <= v * (m.l + m.u), "{counts:?}");
}

/// A parameter whose only union has no alternatives. `U` is the larger of 1 and the largest
/// number of alternatives of any union, so it is 1 here, not 0: phase 1 reaches the union once,
/// which a bound with `U` = 0 would not allow. `bounded` sets both bounds before each call, so a
/// count past either one fails the test. As the parameter's type the union refuses the value;
/// behind an optional property it is never reached, the call is accepted and both phases run.
#[test]
fn a_parameter_whose_only_union_is_empty_stays_within_the_bounds() {
    let direct = Shape {
        name: "empty union".to_string(),
        tool: r#"{"name": "t", "inputSchema": {"type": "object", "properties": {"p": {"anyOf": []}}}}"#
            .to_string(),
        arg: "5".to_string(),
    };
    let (m, counts, result) = bounded(&direct);
    assert_eq!(
        m,
        Measures {
            v: 1,
            s: 1,
            u: 1,
            l: 1
        }
    );
    assert_matches!(result, Err(ValidationError::InvalidValueForUnionType));
    assert_eq!((counts.phase1, counts.phase2), (1, 0), "{counts:?}");

    let optional = Shape {
        name: "empty union behind an optional property".to_string(),
        tool: r#"{"name": "t", "inputSchema": {"type": "object", "properties": {"p": {"type": "object", "properties": {"a": {"anyOf": []}}}}}}"#
            .to_string(),
        arg: "{}".to_string(),
    };
    let (m, counts, result) = bounded(&optional);
    assert_eq!(
        m,
        Measures {
            v: 1,
            s: 2,
            u: 1,
            l: 1
        }
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!((counts.phase1, counts.phase2), (1, 1), "{counts:?}");
}

/// The address hasher spreads keys that share their low bits, as aligned addresses at a fixed
/// stride do, over a table's buckets. The keys are fixed numbers, not real addresses, so the
/// test gives the same result on every run. A good hash puts 4,096 keys into about
/// 4,096 x (1 - 1/e) = 2,589 of 4,096 buckets.
#[test]
fn the_address_hasher_spreads_aligned_keys_over_the_buckets() {
    use std::hash::BuildHasher;
    let hasher = super::AddrBuild::default();
    let base: u64 = 0x7f3a_5c40_0000 + 16;
    let node: u64 = 0x55d1_2e60_1000 + 16;
    // 56 bytes is the size of a `Value`.
    for stride in [8, 56, 128] {
        let keys = (0..4096).map(|i| base + i * stride);
        let single: HashSet<u64> = keys
            .clone()
            .map(|key| hasher.hash_one(key) & 4095)
            .collect();
        let paired: HashSet<u64> = keys
            .map(|key| hasher.hash_one((node, key)) & 4095)
            .collect();
        assert!(
            single.len() >= 2000,
            "stride {stride}: {} buckets",
            single.len()
        );
        assert!(
            paired.len() >= 2000,
            "stride {stride}, paired: {} buckets",
            paired.len()
        );
    }
}

// ------------------------------------------------------------------------------------------------
// A `$ref` alternative has the kind of the node its definitions lead to
// ------------------------------------------------------------------------------------------------

/// A compact rendering of a typed value, with object members in name order, to compare a result
/// with the one `main` returns for the same call.
fn shape(val: &TypedValue) -> String {
    let list = |items: &[TypedValue]| items.iter().map(shape).collect::<Vec<_>>().join(", ");
    match val {
        TypedValue::Union { index, value } => format!("U{index}({})", shape(value)),
        TypedValue::Ref { name, val } => format!("{name}:{}", shape(val)),
        TypedValue::Array(items) => format!("[{}]", list(items)),
        TypedValue::Tuple(items) => format!("({})", list(items)),
        TypedValue::Object {
            properties,
            additional_properties,
            ..
        } => {
            let mut members: Vec<String> = properties
                .iter()
                .chain(additional_properties)
                .map(|(name, member)| format!("{name}: {}", shape(member)))
                .collect();
            members.sort();
            format!("{{{}}}", members.join(", "))
        }
        other => format!("{other:?}"),
    }
}

/// The definitions the fixtures below share. `O` and `P` are objects that refuse each other's
/// values, `U` a union, and `A` a `$ref` to `B`, an object.
const KIND_DEFS: &str = r##"{
    "I": {"type": "integer"},
    "O": {"type": "object", "properties": {"k0": {"type": "integer"}}, "required": ["k0"]},
    "P": {"type": "object", "properties": {"b": {"type": "string"}}, "required": ["b"]},
    "U": {"anyOf": [{"type": "integer"}, {"type": "string"}]},
    "A": {"$ref": "#/$defs/B"},
    "B": {"type": "object", "properties": {"k0": {"type": "integer"}}}
}"##;

/// A tool whose parameter `p` is an array of `items`, with tool `$defs` `defs`.
fn array_tool(defs: &str, items: &str) -> String {
    format!(
        r#"{{"name": "t", "$defs": {defs}, "inputSchema": {{"type": "object", "properties": {{"p": {{"type": "array", "items": {items}}}}}}}}}"#
    )
}

/// The definitions of a stand-in caller: the `$defs` of a tool with no parameters.
fn caller_defs(defs: &str) -> HashMap<SmolStr, PropertyTypeDef> {
    let tool = format!(
        r#"{{"name": "c", "$defs": {defs}, "inputSchema": {{"type": "object", "properties": {{}}}}}}"#
    );
    ToolDescription::from_json_str(&tool)
        .unwrap()
        .type_defs
        .type_defs
        .clone()
}

/// What one call returned, rendered by [`shape`], and what it stored.
struct Stored {
    result: Result<String, ValidationError>,
    stores: visits::Stores,
    memo_hits: u64,
}

/// Validate `arg` as parameter `p` of `tool` with the caller's definitions `caller`, with `steps`
/// as the bound on the `$ref` steps followed to classify unions.
fn stored_with(
    tool: &ToolDescription,
    arg: &str,
    caller: HashMap<SmolStr, PropertyTypeDef>,
    steps: u64,
) -> Stored {
    let input = Input::from_json_str(&call(arg)).unwrap();
    let _ = visits::take();
    visits::bound_stores(
        "stored",
        visits::Stores {
            choices: u64::MAX,
            memo: u64::MAX,
            steps,
        },
    );
    let result = tool.validate_input(&input, caller);
    let stores = visits::take_stores();
    let memo_hits = visits::take().memo_hits;
    Stored {
        result: result.map(|typed| typed.get_arg("p").map(shape).unwrap_or_default()),
        stores,
        memo_hits,
    }
}

fn stored(tool: &str, arg: &str) -> Stored {
    let tool = ToolDescription::from_json_str(tool).unwrap();
    // Each union with a `$ref` alternative follows at most one step per definition per `$ref`.
    stored_with(&tool, arg, HashMap::new(), 6 * 2)
}

/// A union whose `$ref` alternatives lead to nodes of kinds no other alternative has is
/// kind-disjoint: over an array, it stores no choice, and the `$ref`s below it are on a forced
/// path, so it stores no `$ref` result. The results are those of `main`, which tries the
/// alternatives in declared order.
#[test]
fn a_ref_alternative_takes_the_kind_of_its_definition() {
    let cases = [
        (
            r##"{"anyOf": [{"$ref": "#/$defs/I"}, {"type": "null"}]}"##,
            "[1, null, 3]",
            "[U0(I:Integer(1)), U1(Null), U0(I:Integer(3))]",
        ),
        (
            r##"{"anyOf": [{"$ref": "#/$defs/O"}, {"type": "null"}]}"##,
            r#"[{"k0": 1}, null, {"k0": 3}]"#,
            "[U0(O:{k0: Integer(1)}), U1(Null), U0(O:{k0: Integer(3)})]",
        ),
        (
            r##"{"anyOf": [{"type": "string"}, {"$ref": "#/$defs/O"}]}"##,
            r#"["s", {"k0": 2}, "t"]"#,
            r#"[U0(String("s")), U1(O:{k0: Integer(2)}), U0(String("t"))]"#,
        ),
        (
            r##"{"type": "object", "properties": {"m": {"anyOf": [{"$ref": "#/$defs/O"}, {"type": "null"}]}}}"##,
            r#"[{"m": {"k0": 1}}, {"m": null}, {}]"#,
            "[{m: U0(O:{k0: Integer(1)})}, {m: U1(Null)}, {}]",
        ),
        // A chain of definitions, `A` to `B` to an object.
        (
            r##"{"anyOf": [{"$ref": "#/$defs/A"}, {"type": "null"}]}"##,
            r#"[{"k0": 1}, null, {"k0": 2}]"#,
            "[U0(A:B:{k0: Integer(1)}), U1(Null), U0(A:B:{k0: Integer(2)})]",
        ),
    ];
    for (items, arg, want) in cases {
        let got = stored(&array_tool(KIND_DEFS, items), arg);
        assert_eq!(
            got.result.as_deref().ok(),
            Some(want),
            "{items}: {:?}",
            got.result
        );
        assert_eq!((got.stores.choices, got.stores.memo), (0, 0), "{items}");
    }
    // A value of the `$ref`'s kind that its definition refuses is refused, as on `main`.
    let got = stored(&array_tool(KIND_DEFS, cases[1].0), r#"[{"k0": "x"}]"#);
    assert_matches!(got.result, Err(ValidationError::InvalidValueForUnionType));
}

/// Two `$ref` alternatives to object definitions can walk the same object, so the union still
/// remembers its choice, and a second walk of the same item reuses both `$ref` results.
#[test]
fn a_union_of_two_object_refs_still_remembers_its_choice_and_results() {
    let one_of = r##"{"oneOf": [{"$ref": "#/$defs/O"}, {"$ref": "#/$defs/P"}]}"##;
    let tool = union_tool(
        KIND_DEFS,
        &format!(
            r#"[{{"type": "array", "prefixItems": [{one_of}, {{"type": "integer"}}], "items": false}},
                {{"type": "array", "prefixItems": [{one_of}, {{"type": "string"}}], "items": false}}]"#
        ),
    );
    let got = stored(&tool, r#"[{"b": "x"}, "s"]"#);
    assert_eq!(
        got.result.as_deref().ok(),
        Some(r#"U1((U1(P:{b: String("x")}), String("s")))"#),
        "{:?}",
        got.result
    );
    assert!(got.stores.choices > 0, "{:?}", got.stores);
    assert!(got.memo_hits > 0, "{:?}", got.stores);
}

/// The first accepted item may choose any index. Later items using this same schema can
/// choose another alternative and then return to the first one. A union stores its first
/// choice once and one entry for each item that chose differently.
#[test]
fn a_repeated_union_can_choose_different_alternatives() {
    let items = r##"{"oneOf": [{"$ref": "#/$defs/O"}, {"$ref": "#/$defs/P"}]}"##;
    let cases = [
        (
            r#"[{"b":"x"},{"k0":2},{"b":"y"}]"#,
            r#"[U1(P:{b: String("x")}), U0(O:{k0: Integer(2)}), U1(P:{b: String("y")})]"#,
        ),
        (
            r#"[{"k0":1},{"b":"x"},{"k0":2}]"#,
            r#"[U0(O:{k0: Integer(1)}), U1(P:{b: String("x")}), U0(O:{k0: Integer(2)})]"#,
        ),
    ];
    for (arg, want) in cases {
        let got = stored(&array_tool(KIND_DEFS, items), arg);
        assert_eq!(
            got.result.as_deref().ok(),
            Some(want),
            "{arg}: {:?}",
            got.result
        );
        // The first choice, and the one item that chose the other alternative.
        assert_eq!(got.stores.choices, 2, "{arg}");
    }
}

/// When every item of an array chooses the same alternative, the union stores one choice for
/// the whole array.
#[test]
fn a_union_whose_items_all_choose_one_alternative_stores_one_choice() {
    let items = r##"{"oneOf": [{"$ref": "#/$defs/O"}, {"$ref": "#/$defs/P"}]}"##;
    let got = stored(
        &array_tool(KIND_DEFS, items),
        r#"[{"k0":1},{"k0":2},{"k0":3}]"#,
    );
    assert_eq!(
        got.result.as_deref().ok(),
        Some("[U0(O:{k0: Integer(1)}), U0(O:{k0: Integer(2)}), U0(O:{k0: Integer(3)})]"),
        "{:?}",
        got.result
    );
    assert_eq!(got.stores.choices, 1);
}

/// A `$ref` to a union definition can accept any kind, so the union above it stays branching:
/// it remembers its choice, and accepts what the definition's second alternative accepts.
#[test]
fn a_ref_to_a_union_definition_keeps_the_union_branching() {
    let tool = union_tool(KIND_DEFS, r##"[{"$ref": "#/$defs/U"}, {"type": "null"}]"##);
    for (arg, want) in [
        (r#""s""#, r#"U0(U:U1(String("s")))"#),
        ("5", "U0(U:U0(Integer(5)))"),
        ("null", "U1(Null)"),
    ] {
        let got = stored(&tool, arg);
        assert_eq!(
            got.result.as_deref().ok(),
            Some(want),
            "{arg}: {:?}",
            got.result
        );
        assert!(got.stores.choices > 0, "{arg}: {:?}", got.stores);
    }
}

/// A cycle of `$ref`s across scopes, `A` (the tool's) to `B` (the caller's) and back, cannot be
/// classified: the classification stops after as many steps as there are definitions, the union
/// stays branching, and the call returns `RecursiveReference` where `main` overflows its stack.
#[test]
fn a_ref_cycle_across_scopes_stops_its_classification() {
    let tool = ToolDescription::from_json_str(&union_tool(
        r##"{"A": {"$ref": "#/$defs/B"}}"##,
        r##"[{"$ref": "#/$defs/A"}, {"type": "null"}]"##,
    ))
    .unwrap();
    for arg in ["null", "5"] {
        let caller = caller_defs(r##"{"B": {"$ref": "#/$defs/A"}}"##);
        // Two definitions, one `$ref` alternative: at most two steps.
        let got = stored_with(&tool, arg, caller, 2);
        assert_matches!(
            &got.result,
            Err(ValidationError::RecursiveReference(e)) if e.name() == "A",
            "{arg}"
        );
        assert_eq!(got.stores.steps, 2, "{arg}");
    }
}

/// A `$ref` to a definition the call does not have can accept any kind: the union tries it in
/// declared order and goes on to the next alternative, as before.
#[test]
fn a_ref_to_a_missing_definition_is_tried_in_order() {
    let tool = union_tool("{}", r##"[{"$ref": "#/$defs/M"}, {"type": "null"}]"##);
    let got = stored(&tool, "null");
    assert_eq!(
        got.result.as_deref().ok(),
        Some("U1(Null)"),
        "{:?}",
        got.result
    );
    assert_matches!(
        stored(&tool, "5").result,
        Err(ValidationError::InvalidValueForUnionType)
    );
}

/// The kinds depend on the call's definitions: one description validated twice, with a caller's
/// `X` that is an object and then a union. The union is in the parameter's own type, so it has
/// the same address in both calls.
#[test]
fn the_kinds_of_a_union_are_worked_out_again_for_each_call() {
    let tool = ToolDescription::from_json_str(&union_tool(
        "{}",
        r##"[{"$ref": "#/$defs/X"}, {"type": "null"}]"##,
    ))
    .unwrap();
    let object =
        caller_defs(r#"{"X": {"type": "object", "properties": {"k0": {"type": "integer"}}}}"#);
    let got = stored_with(&tool, r#"{"k0": 1}"#, object, 2);
    assert_eq!(
        got.result.as_deref().ok(),
        Some("U0(X:{k0: Integer(1)})"),
        "{:?}",
        got.result
    );
    assert_eq!(got.stores.choices, 0);
    let union = caller_defs(r#"{"X": {"anyOf": [{"type": "integer"}, {"type": "string"}]}}"#);
    let got = stored_with(&tool, r#""s""#, union, 2);
    assert_eq!(
        got.result.as_deref().ok(),
        Some(r#"U0(X:U1(String("s")))"#),
        "{:?}",
        got.result
    );
    assert!(got.stores.choices > 0, "{:?}", got.stores);
}

/// Every arm of the kind table: a union of a type with an alternative of another kind accepts a
/// valid value of that type, in either order, with `main`'s typed value.
#[test]
fn each_arm_of_the_kind_table_accepts_its_values_in_a_union() {
    let cases = [
        (r#"{"type": "boolean"}"#, "true", "Bool(true)"),
        (r#"{"type": "integer"}"#, "5", "Integer(5)"),
        (r#"{"type": "float"}"#, "1", "Float(1.0)"),
        (r#"{"type": "number"}"#, "1.5", r#"Number(Number("1.5"))"#),
        (r#"{"type": "string"}"#, r#""s""#, r#"String("s")"#),
        (
            r#"{"type": "string", "format": "decimal"}"#,
            r#""1.25""#,
            r#"Decimal("1.25")"#,
        ),
        (
            r#"{"type": "string", "format": "date"}"#,
            r#""2024-01-02""#,
            r#"Datetime("2024-01-02")"#,
        ),
        (
            r#"{"type": "string", "format": "date-time"}"#,
            r#""2024-01-02T03:04:05Z""#,
            r#"Datetime("2024-01-02T03:04:05Z")"#,
        ),
        (
            r#"{"type": "string", "format": "duration"}"#,
            r#""P1D""#,
            r#"Duration("P1D")"#,
        ),
        (
            r#"{"type": "string", "format": "ipv4"}"#,
            r#""10.0.0.1""#,
            r#"IpAddr("10.0.0.1")"#,
        ),
        (
            r#"{"type": "string", "enum": ["a", "b"]}"#,
            r#""a""#,
            r#"Enum("a")"#,
        ),
        (
            r#"{"type": "array", "items": {"type": "integer"}}"#,
            "[1]",
            "[Integer(1)]",
        ),
        (
            r#"{"type": "array", "prefixItems": [{"type": "integer"}], "items": false}"#,
            "[1]",
            "(Integer(1))",
        ),
        (
            r#"{"type": "object", "properties": {"a": {"type": "integer"}}}"#,
            r#"{"a": 1}"#,
            "{a: Integer(1)}",
        ),
    ];
    let null = r#"{"type": "null"}"#;
    for (ty, arg, want) in cases {
        for (alternatives, index) in [
            (format!("[{ty}, {null}]"), 0),
            (format!("[{null}, {ty}]"), 1),
        ] {
            let got = stored(&union_tool("{}", &alternatives), arg);
            assert_eq!(
                got.result.as_deref().ok(),
                Some(format!("U{index}({want})").as_str()),
                "{alternatives}: {:?}",
                got.result
            );
        }
    }
    // Null, with an alternative of another kind.
    let got = stored(
        &union_tool("{}", r#"[{"type": "null"}, {"type": "integer"}]"#),
        "null",
    );
    assert_eq!(
        got.result.as_deref().ok(),
        Some("U0(Null)"),
        "{:?}",
        got.result
    );
}

/// A branching point ends with its parameter: after a union whose alternatives can walk one
/// value, and after a parameter name declared twice, the next parameter's `$ref`s are on a forced
/// path and store no result.
#[test]
fn a_branching_point_is_undone_for_the_next_parameter() {
    let tool = ToolDescription::from_json_str(&format!(
        r##"{{"name": "t", "$defs": {KIND_DEFS}, "inputSchema": {{"type": "object", "properties": {{
            "a": {{"anyOf": [{{"type": "integer"}}, {{"type": "number"}}]}},
            "b": {{"type": "array", "items": {{"$ref": "#/$defs/O"}}}}}}}}}}"##
    ))
    .unwrap();
    let input = Input::from_json_str(
        r#"{"params": {"name": "t", "arguments": {"a": 1, "b": [{"k0": 1}, {"k0": 2}]}}}"#,
    )
    .unwrap();
    let _ = visits::take_stores();
    let result = tool.validate_input(&input, HashMap::new());
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(visits::take_stores().memo, 0);

    let object = PropertyType::Object {
        properties: vec![Property::new(
            SmolStr::new("k0"),
            true,
            PropertyType::Integer,
            None,
        )],
        additional_properties: None,
    };
    let defs = HashMap::from([(
        SmolStr::new("O"),
        PropertyTypeDef::new(SmolStr::new("O"), object, None),
    )]);
    let items = PropertyType::Array {
        element_ty: Box::new(PropertyType::Ref {
            name: SmolStr::new("O"),
        }),
    };
    let params = vec![
        Property::new(SmolStr::new("p"), true, PropertyType::Integer, None),
        Property::new(SmolStr::new("p"), true, PropertyType::Number, None),
        Property::new(SmolStr::new("q"), true, items, None),
    ];
    let tool = ToolDescription::new(
        SmolStr::new("t"),
        Parameters::new(params, HashMap::new()),
        Parameters::new(Vec::new(), HashMap::new()),
        defs,
        None,
    );
    let input = Input::from_json_str(
        r#"{"params": {"name": "t", "arguments": {"p": 1, "q": [{"k0": 1}, {"k0": 2}]}}}"#,
    )
    .unwrap();
    let _ = visits::take_stores();
    let result = tool.validate_input(&input, HashMap::new());
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(visits::take_stores().memo, 0);
}

/// A `$ref` with value keywords beside it, and a `$ref` to a definition with value keywords, take
/// the kind of the node their definitions lead to, as a plain `$ref` does: over an array, the
/// union stores no choice and no `$ref` result, and the keywords still apply.
#[test]
fn a_ref_with_value_keywords_takes_the_kind_of_its_definition() {
    let defs = r##"{
        "O": {"type": "object", "properties": {"k0": {"type": "integer"}}},
        "L": {"type": "array", "items": {"type": "integer"}},
        "C": {"type": "object", "properties": {"k0": {"type": "integer"}}, "const": {"k0": 1}},
        "M": {"type": "array", "items": {"type": "integer"}, "minItems": 1},
        "D": {"$ref": "#/$defs/O", "const": {"k0": 1}}
    }"##;
    let cases = [
        (
            r##"{"anyOf": [{"$ref": "#/$defs/O", "const": {"k0": 1}}, {"type": "null"}]}"##,
            r#"[{"k0": 1}, null, {"k0": 1}]"#,
            "[U0(O:{k0: Integer(1)}), U1(Null), U0(O:{k0: Integer(1)})]",
            r#"[{"k0": 2}]"#,
        ),
        (
            r##"{"anyOf": [{"$ref": "#/$defs/L", "minItems": 1}, {"type": "null"}]}"##,
            "[[1], null, [2]]",
            "[U0(L:[Integer(1)]), U1(Null), U0(L:[Integer(2)])]",
            "[[]]",
        ),
        (
            r##"{"anyOf": [{"$ref": "#/$defs/C"}, {"type": "null"}]}"##,
            r#"[{"k0": 1}, null, {"k0": 1}]"#,
            "[U0(C:{k0: Integer(1)}), U1(Null), U0(C:{k0: Integer(1)})]",
            r#"[{"k0": 2}]"#,
        ),
        (
            r##"{"anyOf": [{"$ref": "#/$defs/M"}, {"type": "null"}]}"##,
            "[[1], null, [2]]",
            "[U0(M:[Integer(1)]), U1(Null), U0(M:[Integer(2)])]",
            "[[]]",
        ),
        (
            r##"{"anyOf": [{"$ref": "#/$defs/D"}, {"type": "null"}]}"##,
            r#"[{"k0": 1}, null, {"k0": 1}]"#,
            "[U0(D:O:{k0: Integer(1)}), U1(Null), U0(D:O:{k0: Integer(1)})]",
            r#"[{"k0": 2}]"#,
        ),
    ];
    for (items, arg, want, refused) in cases {
        let tool = array_tool(defs, items);
        let got = stored(&tool, arg);
        assert_eq!(
            got.result.as_deref().ok(),
            Some(want),
            "{items}: {:?}",
            got.result
        );
        assert_eq!((got.stores.choices, got.stores.memo), (0, 0), "{items}");
        assert_matches!(
            stored(&tool, refused).result,
            Err(ValidationError::InvalidValueForUnionType),
            "{items}"
        );
    }
}
#[test]
fn repeated_ref_resolves_its_name_once() {
    let defs = caller_defs(r#"{"B":{"type":"boolean"}}"#);
    let schema = CheckedType::Array {
        element: Box::new(CheckedType::Ref { name: "B".into() }),
        prefix: Vec::new(),
    };
    let input = Value::Array(vec![
        Value::Bool(true),
        Value::Bool(false),
        Value::Bool(true),
    ]);
    let mut walk = super::Walk::new(&defs, crate::data::scratch::Ordinary);
    walk.accepts(&schema, &input).unwrap();
    assert_eq!(
        (
            walk.fast.resolver_calls,
            walk.fast.cache_hits,
            walk.fast.definition_reads
        ),
        (3, 2, 1)
    );
    assert_eq!(
        shape(&walk.build(&schema, &input).unwrap()),
        "[B:Bool(true), B:Bool(false), B:Bool(true)]"
    );
    assert_eq!(
        (
            walk.fast.resolver_calls,
            walk.fast.cache_hits,
            walk.fast.definition_reads
        ),
        (6, 5, 1)
    );
}

#[test]
fn ref_cache_obeys_site_and_call_scope() {
    let sites = ["X", "X", "Y", "Missing"].map(|name| CheckedType::Ref { name: name.into() });
    let defs = caller_defs(r#"{"X":{"type":"boolean"},"Y":{"type":"string"}}"#);
    let boolean = Value::Bool(true);
    let string = Value::String("v".into());
    let mut walk = super::Walk::new(&defs, crate::data::scratch::Ordinary);
    for (site, value, expected) in [
        (0, &boolean, "X:Bool(true)"),
        (1, &boolean, "X:Bool(true)"),
        (2, &string, "Y:String(\"v\")"),
        (0, &boolean, "X:Bool(true)"),
    ] {
        assert!(walk.accepts(&sites[site], value).is_ok());
        assert_eq!(shape(&walk.build(&sites[site], value).unwrap()), expected);
    }
    assert_eq!((walk.fast.definition_reads, walk.fast.cache_hits), (4, 4));
    assert!(
        matches!(walk.accepts(&sites[3], &boolean), Err(super::Failure::TypeName(n)) if n == "Missing")
    );
    assert_eq!(walk.fast.definition_reads, 5);
    let new_defs = caller_defs(r#"{"X":{"type":"string"}}"#);
    let mut next = super::Walk::new(&new_defs, crate::data::scratch::Ordinary);
    next.accepts(&sites[0], &string).unwrap();
    assert_eq!(
        shape(&next.build(&sites[0], &string).unwrap()),
        "X:String(\"v\")"
    );
    assert_eq!((next.fast.definition_reads, next.fast.cache_hits), (1, 1));
}

fn singleton_object(required: bool, additional: bool) -> PropertyType {
    PropertyType::Object {
        properties: vec![Property::new(
            "a".into(),
            required,
            PropertyType::Bool,
            None,
        )],
        additional_properties: additional.then(|| Box::new(PropertyType::String)),
    }
}

#[test]
fn one_declared_member_builds_the_same_object() {
    for required in [false, true] {
        for additional in [false, true] {
            for referenced in [false, true] {
                let obj = singleton_object(required, additional);
                let defs = HashMap::from([(
                    "O".into(),
                    PropertyTypeDef::new("O".into(), obj.clone(), None),
                )]);
                let element_ty = if referenced {
                    PropertyType::Ref { name: "O".into() }
                } else {
                    obj
                };
                let schema = CheckedType::plain(&PropertyType::Array {
                    element_ty: Box::new(element_ty),
                });
                let input = Value::Array(
                    [false, true, false]
                        .map(|b| Value::Map(HashMap::from([("a".into(), Value::Bool(b))])))
                        .into(),
                );
                let mut walk = super::Walk::new(&defs, crate::data::scratch::Ordinary);
                walk.accepts(&schema, &input).unwrap();
                let TypedValue::Array(items) = walk.build(&schema, &input).unwrap() else {
                    panic!("expected array")
                };
                assert_eq!(items.len(), 3);
                for (item, expected) in items.into_iter().zip([false, true, false]) {
                    let item = if referenced {
                        let TypedValue::Ref { name, val } = item else {
                            panic!("expected ref")
                        };
                        assert_eq!(name, "O");
                        *val
                    } else {
                        item
                    };
                    let TypedValue::Object {
                        properties,
                        additional_properties,
                        declared_shape,
                    } = item
                    else {
                        panic!("expected object")
                    };
                    assert_eq!(properties.len(), 1);
                    assert!(
                        matches!(properties.get("a"),Some(TypedValue::Bool(b)) if *b == expected)
                    );
                    assert!(additional_properties.is_empty());
                    assert!(!declared_shape.properties_empty());
                    assert_eq!(declared_shape.has_additional_properties, additional);
                }
                assert_eq!(
                    (
                        walk.fast.accepts_singleton,
                        walk.fast.builds_singleton,
                        walk.fast.declared_lookups
                    ),
                    (3, 3, 0)
                );
            }
        }
    }
    let defs = HashMap::new();
    let schema = CheckedType::plain(&singleton_object(true, false));
    let input = Value::Map(HashMap::from([("a".into(), Value::Null)]));
    let mut walk = super::Walk::new(&defs, crate::data::scratch::Ordinary);
    assert!(matches!(
        walk.accepts(&schema, &input),
        Err(super::Failure::Type)
    ));
    assert_eq!(
        (
            walk.fast.accepts_singleton,
            walk.fast.builds_singleton,
            walk.fast.declared_lookups
        ),
        (1, 0, 0)
    );
    let defs = caller_defs(
        r#"{"O": {"type": "object", "properties": {"a": {"type": "integer", "minimum": 5}}, "const": {"a": 7}}}"#,
    );
    let schema = &defs["O"].checked;
    let member = |arg: &str| {
        let input = Input::from_json_str(&call(arg)).unwrap();
        let (_, value) = input.get_args().find(|(name, _)| *name == "p").unwrap();
        value.to_owned()
    };
    let (low, other, seven) = (
        member(r#"{"a": 1}"#),
        member(r#"{"a": 6}"#),
        member(r#"{"a": 7}"#),
    );
    let mut walk = super::Walk::new(&defs, crate::data::scratch::Ordinary);
    assert!(matches!(
        walk.accepts(schema, &low),
        Err(super::Failure::Constraint {
            keyword: "minimum",
            value: Value::Number(_)
        })
    ));
    assert!(matches!(
        walk.accepts(schema, &other),
        Err(super::Failure::Constraint {
            keyword: "const",
            value: Value::Map(_)
        })
    ));
    walk.accepts(schema, &seven).unwrap();
    assert_eq!(
        shape(&walk.build(schema, &seven).unwrap()),
        "{a: Integer(7)}"
    );
    assert_eq!(
        (
            walk.fast.accepts_singleton,
            walk.fast.builds_singleton,
            walk.fast.declared_lookups
        ),
        (3, 1, 0)
    );
}

#[test]
fn object_misses_use_declared_order() {
    let defs = HashMap::new();
    let mut duplicate = singleton_object(false, false);
    if let PropertyType::Object { properties, .. } = &mut duplicate {
        properties.push(Property::new("a".into(), true, PropertyType::Bool, None));
    }
    let duplicate = CheckedType::plain(&duplicate);
    let empty = CheckedType::plain(&PropertyType::Object {
        properties: vec![],
        additional_properties: None,
    });
    let required = CheckedType::plain(&singleton_object(true, false));
    let optional = CheckedType::plain(&singleton_object(false, true));
    let extra = Value::Map(HashMap::from([("x".into(), Value::String("v".into()))]));
    let a = Value::Map(HashMap::from([("a".into(), Value::Bool(true))]));
    let none = Value::Map(HashMap::new());
    let mut walk = super::Walk::new(&defs, crate::data::scratch::Ordinary);
    assert!(
        matches!(walk.accepts(&required,&extra),Err(super::Failure::MissingRequired(n)) if n=="a")
    );
    assert!(
        matches!(walk.accepts(&duplicate,&a),Err(super::Failure::MissingRequired(n)) if n=="a")
    );
    walk.accepts(&optional, &extra).unwrap();
    let TypedValue::Object {
        properties,
        additional_properties,
        declared_shape,
    } = walk.build(&optional, &extra).unwrap()
    else {
        panic!("expected object")
    };
    assert!(properties.is_empty());
    assert_eq!(additional_properties.len(), 1);
    assert!(matches!(additional_properties.get("x"),Some(TypedValue::String(s)) if s=="v"));
    assert!(declared_shape.has_additional_properties && !declared_shape.properties_empty());
    walk.accepts(&empty, &none).unwrap();
    let TypedValue::Object {
        properties,
        additional_properties,
        declared_shape,
    } = walk.build(&empty, &none).unwrap()
    else {
        panic!("expected object")
    };
    assert!(properties.is_empty() && additional_properties.is_empty());
    assert!(declared_shape.properties_empty() && !declared_shape.has_additional_properties);
    assert_eq!(
        (
            walk.fast.accepts_singleton,
            walk.fast.builds_singleton,
            walk.fast.declared_lookups
        ),
        (0, 0, 6)
    );
    for _ in 0..64 {
        for keys in [&["z", "a"][..], &["z", "b", "a"][..]] {
            let members = keys
                .iter()
                .map(|k| (SmolStr::new(*k), Value::Bool(true)))
                .collect();
            let input = Value::Map(members);
            let mut fresh = super::Walk::new(&defs, crate::data::scratch::Ordinary);
            let first_extra = if keys.len() == 2 { "z" } else { "b" };
            assert!(
                matches!(fresh.accepts(&required,&input),Err(super::Failure::Unexpected(n)) if n==first_extra)
            );
            assert_eq!(
                (
                    fresh.fast.accepts_singleton,
                    fresh.fast.builds_singleton,
                    fresh.fast.declared_lookups
                ),
                (0, 0, 1)
            );
        }
    }
}

#[test]
fn large_capacity_singleton_uses_general_path() {
    let schema = CheckedType::plain(&singleton_object(true, false));
    let defs = HashMap::new();
    let mut members = HashMap::with_capacity(64);
    members.insert("a".into(), Value::Bool(true));
    assert!(members.capacity() > 8);
    let input = Value::Map(members);
    let mut walk = super::Walk::new(&defs, crate::data::scratch::Ordinary);
    walk.accepts(&schema, &input).unwrap();
    let TypedValue::Object {
        properties,
        additional_properties,
        declared_shape,
    } = walk.build(&schema, &input).unwrap()
    else {
        panic!("expected object")
    };
    assert_eq!(properties.len(), 1);
    assert!(matches!(properties.get("a"), Some(TypedValue::Bool(true))));
    assert!(additional_properties.is_empty());
    assert!(!declared_shape.properties_empty() && !declared_shape.has_additional_properties);
    assert_eq!(
        (
            walk.fast.accepts_singleton,
            walk.fast.builds_singleton,
            walk.fast.declared_lookups
        ),
        (0, 0, 2)
    );
    assert!(matches!(
        walk.accepts(&schema, &Value::Null),
        Err(super::Failure::Type)
    ));
    let none = Value::Map(HashMap::new());
    assert!(
        matches!(walk.accepts(&schema,&none),Err(super::Failure::MissingRequired(n)) if n=="a")
    );
}

#[cfg(all(
    target_arch = "x86_64",
    target_pointer_width = "64",
    target_os = "linux",
    target_env = "gnu"
))]
#[test]
fn ref_cache_fits_the_walk_allocation_budget() {
    use std::mem::{size_of, size_of_val};

    let defs = HashMap::new();
    let walk = super::Walk::new(&defs, crate::data::scratch::Ordinary);
    assert_eq!(size_of_val(&walk.last_def), size_of::<usize>());

    // The test build adds these three word-aligned fields. On this target they occupy whole
    // words with no inter-field padding. The release Walk was measured at 248 bytes with rustc
    // 1.99.1 on x86_64 GNU, a release build, which keeps the walk in glibc's 256-byte size class.
    // If this fails after a toolchain update, remeasure the release size and its allocator size
    // class before changing the bound.
    let instrumentation = size_of_val(&walk.fast)
        + size_of_val(&walk.choice_oracle)
        + size_of_val(&walk.entry_allocations);
    assert!(
        size_of_val(&walk) <= 248 + instrumentation,
        "instrumented Walk is {} bytes, including {} bytes of test fields",
        size_of_val(&walk),
        instrumentation
    );
}

#[test]
fn ref_cache_allocates_only_after_success() {
    let defs = caller_defs(r#"{"X":{"type":"boolean"}}"#);
    let parsed = Input::from_json_str(&call("[1,null,2]")).unwrap();
    let array = parsed.get_args().next().unwrap().1.to_owned();
    let schema = CheckedType::Array {
        element: Box::new(CheckedType::Union {
            types: vec![CheckedType::Integer, CheckedType::Null],
        }),
        prefix: Vec::new(),
    };
    let missing = CheckedType::Ref {
        name: "Missing".into(),
    };
    let known = CheckedType::Ref { name: "X".into() };
    let mut walk = super::Walk::new(&defs, crate::data::scratch::Ordinary);
    assert!(walk.last_def.is_none());
    assert_eq!(walk.entry_allocations, 0);
    assert!(walk.accepts(&schema, &array).is_ok());
    assert_eq!(
        shape(&walk.build(&schema, &array).unwrap()),
        "[U0(Integer(1)), U1(Null), U0(Integer(2))]"
    );
    assert!(walk.last_def.is_none());
    assert_eq!((walk.entry_allocations, walk.fast.definition_reads), (0, 0));
    assert!(
        matches!(walk.accepts(&missing,&Value::Bool(true)),Err(super::Failure::TypeName(n)) if n=="Missing")
    );
    assert!(walk.last_def.is_none());
    assert_eq!((walk.entry_allocations, walk.fast.definition_reads), (0, 1));
    assert!(walk.accepts(&known, &Value::Bool(true)).is_ok());
    assert_eq!(
        shape(&walk.build(&known, &Value::Bool(true)).unwrap()),
        "X:Bool(true)"
    );
    assert!(walk.last_def.is_some());
    assert_eq!((walk.entry_allocations, walk.fast.definition_reads), (1, 2));
}

#[test]
fn ref_cache_reuses_storage_and_scope() {
    let sites = ["X", "Y", "X", "Missing"].map(|name| CheckedType::Ref { name: name.into() });
    let boolean = Value::Bool(true);
    let string = Value::String("v".into());
    let defs = caller_defs(r#"{"X":{"type":"boolean"},"Y":{"type":"string"}}"#);
    let mut walk = super::Walk::new(&defs, crate::data::scratch::Ordinary);
    assert!(walk.last_def.is_none());
    for (index, value, expected, reads, hits) in [
        (0, &boolean, "X:Bool(true)", 1, 1),
        (0, &boolean, "X:Bool(true)", 1, 3),
        (1, &string, "Y:String(\"v\")", 2, 4),
        (2, &boolean, "X:Bool(true)", 3, 5),
        (0, &boolean, "X:Bool(true)", 4, 6),
    ] {
        assert!(walk.accepts(&sites[index], value).is_ok());
        assert_eq!(shape(&walk.build(&sites[index], value).unwrap()), expected);
        assert_eq!(
            (
                walk.entry_allocations,
                walk.fast.definition_reads,
                walk.fast.cache_hits
            ),
            (1, reads, hits)
        );
    }
    assert!(
        matches!(walk.accepts(&sites[3],&boolean),Err(super::Failure::TypeName(n)) if n=="Missing")
    );
    assert_eq!(
        shape(&walk.build(&sites[0], &boolean).unwrap()),
        "X:Bool(true)"
    );
    assert_eq!(
        (
            walk.entry_allocations,
            walk.fast.definition_reads,
            walk.fast.cache_hits
        ),
        (1, 5, 7)
    );
    let changed = caller_defs(r#"{"X":{"type":"string"}}"#);
    let mut next = super::Walk::new(&changed, crate::data::scratch::Ordinary);
    assert!(next.last_def.is_none());
    assert_eq!(next.entry_allocations, 0);
    assert!(next.accepts(&sites[0], &string).is_ok());
    assert_eq!(
        shape(&next.build(&sites[0], &string).unwrap()),
        "X:String(\"v\")"
    );
    assert_eq!(
        (
            next.entry_allocations,
            next.fast.definition_reads,
            next.fast.cache_hits
        ),
        (1, 1, 1)
    );
}

/// Duplicate declarations may be created by the Rust API even though an input object has
/// unique keys. Missing and type errors follow declaration order before sorted extra keys.
#[test]
fn small_calls_preserve_duplicate_declarations_and_first_errors() {
    let boolean =
        |name: &str, required| Property::new(name.into(), required, PropertyType::Bool, None);
    let validate = |properties: Vec<Property>, args: &str| {
        let tool = ToolDescription::new(
            "t".into(),
            Parameters::new(properties, HashMap::new()),
            Parameters::new(Vec::new(), HashMap::new()),
            HashMap::new(),
            None,
        );
        let json = format!(r#"{{"params":{{"name":"t","arguments":{args}}}}}"#);
        tool.validate_input(&Input::from_json_str(&json).unwrap(), HashMap::new())
    };
    for padding in [0, 8, 40] {
        let declarations = |mut props: Vec<Property>| {
            props.extend((0..padding).map(|i| boolean(&format!("optional_{i}"), false)));
            props
        };
        let dup = || declarations(vec![boolean("x", false), boolean("x", true)]);
        assert!(validate(dup(), r#"{"x":true}"#).is_ok());
        assert_eq!(
            validate(dup(), r#"{"b":true}"#).map_or_else(|e| e.to_string(), |_| "accepted".into()),
            ValidationError::missing_required_property("x".into()).to_string()
        );
        // Two accepted declarations and two supplied keys must still report the extra key.
        assert_eq!(
            validate(dup(), r#"{"x":true,"z":true}"#)
                .map_or_else(|e| e.to_string(), |_| "accepted".into()),
            ValidationError::unexpected_property("z").to_string()
        );
        assert_eq!(
            validate(dup(), r#"{"z":true,"x":true,"a":true}"#)
                .map_or_else(|e| e.to_string(), |_| "accepted".into()),
            ValidationError::unexpected_property("a").to_string()
        );
        let final_unknown = declarations(vec![
            boolean("x", true),
            Property::new("x".into(), false, PropertyType::Unknown, None),
        ]);
        let typed = validate(final_unknown, r#"{"x":true}"#).unwrap();
        assert!(matches!(
            typed.get_args().next(),
            Some(("x", TypedValue::Unknown(Value::Bool(true))))
        ));
        let types = declarations(vec![
            boolean("x", false),
            Property::new("x".into(), false, PropertyType::String, None),
        ]);
        assert_eq!(
            validate(types, r#"{"x":true,"extra":false}"#)
                .map_or_else(|e| e.to_string(), |_| "accepted".into()),
            ValidationError::InvalidValueForType.to_string()
        );
        assert_eq!(
            validate(
                declarations(vec![boolean("z", true), boolean("a", true)]),
                r#"{"extra":false}"#
            )
            .map_or_else(|e| e.to_string(), |_| "accepted".into()),
            ValidationError::missing_required_property("z".into()).to_string()
        );
        assert!(validate(
            declarations(vec![boolean("x", false), boolean("x", false)]),
            "{}"
        )
        .is_ok());
        assert_eq!(
            validate(
                declarations(vec![boolean("x", false), boolean("y", false)]),
                r#"{"z":true,"a":false}"#
            )
            .map_or_else(|e| e.to_string(), |_| "accepted".into()),
            ValidationError::unexpected_property("a").to_string()
        );
    }
}
