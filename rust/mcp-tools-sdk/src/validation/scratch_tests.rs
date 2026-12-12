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

//! Tests of the general scratch route against the ordinary route, and of its tables' cleanup.

use crate::data::{Input, Output, TypedValue, ValidationScratch, Value};
use crate::description::ServerDescription;
use std::cell::Cell;
use std::fmt::Write;

/// What a logged table's cleanups did, counted in test builds.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct LoggedStats {
    pub(super) overflow_wipes: usize,
    pub(super) budget_wipes: usize,
    pub(super) removals: usize,
    pub(super) recoveries: usize,
}

impl LoggedStats {
    pub(super) fn wiped(&mut self, overflow: bool) {
        if overflow {
            self.overflow_wipes += 1;
        } else {
            self.budget_wipes += 1;
        }
    }

    pub(super) fn removed(&mut self) {
        self.removals += 1;
    }

    pub(super) fn recovered(&mut self) {
        self.recoveries += 1;
    }
}

thread_local! {
    static REACHED: Cell<u64> = const { Cell::new(0) };
    static PANIC_AT: Cell<Option<u64>> = const { Cell::new(None) };
    static MEMO_STORES: Cell<u64> = const { Cell::new(0) };
}

/// The payload of the one-shot test panic.
pub(super) const MARKER: &str = "scratch walk test panic";

/// Count a phase 1 visit, and raise the one-shot test panic when it is due.
pub(super) fn reached() {
    let count = REACHED.get() + 1;
    REACHED.set(count);
    if PANIC_AT.get() == Some(count) {
        PANIC_AT.set(None);
        std::panic::panic_any(MARKER);
    }
}

pub(super) fn stored_memo() {
    MEMO_STORES.set(MEMO_STORES.get() + 1);
}

/// Start counting visits and memo stores again, with the test panic at visit `panic_at`.
fn reset(panic_at: Option<u64>) {
    REACHED.set(0);
    MEMO_STORES.set(0);
    PANIC_AT.set(panic_at);
}

/// A typed value as text, with map entries in name order.
fn typed_text(out: &mut String, val: &TypedValue) {
    match val {
        TypedValue::Array(items) | TypedValue::Tuple(items) => {
            let tag = if matches!(val, TypedValue::Array(_)) {
                "A"
            } else {
                "T"
            };
            out.push_str(tag);
            out.push('[');
            for item in items {
                typed_text(out, item);
                out.push(',');
            }
            out.push(']');
        }
        TypedValue::Union { index, value } => {
            let _ = write!(out, "U{index}(");
            typed_text(out, value);
            out.push(')');
        }
        TypedValue::Ref { name, val } => {
            let _ = write!(out, "R{name}(");
            typed_text(out, val);
            out.push(')');
        }
        TypedValue::Object {
            properties,
            additional_properties,
            declared_shape,
        } => {
            let _ = write!(out, "O{declared_shape:?}{{");
            map_text(out, properties.iter());
            out.push('|');
            map_text(out, additional_properties.iter());
            out.push('}');
        }
        TypedValue::Unknown(raw) => {
            out.push('?');
            raw_text(out, raw);
        }
        other => {
            let _ = write!(out, "{other:?}");
        }
    }
}

fn map_text<'a>(
    out: &mut String,
    entries: impl Iterator<Item = (&'a smol_str::SmolStr, &'a TypedValue)>,
) {
    let mut entries: Vec<_> = entries.collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    for (name, value) in entries {
        let _ = write!(out, "{name}:");
        typed_text(out, value);
        out.push(',');
    }
}

fn raw_text(out: &mut String, raw: &Value) {
    match raw {
        Value::Array(items) => {
            out.push('[');
            for item in items {
                raw_text(out, item);
                out.push(',');
            }
            out.push(']');
        }
        Value::Map(members) => {
            let mut members: Vec<_> = members.iter().collect();
            members.sort_by(|a, b| a.0.cmp(b.0));
            out.push('{');
            for (name, value) in members {
                let _ = write!(out, "{name}:");
                raw_text(out, value);
                out.push(',');
            }
            out.push('}');
        }
        Value::Number(number) => {
            let _ = write!(out, "N{}", number.as_str());
        }
        other => {
            let _ = write!(out, "{other:?}");
        }
    }
}

fn result_text<'a>(
    result: Result<impl Iterator<Item = (&'a str, &'a TypedValue)>, &crate::err::ValidationError>,
) -> String {
    let mut out = String::new();
    match result {
        Ok(entries) => {
            let mut entries: Vec<_> = entries.collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            for (name, value) in entries {
                let _ = write!(out, "{name}=");
                typed_text(&mut out, value);
                out.push(';');
            }
        }
        Err(error) => {
            let _ = write!(out, "error {error:?}");
        }
    }
    out
}

/// One tool `t` whose definitions are the server's (merged into each call's definitions) or the
/// tool's own (borrowed by each call).
fn server(defs: &str, schema: &str, on_server: bool) -> ServerDescription {
    let tool = |defs: &str| {
        format!(r#"{{"name":"t","inputSchema":{schema},"outputSchema":{schema}{defs}}}"#)
    };
    let json = if on_server {
        format!(r#"{{"result":{{"tools":[{}],"$defs":{defs}}}}}"#, tool(""))
    } else {
        format!("[{}]", tool(&format!(r#","$defs":{defs}"#)))
    };
    ServerDescription::from_json_str(&json).unwrap()
}

fn call(args: &str) -> Input {
    Input::from_json_str(&format!(
        r#"{{"params":{{"name":"t","arguments":{args}}}}}"#
    ))
    .unwrap()
}

fn result(args: &str) -> Output {
    Output::from_json_str(&format!(r#"{{"result":{{"structuredContent":{args}}}}}"#)).unwrap()
}

/// The scratch route's input and output results for `args`, as text, with the ordinary route's.
fn both(
    server: &ServerDescription,
    scratch: &mut ValidationScratch,
    args: &str,
) -> (String, String) {
    let input = call(args);
    let output = result(args);
    let ordinary = server.validate_input(&input);
    let ordinary_text = result_text(ordinary.as_ref().map(|t| t.get_args()));
    let scratched = server.validate_input_with(&input, scratch);
    let scratch_text = result_text(scratched.as_ref().map(|t| t.get_args()));
    if let Ok(typed) = scratched {
        scratch.recycle(typed);
    }
    let ordinary_out = server.validate_output("t", &output);
    let ordinary_out_text = result_text(ordinary_out.as_ref().map(|t| t.get_results()));
    let scratched_out = server.validate_output_with("t", &output, scratch);
    let scratch_out_text = result_text(scratched_out.as_ref().map(|t| t.get_results()));
    if let Ok(typed) = scratched_out {
        scratch.recycle_output(typed);
    }
    (
        format!("{ordinary_text} / {ordinary_out_text}"),
        format!("{scratch_text} / {scratch_out_text}"),
    )
}

/// Cases with unions that remember their choices, `$ref`s below them (so the memo is used),
/// cached failures, fatal cycles, unknown values, number text, additional members and errors.
const DEFS: &str = r##"{
    "O": {"type": "object", "properties": {"k0": {"type": "integer"}}, "required": ["k0"]},
    "P": {"type": "object", "properties": {"k1": {"type": "string"}}, "required": ["k1"]},
    "N": {"type": "object", "properties": {"a": {"$ref": "#/$defs/N"}, "n": {"type": "number"}}},
    "T": {"anyOf": [{"$ref": "#/$defs/T"}, {"type": "integer"}]},
    "L": {"type": "array", "items": {"anyOf": [{"$ref": "#/$defs/O"}, {"$ref": "#/$defs/P"}]}}
}"##;

const SCHEMA: &str = r##"{"type": "object", "properties": {
    "u": {"anyOf": [{"$ref": "#/$defs/O"}, {"$ref": "#/$defs/P"}]},
    "l": {"$ref": "#/$defs/L"},
    "n": {"$ref": "#/$defs/N"},
    "t": {"$ref": "#/$defs/T"},
    "x": {},
    "m": {"type": "object", "properties": {"z": {"type": "boolean"}}, "additionalProperties": {"type": "number"}},
    "s": {"anyOf": [{"type": "integer"}, {"type": "number"}, {"type": "string"}]},
    "d": {"type": "string", "format": "date"}
}}"##;

const ARGS: &[&str] = &[
    r#"{}"#,
    r#"{"u": {"k0": 1}}"#,
    r#"{"u": {"k1": "a"}}"#,
    r#"{"u": {"k0": "a"}}"#,
    r#"{"u": {"k2": 1}}"#,
    r#"{"l": [{"k0": 1}, {"k1": "a"}, {"k0": 2}, {"k1": "b"}]}"#,
    r#"{"l": [{"k0": 1}, {"k1": 3}]}"#,
    r#"{"n": {"a": {"a": {"n": 1.50e3}}, "n": -0.0}}"#,
    r#"{"n": {"a": {"a": {"q": 1}}}}"#,
    r#"{"t": 5}"#,
    r#"{"x": {"b": [1, "two", null, {"c": 3.0}], "a": true}}"#,
    r#"{"m": {"z": true, "b": 2, "a": 1, "c": 1e400}}"#,
    r#"{"m": {"z": 1}}"#,
    r#"{"s": 1}"#,
    r#"{"s": 1.5}"#,
    r#"{"s": "1"}"#,
    r#"{"s": 99999999999999999999}"#,
    r#"{"zz": 1, "aa": 2}"#,
    r#"{"d": "2024-02-30"}"#,
];

#[test]
fn scratch_results_and_errors_equal_the_ordinary_route() {
    for on_server in [false, true] {
        let server = server(DEFS, SCHEMA, on_server);
        let mut scratch = ValidationScratch::default();
        for round in 0..3 {
            for args in ARGS {
                let (ordinary, scratched) = both(&server, &mut scratch, args);
                assert_eq!(scratched, ordinary, "round {round}, args {args}");
                assert_clean(&scratch);
            }
        }
        // A fresh scratch gives the same text as a reused one.
        for args in ARGS {
            let (ordinary, scratched) = both(&server, &mut ValidationScratch::default(), args);
            assert_eq!(scratched, ordinary, "fresh scratch, args {args}");
        }
    }
}

#[test]
fn the_memo_is_used_below_a_union_and_emptied_after_each_call() {
    let server = server(DEFS, SCHEMA, false);
    let mut scratch = ValidationScratch::default();
    let input = call(r#"{"l": [{"k0": 1}, {"k1": "a"}, {"k0": 2}, {"k1": "b"}]}"#);
    for _ in 0..3 {
        reset(None);
        let typed = server.validate_input_with(&input, &mut scratch).unwrap();
        assert_eq!(
            MEMO_STORES.get(),
            6,
            "two pairs for each P item, one for each O item"
        );
        scratch.recycle(typed);
        assert_clean(&scratch);
    }
}

#[test]
fn errors_and_unknown_tools_leave_the_tables_empty() {
    let server = server(DEFS, SCHEMA, false);
    let mut scratch = ValidationScratch::default();
    let bad = call(r#"{"l": [{"k0": 1}, {"k1": 3}]}"#);
    assert!(server.validate_input_with(&bad, &mut scratch).is_err());
    assert_clean(&scratch);
    let unknown = Input::from_json_str(r#"{"params":{"name":"nope","arguments":{}}}"#).unwrap();
    assert!(server.validate_input_with(&unknown, &mut scratch).is_err());
    assert_clean(&scratch);
    assert!(server
        .validate_output_with("nope", &result("{}"), &mut scratch)
        .is_err());
    assert_clean(&scratch);
}

#[test]
fn a_caught_panic_mid_walk_leaves_the_tables_empty() {
    let server = server(DEFS, SCHEMA, false);
    let mut scratch = ValidationScratch::default();
    let input =
        call(r#"{"l": [{"k0": 1}, {"k1": "a"}, {"k0": 2}, {"k1": "b"}], "n": {"a": {"a": {}}}}"#);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    for at in 1..40 {
        reset(Some(at));
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            server.validate_input_with(&input, &mut scratch).map(|_| ())
        }));
        if let Err(payload) = caught {
            assert_eq!(payload.downcast_ref::<&str>(), Some(&MARKER));
        }
        reset(None);
        assert_clean(&scratch);
        let (ordinary, scratched) = both(&server, &mut scratch, r#"{"u": {"k0": "a"}}"#);
        assert_eq!(scratched, ordinary, "after the panic at visit {at}");
    }
    std::panic::set_hook(previous);
}

/// Every table of the scratch's workspace is empty.
fn assert_clean(scratch: &ValidationScratch) {
    let Some(work) = scratch.workspace_for_tests() else {
        return;
    };
    assert!(work.memo.map.is_empty());
    assert_eq!((work.memo.logged, work.memo.overflow), (0, false));
    assert!(work.slots.is_empty());
    assert!(work.choices.map.is_empty());
    assert!(work.others.map.is_empty());
    assert!(work.kinds.map.is_empty());
    assert!(work.in_progress.is_empty());
    assert!(work.present.is_empty());
    assert!(work.order.is_empty());
    assert!(work.pending.is_empty());
}
