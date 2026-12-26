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

use super::{AddrBuild, DefId, Logged, NodeId, SiteId, Slot, Workspace};
use crate::data::{Input, Output, TypedValue, ValidationScratch, Value};
use crate::description::ServerDescription;
use std::cell::Cell;
use std::collections::HashMap;
use std::fmt::Write;
use std::hash::BuildHasher;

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
    static BUILT: Cell<u64> = const { Cell::new(0) };
    static PANIC_AT_BUILD: Cell<Option<u64>> = const { Cell::new(None) };
    static MEMO_STORES: Cell<u64> = const { Cell::new(0) };
    static SUCCESS_HITS: Cell<u64> = const { Cell::new(0) };
    static FAILURE_HITS: Cell<u64> = const { Cell::new(0) };
    static INJECTED: Cell<Option<Live>> = const { Cell::new(None) };
    static ENTERED: Cell<Option<Live>> = const { Cell::new(None) };
    static LEAVING: Cell<Option<Live>> = const { Cell::new(None) };
    static SEED_AT_EXIT: Cell<bool> = const { Cell::new(false) };
}

/// The payload of the one-shot test panic.
pub(super) const MARKER: &str = "scratch walk test panic";

/// What a workspace holds for the current call: live entries, logged keys and overflow flags.
/// Retained storage and the counters `C`, `H` and `E` are not part of it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Live {
    pending: usize,
    memo: usize,
    slots: usize,
    choices: usize,
    others: usize,
    kinds: usize,
    in_progress: usize,
    present: usize,
    order: usize,
    logged: [usize; 4],
    overflow: [bool; 4],
}

fn live(work: &Workspace) -> Live {
    Live {
        pending: work.pending.len(),
        memo: work.memo.map.len(),
        slots: work.slots.len(),
        choices: work.choices.map.len(),
        others: work.others.map.len(),
        kinds: work.kinds.map.len(),
        in_progress: work.in_progress.len(),
        present: work.present.len(),
        order: work.order.len(),
        logged: [
            work.memo.logged,
            work.choices.logged,
            work.others.logged,
            work.kinds.logged,
        ],
        overflow: [
            work.memo.overflow,
            work.choices.overflow,
            work.others.overflow,
            work.kinds.overflow,
        ],
    }
}

/// The capacity of every store's storage.
fn backing(work: &Workspace) -> [usize; 9] {
    [
        work.pending.capacity(),
        work.memo.map.capacity(),
        work.slots.capacity(),
        work.choices.map.capacity(),
        work.others.map.capacity(),
        work.kinds.map.capacity(),
        work.in_progress.capacity(),
        work.present.capacity(),
        work.order.capacity(),
    ]
}

/// Put one inert entry in every store, as its own bookkeeping would: keys at addresses no real
/// node or definition can have, logged where the store logs, and every overflow flag set.
pub(crate) fn seed(work: &mut Workspace) {
    work.pending.push(TypedValue::Null);
    work.memo.insert((DefId(1), NodeId(1)), 1);
    work.slots.push(Slot::Missing("seeded".into()));
    work.choices.insert(SiteId(1), 1);
    work.others.insert((SiteId(1), NodeId(1)), 1);
    work.kinds.insert(SiteId(1), None);
    work.in_progress.insert((DefId(1), NodeId(1)));
    work.present.push(usize::MAX);
    work.order.push("seeded".into());
    work.memo.overflow = true;
    work.choices.overflow = true;
    work.others.overflow = true;
    work.kinds.overflow = true;
}

/// Install, once for the whole test process, a panic hook that is silent for the test panic and
/// passes every other panic to the hook that was there before, so other tests' failures still
/// print while tests run in parallel.
fn quiet_test_panics() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if info.payload().downcast_ref::<&str>() != Some(&MARKER) {
                previous(info);
            }
        }));
    });
}

/// Count a phase 1 visit, and raise the one-shot test panic when it is due, after noting what the
/// workspace held at that moment.
pub(super) fn reached(work: &Workspace) {
    let count = REACHED.get() + 1;
    REACHED.set(count);
    if PANIC_AT.get() == Some(count) {
        PANIC_AT.set(None);
        INJECTED.set(Some(live(work)));
        std::panic::panic_any(MARKER);
    }
}

/// Count a phase 2 visit, and raise the one-shot test panic when it is due.
pub(super) fn building(work: &Workspace) {
    let count = BUILT.get() + 1;
    BUILT.set(count);
    if PANIC_AT_BUILD.get() == Some(count) {
        PANIC_AT_BUILD.set(None);
        INJECTED.set(Some(live(work)));
        std::panic::panic_any(MARKER);
    }
}

pub(super) fn stored_memo() {
    MEMO_STORES.set(MEMO_STORES.get() + 1);
}

/// A memo hit, with its stored value: 0 for a success, else the one-based failure slot.
pub(super) fn recalled(value: usize) {
    if value == 0 {
        SUCCESS_HITS.set(SUCCESS_HITS.get() + 1);
    } else {
        FAILURE_HITS.set(FAILURE_HITS.get() + 1);
    }
}

/// A public scratch validation has just emptied its workspace, before its tool lookup.
pub(crate) fn entered(work: Option<&Workspace>) {
    ENTERED.set(Some(work.map(live).unwrap_or_default()));
}

/// A public scratch validation is about to empty its workspace on its way out. Notes what the
/// workspace holds, and seeds it once when a test asks, so that the exit's own cleanup is tested
/// on routes that leave the tables empty.
pub(crate) fn leaving(work: Option<&mut Workspace>) {
    let Some(work) = work else {
        LEAVING.set(Some(Live::default()));
        return;
    };
    LEAVING.set(Some(live(work)));
    if SEED_AT_EXIT.replace(false) {
        seed(work);
    }
}

/// Start counting visits and memo stores again, with the test panic at visit `panic_at`.
fn reset(panic_at: Option<u64>) {
    REACHED.set(0);
    BUILT.set(0);
    MEMO_STORES.set(0);
    SUCCESS_HITS.set(0);
    FAILURE_HITS.set(0);
    PANIC_AT.set(panic_at);
    PANIC_AT_BUILD.set(None);
    INJECTED.set(None);
    ENTERED.set(None);
    LEAVING.set(None);
    SEED_AT_EXIT.set(false);
}

/// As [`reset`], with the test panic at the `panic_at`th phase 2 visit.
fn reset_build(panic_at: Option<u64>) {
    reset(None);
    PANIC_AT_BUILD.set(panic_at);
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
    "L": {"type": "array", "items": {"anyOf": [{"$ref": "#/$defs/O"}, {"$ref": "#/$defs/P"}]}},
    "W1": {"anyOf": [{"$ref": "#/$defs/O"}, {"type": "null"}]},
    "W2": {"anyOf": [{"$ref": "#/$defs/O"}, {"$ref": "#/$defs/P"}]}
}"##;

const SCHEMA: &str = r##"{"type": "object", "properties": {
    "u": {"anyOf": [{"$ref": "#/$defs/O"}, {"$ref": "#/$defs/P"}]},
    "l": {"$ref": "#/$defs/L"},
    "n": {"$ref": "#/$defs/N"},
    "t": {"$ref": "#/$defs/T"},
    "x": {},
    "m": {"type": "object", "properties": {"z": {"type": "boolean"}}, "additionalProperties": {"type": "number"}},
    "s": {"anyOf": [{"type": "integer"}, {"type": "number"}, {"type": "string"}]},
    "d": {"type": "string", "format": "date"},
    "w": {"anyOf": [{"$ref": "#/$defs/W1"}, {"$ref": "#/$defs/W2"}]},
    "c": {"type": "object", "properties": {"a": {"type": "integer"}, "b": {"type": "string"}},
        "additionalProperties": false}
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
    r#"{"w": {"k1": "a"}}"#,
    r#"{"w": {"k2": 1}}"#,
    r#"{"w": null}"#,
    // Two undeclared members: the first error names the smaller name, as decoded.
    r#"{"c": {"zz": 1, "yy": 2, "a": 1}}"#,
    r#"{"c": {"\u0079y": 2, "a\u0062": 1}}"#,
    // An escaped string: a format failure reports the decoded text.
    r#"{"d": "2024-02-3\u0030"}"#,
];

/// Value keywords: numeric bounds (exact, and out of range), lengths in Unicode scalar values,
/// item counts, unique items and `const` (equal numbers, reordered members, escaped strings), on
/// parameters, members, additional members and array prefixes, on a `$ref` with and without its
/// own keywords, below unions (so a remembered failure can be a keyword's), in a recursive
/// definition, an inner error reported before the node's own keyword, several failing parameters,
/// and a rendering cut at its limit.
const CONSTRAINED_DEFS: &str = r##"{
    "Pos": {"type": "integer", "minimum": 1},
    "Name": {"type": "string", "minLength": 2, "maxLength": 4},
    "K": {"type": "object", "properties": {"k": {"$ref": "#/$defs/Pos"}}, "required": ["k"]},
    "Tree": {"type": "object", "properties": {"v": {"type": "integer", "maximum": 5},
        "kids": {"type": "array", "items": {"$ref": "#/$defs/Tree"}, "maxItems": 2}}},
    "U": {"anyOf": [{"type": "integer", "minimum": 10}, {"type": "integer"},
        {"type": "string", "maxLength": 1}]},
    "UR": {"anyOf": [{"$ref": "#/$defs/K"},
        {"type": "object", "properties": {"k": {"type": "string", "minLength": 3}}, "required": ["k"]}]},
    "W1": {"anyOf": [{"$ref": "#/$defs/K"}, {"type": "null"}]},
    "W2": {"anyOf": [{"$ref": "#/$defs/K"}, {"$ref": "#/$defs/Name"}]}
}"##;

const CONSTRAINED_SCHEMA: &str = r##"{"type": "object", "properties": {
    "i": {"type": "integer", "minimum": -5, "maximum": 5},
    "x": {"type": "number", "exclusiveMinimum": 0, "exclusiveMaximum": 1},
    "s": {"type": "string", "minLength": 2, "maxLength": 3},
    "a": {"type": "array", "items": {"type": "integer"}, "minItems": 1, "maxItems": 3, "uniqueItems": true},
    "q": {"type": "array", "items": {}, "uniqueItems": true},
    "c": {"const": {"b": [1, "x"], "a": null}},
    "cn": {"type": "number", "const": 1},
    "r": {"$ref": "#/$defs/Pos", "maximum": 3},
    "t": {"$ref": "#/$defs/Tree"},
    "u": {"$ref": "#/$defs/U"},
    "ur": {"$ref": "#/$defs/UR"},
    "w": {"anyOf": [{"$ref": "#/$defs/W1"}, {"$ref": "#/$defs/W2"}]},
    "p": {"type": "array", "prefixItems": [{"type": "integer", "minimum": 0}],
        "items": {"type": "integer", "minimum": 10}, "maxItems": 3},
    "pu": {"type": "array", "prefixItems": [{"type": "integer", "minimum": 0}],
        "items": {"type": "string", "maxLength": 1}, "maxItems": 3},
    "pt": {"type": "array", "prefixItems": [{"type": "integer", "minimum": 0},
        {"type": "string", "minLength": 1}], "items": false},
    "m": {"type": "object", "additionalProperties": {"type": "integer", "minimum": 0}},
    "l": {"type": "array", "items": {"$ref": "#/$defs/Name"}},
    "big": {"type": "array", "maxItems": 1}
}}"##;

const CONSTRAINED_ARGS: &[&str] = &[
    r#"{"i": 0, "x": 0.5, "s": "ab", "a": [1, 2], "cn": 1, "r": 2}"#,
    r#"{"i": 6}"#,
    r#"{"i": -6}"#,
    r#"{"i": 1e400}"#,
    r#"{"x": 0}"#,
    r#"{"x": 1}"#,
    r#"{"x": 1e-400}"#,
    r#"{"x": 1e-99999999999999999999}"#,
    r#"{"s": "a"}"#,
    r#"{"s": "abcd"}"#,
    r#"{"s": "\u00e9\u00e9"}"#,
    r#"{"s": "\ud83d\ude00"}"#,
    r#"{"s": "a\"b"}"#,
    r#"{"a": []}"#,
    r#"{"a": [1, 2, 3, 4]}"#,
    r#"{"a": [1, 1]}"#,
    r#"{"a": [1, "x", 1]}"#,
    // Duplicates that are not next to each other.
    r#"{"a": [2, 1, 2]}"#,
    r#"{"q": [1, 2, 1]}"#,
    r#"{"q": ["b", "a", "b"]}"#,
    r#"{"q": [12, 123e-1, 1.2e1]}"#,
    r#"{"q": [{"a": 1}, 2, {"a": 1}]}"#,
    r#"{"q": [1, 1.0]}"#,
    r#"{"q": [10e-1, 1]}"#,
    r#"{"q": [{"a": 1, "b": 2}, {"b": 2, "a": 1}]}"#,
    r#"{"q": ["a", "\u0061"]}"#,
    r#"{"q": [[1, 2], [2, 1]]}"#,
    r#"{"q": [1e99999999999999999999]}"#,
    r#"{"q": [null, false, 0, "", [], {}]}"#,
    r#"{"c": {"a": null, "b": [1, "x"]}}"#,
    r#"{"c": {"b": [1.0, "x"], "a": null}}"#,
    r#"{"c": {"a": null, "b": [1, "y"]}}"#,
    r#"{"c": 5}"#,
    r#"{"cn": 10e-1}"#,
    r#"{"cn": 2}"#,
    r#"{"r": 0}"#,
    r#"{"r": 4}"#,
    r#"{"t": {"v": 1, "kids": [{"v": 2}, {"v": 3, "kids": []}]}}"#,
    r#"{"t": {"kids": [{"v": 6}]}}"#,
    r#"{"t": {"kids": [{}, {}, {}]}}"#,
    r#"{"u": 15}"#,
    r#"{"u": 5}"#,
    r#"{"u": "a"}"#,
    r#"{"u": "ab"}"#,
    r#"{"ur": {"k": 2}}"#,
    r#"{"ur": {"k": 0}}"#,
    r#"{"ur": {"k": "abc"}}"#,
    r#"{"ur": {"k": "ab"}}"#,
    r#"{"w": {"k": 2}}"#,
    r#"{"w": {"k": 0}}"#,
    r#"{"w": "abc"}"#,
    r#"{"w": null}"#,
    r#"{"p": [1, 10]}"#,
    r#"{"p": [0]}"#,
    r#"{"p": []}"#,
    r#"{"p": [-1, 10]}"#,
    r#"{"p": [1, 9]}"#,
    r#"{"p": [1, 10, 11, 12]}"#,
    r#"{"pu": [-1, "long"]}"#,
    r#"{"pu": [0, "a", "b", "c"]}"#,
    r#"{"pt": [0, "a"]}"#,
    r#"{"pt": [-1, "a"]}"#,
    r#"{"pt": [0, ""]}"#,
    r#"{"pt": [0]}"#,
    r#"{"m": {"a": 1, "b": 0}}"#,
    r#"{"m": {"z": 0, "y": -2, "x": -3}}"#,
    r#"{"l": ["ab", "abcde"]}"#,
    r#"{"i": 6, "s": "a"}"#,
    r#"{"big": ["0123456789012345678901234567890123456789", {"k": "0123456789012345678901234567890123456789"}, 1.5e7]}"#,
];

/// A value keyword given a value of another JSON type is ignored on both routes: every row of
/// `constraints::tests::keywords_ignore_values_of_other_json_types`.
const WRONG_TYPE_SCHEMA: &str = r##"{"type": "object", "properties": {
    "min": {"minimum": 5},
    "max": {"maximum": -5},
    "xmin": {"exclusiveMinimum": 5},
    "xmax": {"exclusiveMaximum": -5},
    "minl": {"minLength": 5},
    "maxl": {"maxLength": 0},
    "mini": {"minItems": 5},
    "maxi": {"maxItems": 0},
    "uniq": {"uniqueItems": true}
}}"##;

const WRONG_TYPE_ARGS: &[&str] = &[
    r#"{"min": "x"}"#,
    r#"{"min": true}"#,
    r#"{"min": null}"#,
    r#"{"min": []}"#,
    r#"{"min": {}}"#,
    r#"{"max": "x"}"#,
    r#"{"max": true}"#,
    r#"{"max": null}"#,
    r#"{"max": []}"#,
    r#"{"max": {}}"#,
    r#"{"xmin": "x"}"#,
    r#"{"xmin": false}"#,
    r#"{"xmin": null}"#,
    r#"{"xmin": [1]}"#,
    r#"{"xmin": {"a": 1}}"#,
    r#"{"xmax": "x"}"#,
    r#"{"xmax": false}"#,
    r#"{"xmax": null}"#,
    r#"{"xmax": [1]}"#,
    r#"{"xmax": {"a": 1}}"#,
    r#"{"minl": 1}"#,
    r#"{"minl": true}"#,
    r#"{"minl": null}"#,
    r#"{"minl": []}"#,
    r#"{"minl": {}}"#,
    r#"{"maxl": 12345}"#,
    r#"{"maxl": true}"#,
    r#"{"maxl": null}"#,
    r#"{"maxl": [1, 2]}"#,
    r#"{"maxl": {"a": "bb"}}"#,
    r#"{"mini": 1}"#,
    r#"{"mini": "x"}"#,
    r#"{"mini": true}"#,
    r#"{"mini": null}"#,
    r#"{"mini": {}}"#,
    r#"{"maxi": 1}"#,
    r#"{"maxi": "x"}"#,
    r#"{"maxi": true}"#,
    r#"{"maxi": null}"#,
    r#"{"maxi": {"a": 1}}"#,
    r#"{"uniq": 1}"#,
    r#"{"uniq": "xx"}"#,
    r#"{"uniq": true}"#,
    r#"{"uniq": null}"#,
    r#"{"uniq": {"a": 1, "b": 1}}"#,
];

/// The scalar kinds that the scratch route handles on its own path. It checks integers and floats
/// itself; for enums and the string formats it runs the ordinary route's check on a copy of the
/// text and points the failure back at the input. It builds every typed value itself. Each kind
/// appears alone; durations also appear in an array and in unions with another format or with a
/// plain string.
const FORMAT_SCHEMA: &str = r##"{"type": "object", "properties": {
    "i": {"type": "integer"},
    "f": {"type": "float"},
    "e": {"type": "string", "enum": ["a", "b"]},
    "dec": {"type": "string", "format": "decimal"},
    "dt": {"type": "string", "format": "date-time"},
    "dur": {"type": "string", "format": "duration"},
    "ip4": {"type": "string", "format": "ipv4"},
    "ip6": {"type": "string", "format": "ipv6"},
    "ad": {"type": "array", "items": {"type": "string", "format": "duration"}},
    "uf": {"anyOf": [{"type": "string", "format": "duration"}, {"type": "string", "format": "ipv4"}]},
    "us": {"anyOf": [{"type": "string", "format": "duration"}, {"type": "string"}]}
}}"##;

/// Values each check takes and values it refuses, values of another JSON type, and escaped
/// strings whose decoded text is checked. The numbers also take values that a narrower parse
/// would get wrong: a negative integer, one past `i32`, one that an `f64` cannot hold exactly,
/// and floats that an `f32` rounds or overflows. No row depends on the version of ipnet or on
/// what the duration parser lets through.
const FORMAT_ARGS: &[&str] = &[
    r#"{"i": 1}"#,
    r#"{"i": -1}"#,
    r#"{"i": 3000000000}"#,
    r#"{"i": 9007199254740993}"#,
    r#"{"i": 1.5}"#,
    r#"{"i": 99999999999999999999}"#,
    r#"{"i": "x"}"#,
    r#"{"f": 1.5}"#,
    r#"{"f": 0.1}"#,
    r#"{"f": 1e300}"#,
    r#"{"f": 1e400}"#,
    r#"{"f": "x"}"#,
    r#"{"e": "a"}"#,
    r#"{"e": "c"}"#,
    r#"{"e": 5}"#,
    r#"{"e": "\u0061"}"#,
    r#"{"dec": "1.5"}"#,
    r#"{"dec": "-0.25"}"#,
    r#"{"dec": "1.23456"}"#,
    r#"{"dec": 1.5}"#,
    r#"{"dec": "1.\u0035"}"#,
    r#"{"dt": "2024-02-29T12:00:00Z"}"#,
    r#"{"dt": "2024-02-30T00:00:00Z"}"#,
    r#"{"dt": 7}"#,
    r#"{"dt": "2024-02-29T12:00:00\u005a"}"#,
    r#"{"dur": "P1D"}"#,
    r#"{"dur": "PT36H"}"#,
    r#"{"dur": "1D"}"#,
    r#"{"dur": "P1S"}"#,
    r#"{"dur": true}"#,
    r#"{"dur": "P\u0031D"}"#,
    r#"{"ip4": "1.2.3.4"}"#,
    r#"{"ip4": "10.0.0.0/8"}"#,
    r#"{"ip4": "1.2.3"}"#,
    r#"{"ip4": []}"#,
    r#"{"ip4": "1.2.3.\u0034"}"#,
    r#"{"ip6": "::1"}"#,
    r#"{"ip6": "::g"}"#,
    r#"{"ip6": null}"#,
    r#"{"ip6": "::\u0031"}"#,
    r#"{"ad": ["P1D", "1D", "PT1H"]}"#,
    r#"{"ad": ["P1D", "PT1H"]}"#,
    r#"{"uf": "P1D"}"#,
    r#"{"uf": "1.2.3.4"}"#,
    r#"{"uf": "x"}"#,
    r#"{"us": "P1D"}"#,
    r#"{"us": "x"}"#,
    r#"{"us": 5}"#,
];

/// Each set of definitions, its schema and its arguments.
const FIXTURES: &[(&str, &str, &[&str])] = &[
    (DEFS, SCHEMA, ARGS),
    (CONSTRAINED_DEFS, CONSTRAINED_SCHEMA, CONSTRAINED_ARGS),
    ("{}", WRONG_TYPE_SCHEMA, WRONG_TYPE_ARGS),
    ("{}", FORMAT_SCHEMA, FORMAT_ARGS),
];

#[test]
fn scratch_results_and_errors_equal_the_ordinary_route() {
    for &(defs, schema, all_args) in FIXTURES {
        for on_server in [false, true] {
            let server = server(defs, schema, on_server);
            let mut scratch = ValidationScratch::default();
            for round in 0..3 {
                for args in all_args {
                    let (ordinary, scratched) = both(&server, &mut scratch, args);
                    assert_eq!(scratched, ordinary, "round {round}, args {args}");
                    assert_clean(&scratch);
                }
            }
            // A fresh scratch gives the same text as a reused one.
            for args in all_args {
                let (ordinary, scratched) = both(&server, &mut ValidationScratch::default(), args);
                assert_eq!(scratched, ordinary, "fresh scratch, args {args}");
            }
        }
    }
}

/// The constrained cases are not vacuous: on the ordinary route they violate every keyword, and
/// others are accepted or refused for other reasons.
#[test]
fn the_constrained_cases_reach_every_keyword_and_both_outcomes() {
    let server = server(CONSTRAINED_DEFS, CONSTRAINED_SCHEMA, false);
    let mut keywords = std::collections::BTreeSet::new();
    let (mut accepted, mut other_errors) = (0, 0);
    for args in CONSTRAINED_ARGS {
        let text = result_text(
            server
                .validate_input(&call(args))
                .as_ref()
                .map(|t| t.get_args()),
        );
        if let Some(rest) = text.split("keyword: \"").nth(1) {
            keywords.insert(rest.split('"').next().unwrap_or_default().to_string());
        } else if text.starts_with("error") {
            other_errors += 1;
        } else {
            accepted += 1;
        }
    }
    let all = [
        "const",
        "exclusiveMaximum",
        "exclusiveMinimum",
        "maxItems",
        "maxLength",
        "maximum",
        "minItems",
        "minLength",
        "minimum",
        "uniqueItems",
    ];
    assert_eq!(keywords, all.iter().map(ToString::to_string).collect());
    assert!(accepted >= 20, "{accepted} accepted");
    assert!(
        other_errors >= 5,
        "{other_errors} refused for other reasons"
    );
}

#[test]
fn scratch_results_equal_the_ordinary_route_on_the_reference_cycle_fixtures() {
    let mut scratch = ValidationScratch::default();
    for fixture in crate::constraints::test_support::cycle_fixtures() {
        let server = ServerDescription::from_json_str(&format!("[{}]", fixture.tool)).unwrap();
        let args = format!(r#"{{"p": {}}}"#, fixture.value);
        let (ordinary, scratched) = both(&server, &mut scratch, &args);
        assert_eq!(scratched, ordinary, "fixture {}", fixture.name);
        assert_clean(&scratch);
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
    quiet_test_panics();
    let mut fired = 0;
    for at in 1..40 {
        reset(Some(at));
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            server.validate_input_with(&input, &mut scratch).map(|_| ())
        }));
        if let Err(payload) = caught {
            assert_eq!(payload.downcast_ref::<&str>(), Some(&MARKER));
            fired += 1;
        }
        reset(None);
        assert_clean(&scratch);
        let (ordinary, scratched) = both(&server, &mut scratch, r#"{"u": {"k0": "a"}}"#);
        assert_eq!(scratched, ordinary, "after the panic at visit {at}");
    }
    // One panic for each visit the walk of this input makes, up to the 39 planned. The count
    // follows the schema, the input and the walk's code, not the machine or the toolchain.
    assert_eq!(fired, 28);
}

#[test]
fn the_scratch_stays_four_vector_handles_and_makes_one_workspace_at_first_use() {
    assert_eq!(std::mem::size_of::<ValidationScratch>(), 96);
    assert_eq!(std::mem::align_of::<ValidationScratch>(), 8);
    let mut scratch = ValidationScratch::default();
    assert_eq!(
        scratch.work_vector_for_tests(),
        (0, 0),
        "default() allocates nothing"
    );
    let server = server(DEFS, SCHEMA, false);
    // A call for a tool the server does not have stops at the tool lookup and makes no workspace.
    let unknown = Input::from_json_str(r#"{"params":{"name":"nope","arguments":{}}}"#).unwrap();
    assert!(server.validate_input_with(&unknown, &mut scratch).is_err());
    assert_eq!(
        scratch.work_vector_for_tests(),
        (0, 0),
        "an unknown tool makes no workspace"
    );
    for _ in 0..3 {
        let typed = server
            .validate_input_with(&call(r#"{"u": {"k0": 1}}"#), &mut scratch)
            .unwrap();
        assert_eq!(
            scratch.work_vector_for_tests(),
            (1, 1),
            "exactly one workspace"
        );
        scratch.recycle(typed);
        assert_eq!(scratch.work_vector_for_tests(), (1, 1));
    }
}

#[test]
fn a_recycle_into_a_scratch_that_never_validated_makes_no_workspace() {
    let server = server(DEFS, SCHEMA, false);
    let mut other = ValidationScratch::default();
    let typed = server
        .validate_input_with(&call(r#"{"u": {"k0": 1}}"#), &mut other)
        .unwrap();
    let mut scratch = ValidationScratch::default();
    scratch.recycle(typed);
    assert_eq!(
        scratch.work_vector_for_tests(),
        (0, 0),
        "a recycle walks with its own stack and builds no workspace"
    );
}

#[test]
fn a_scratch_that_only_takes_the_array_fast_path_keeps_its_traversal_stack() {
    let server = fast_server();
    let items: Vec<String> = (0..100).map(|i| i.to_string()).collect();
    let input = call(&format!(r#"{{"a": [{}]}}"#, items.join(",")));
    let mut scratch = ValidationScratch::default();
    for round in 0..3 {
        reset(None);
        let typed = server.validate_input_with(&input, &mut scratch).unwrap();
        assert_eq!(
            REACHED.get(),
            0,
            "round {round}: the array fast path took the call"
        );
        assert_eq!(
            scratch.work_vector_for_tests(),
            (1, 1),
            "round {round}: the fast path makes the one workspace"
        );
        scratch.recycle(typed);
        let kept = scratch.workspace_for_tests().unwrap().pending.capacity();
        assert!(
            kept >= items.len(),
            "round {round}: {kept} slots of traversal stack kept"
        );
    }
}

#[test]
fn a_singleton_object_with_an_additional_properties_schema_keeps_its_declared_shape() {
    // One declared property, an `additionalProperties` schema and exactly that one member take the
    // singleton shortcut, which must report the declared shape the ordinary route reports.
    let schema = r#"{"type": "object", "properties": {"o": {"type": "object",
        "properties": {"a": {"type": "integer"}}, "additionalProperties": {"type": "integer"}}}}"#;
    let server = server("{}", schema, false);
    let args = r#"{"o": {"a": 1}}"#;
    let mut scratch = ValidationScratch::default();
    for entry in [Entry::Input, Entry::Output] {
        let ordinary = match entry {
            Entry::Input => result_text(
                server
                    .validate_input(&call(args))
                    .as_ref()
                    .map(|t| t.get_args()),
            ),
            Entry::Output => result_text(
                server
                    .validate_output("t", &result(args))
                    .as_ref()
                    .map(|t| t.get_results()),
            ),
        };
        assert!(
            ordinary.contains("has_additional_properties: true"),
            "{ordinary}"
        );
        for round in 0..2 {
            let scratched = scratch_call(&server, &mut scratch, entry, "t", args, |_| {});
            assert_eq!(scratched, ordinary, "{entry:?}, round {round}");
        }
    }
}

// Bounded clearing, on one logged table with keys placed by their hash: the 64-key log, the
// removal budget, a high-water mark that lowers it, and recovery of an entry the log missed.

/// `count` keys after `*next` whose hash picks bucket `start` of a table of `buckets` buckets, so
/// that inserted in order into empty slots they fill the slots from `start` on.
fn keys_at(start: usize, buckets: usize, count: usize, next: &mut usize) -> Vec<SiteId> {
    let mut keys = Vec::new();
    while keys.len() < count {
        *next += 1;
        let key = SiteId(*next);
        let hash = AddrBuild::default().hash_one(key);
        if usize::try_from(hash % buckets as u64) == Ok(start) {
            keys.push(key);
        }
    }
    keys
}

/// `count` keys after `*next`, wherever their hash puts them.
fn spread(count: usize, next: &mut usize) -> Vec<SiteId> {
    (0..count)
        .map(|_| {
            *next += 1;
            SiteId(*next)
        })
        .collect()
}

/// A logged table whose storage has 64 buckets (capacity 56) and no tombstones.
fn table_of_64() -> Logged<SiteId, usize> {
    let mut table = Logged::new();
    table.map = HashMap::with_capacity_and_hasher(56, AddrBuild::default());
    assert_eq!(table.map.capacity(), 56);
    table
}

/// One call: insert `keys`, then clean up.
fn one_call(table: &mut Logged<SiteId, usize>, keys: &[SiteId]) {
    for &key in keys {
        table.insert(key, key.0);
    }
    table.cleanup();
    assert!(table.map.is_empty());
    assert_eq!((table.logged, table.overflow), (0, false));
}

/// Sixteen keys in one run of sixteen slots: removing each leaves a tombstone, so `E` becomes 16.
fn run_of_sixteen(table: &mut Logged<SiteId, usize>, next: &mut usize) {
    one_call(table, &keys_at(8, 64, 16, next));
    assert_eq!((table.clean, table.high, table.debt), (56, 16, 16));
    assert_eq!(table.map.capacity(), 40, "the tombstones still take room");
    assert_eq!(
        table.stats,
        LoggedStats {
            removals: 16,
            ..LoggedStats::default()
        }
    );
}

#[test]
fn a_logged_table_removes_its_keys_up_to_the_budget_and_wipes_past_it() {
    let mut next = 0;
    let mut table = table_of_64();
    run_of_sixteen(&mut table, &mut next);
    // An empty call keeps H and E and does no work.
    one_call(&mut table, &[]);
    assert_eq!((table.clean, table.high, table.debt), (56, 16, 16));
    assert_eq!(table.stats.removals, 16);
    // T = min(56 / 2, 56 - 16) = 28 and E + n = 16 + 12 = T: removed one by one. A run of twelve
    // leaves no tombstone, so E stays 16.
    let run = keys_at(32, 64, 13, &mut next);
    one_call(&mut table, &run[..12]);
    assert_eq!(
        (table.debt, table.stats.removals, table.stats.budget_wipes),
        (16, 28, 0)
    );
    // E + n = 29 > T: wiped before any removal, keeping the storage without its tombstones.
    one_call(&mut table, &run);
    assert_eq!(
        (table.debt, table.stats.removals, table.stats.budget_wipes),
        (0, 28, 1)
    );
    assert_eq!(table.map.capacity(), 56);
    assert_eq!(table.stats.overflow_wipes + table.stats.recoveries, 0);
}

#[test]
fn a_raised_high_water_mark_lowers_the_budget_below_the_debt() {
    let mut next = 0;
    let mut table = table_of_64();
    run_of_sixteen(&mut table, &mut next);
    // Sixteen new keys reuse the sixteen tombstones (the debt stays), and 25 more take empty
    // slots, so H becomes 41 without new storage: T = min(28, 56 - 41) = 15 < E = 16.
    let mut keys = keys_at(8, 64, 16, &mut next);
    keys.extend(spread(25, &mut next));
    for &key in &keys {
        table.insert(key, 0);
    }
    assert!(table.map.capacity() <= 56, "no new storage");
    assert_eq!(table.debt, 16, "reused tombstones do not pay the debt");
    table.cleanup();
    assert!(table.map.is_empty());
    assert_eq!((table.clean, table.high, table.debt), (56, 41, 0));
    assert_eq!(
        (
            table.stats.budget_wipes,
            table.stats.overflow_wipes,
            table.stats.removals
        ),
        (1, 0, 16),
        "41 keys fit the log, so the debt alone wiped the table"
    );
}

#[test]
fn the_budget_keeps_room_for_the_high_water_mark() {
    // H = 41 on 56 slots gives T = min(28, 56 - 41) = 15, so a 16-key call wipes the table
    // instead of leaving sixteen tombstones in the room a 41-entry repeat needs. Half the
    // capacity alone (28) would remove the keys one by one.
    let mut next = 0;
    let mut table = table_of_64();
    one_call(&mut table, &spread(41, &mut next));
    assert_eq!((table.clean, table.high, table.debt), (56, 41, 0));
    assert_eq!(table.stats.budget_wipes, 1);
    one_call(&mut table, &keys_at(8, 64, 16, &mut next));
    assert_eq!(
        (table.debt, table.stats.budget_wipes, table.stats.removals),
        (0, 2, 0)
    );
    assert_eq!(table.map.capacity(), 56, "no tombstone left behind");
}

#[test]
fn new_storage_resets_the_debt_and_keeps_the_high_water_mark() {
    let mut next = 0;
    let mut table = table_of_64();
    run_of_sixteen(&mut table, &mut next);
    // 60 keys need more room than the 40 left, so the table moves to 128 buckets.
    one_call(&mut table, &spread(60, &mut next));
    assert_eq!((table.clean, table.high, table.debt), (112, 60, 0));
    assert_eq!(table.map.capacity(), 112);
    // A later small call is removed key by key on the new storage.
    one_call(&mut table, &spread(3, &mut next));
    assert_eq!(table.high, 60);
    assert_eq!(table.stats.budget_wipes, 1, "only the 60-key call wiped");
}

#[test]
fn the_log_takes_64_keys_and_the_65th_wipes_the_table() {
    for (count, removals, overflow_wipes) in [(63, 63, 0), (64, 64, 0), (65, 0, 1)] {
        let mut next = 0;
        let mut table = Logged::new();
        table.map = HashMap::with_capacity_and_hasher(448, AddrBuild::default());
        one_call(&mut table, &spread(count, &mut next));
        assert_eq!(table.stats.removals, removals, "{count} keys");
        assert_eq!(table.stats.overflow_wipes, overflow_wipes, "{count} keys");
        assert_eq!(table.stats.budget_wipes + table.stats.recoveries, 0);
        assert_eq!(table.map.capacity(), 448);
    }
}

#[test]
fn an_update_is_not_logged_and_reserves_no_room() {
    let mut table = table_of_64();
    table.insert(SiteId(1), 1);
    let capacity = table.map.capacity();
    table.insert(SiteId(1), 2);
    assert_eq!((table.logged, table.map.capacity()), (1, capacity));
    assert_eq!(table.get(&SiteId(1)), Some(&2));
    table.cleanup();
    assert!(table.map.is_empty());
    assert_eq!(table.stats.removals, 1);
}

#[test]
fn a_logged_key_that_was_never_added_is_removed_as_an_attempt() {
    let mut table = table_of_64();
    // An interruption between logging a key and adding it leaves the key in the log only.
    table.insert(SiteId(1), 1);
    table.keys[1] = SiteId(2);
    table.logged = 2;
    table.cleanup();
    assert!(table.map.is_empty());
    assert_eq!(
        (table.stats.removals, table.stats.recoveries, table.debt),
        (2, 0, 0)
    );
    // On an empty table the cleanup does no work at all.
    table.keys[0] = SiteId(3);
    table.logged = 1;
    table.cleanup();
    assert_eq!((table.logged, table.stats.removals, table.debt), (0, 2, 0));
}

#[test]
fn an_entry_that_escaped_the_log_is_wiped_and_counted() {
    let mut table = table_of_64();
    table.insert(SiteId(1), 1);
    table.map.insert(SiteId(2), 2);
    table.cleanup();
    assert!(table.map.is_empty());
    assert_eq!((table.stats.removals, table.stats.recoveries), (1, 1));
    assert_eq!(table.debt, 0);
}

// Entry reset, exit reset and caught panic: one row per store, both public entries.

#[derive(Debug, Clone, Copy)]
enum Entry {
    Input,
    Output,
}

/// A server whose one array parameter takes the eligible array fast path.
fn fast_server() -> ServerDescription {
    let schema = r#"{"type": "object", "properties": {"a": {"type": "array", "items": {"type": "integer"}}}}"#;
    ServerDescription::from_json_str(&format!(
        r#"[{{"name": "t", "inputSchema": {schema}, "outputSchema": {schema}}}]"#
    ))
    .unwrap()
}

/// One public scratch call of tool `tool` on `args`, its result as text, the result kept until
/// the caller has looked at the scratch, then recycled.
fn scratch_call(
    server: &ServerDescription,
    scratch: &mut ValidationScratch,
    entry: Entry,
    tool: &str,
    args: &str,
    check: impl FnOnce(&ValidationScratch),
) -> String {
    match entry {
        Entry::Input => {
            let input = Input::from_json_str(&format!(
                r#"{{"params":{{"name":"{tool}","arguments":{args}}}}}"#
            ))
            .unwrap();
            let typed = server.validate_input_with(&input, scratch);
            check(scratch);
            let text = result_text(typed.as_ref().map(|t| t.get_args()));
            if let Ok(typed) = typed {
                scratch.recycle(typed);
            }
            text
        }
        Entry::Output => {
            let typed = server.validate_output_with(tool, &result(args), scratch);
            check(scratch);
            let text = result_text(typed.as_ref().map(|t| t.get_results()));
            if let Ok(typed) = typed {
                scratch.recycle_output(typed);
            }
            text
        }
    }
}

/// No logged table of the workspace has had to recover an entry that escaped its log.
fn assert_no_recovery(scratch: &ValidationScratch) {
    let Some(work) = scratch.workspace_for_tests() else {
        return;
    };
    let recoveries = [
        work.memo.stats.recoveries,
        work.choices.stats.recoveries,
        work.others.stats.recoveries,
        work.kinds.stats.recoveries,
    ];
    assert_eq!(recoveries, [0; 4], "memo, choices, others, kinds");
}

/// Real `$ref` and union work: cached failures and a cached-failure hit, common and exceptional
/// union choices, union kinds, present parameters and sorted additional members.
const BUSY: &str = r#"{"l": [{"k0": 1}, {"k1": "a"}, {"k0": 2}, {"k1": "b"}],
    "w": {"k1": "c"}, "n": {"a": {}}, "m": {"z": true, "b": 2, "a": 1}}"#;

#[test]
fn every_store_is_emptied_at_entry_and_on_every_exit_and_keeps_its_storage() {
    let server = server(DEFS, SCHEMA, false);
    let fast = fast_server();
    // Route, server, tool, arguments, whether the route itself leaves the tables in use at its
    // exit (if not, the exit hook seeds them, so the exit's own cleanup is what empties them).
    let routes: [(&str, &ServerDescription, &str, &str, bool); 4] = [
        ("success", &server, "t", BUSY, true),
        (
            "late error",
            &server,
            "t",
            r#"{"l": [{"k0": 1}, {"k1": "a"}], "zz": 1}"#,
            true,
        ),
        ("fast path", &fast, "t", r#"{"a": [1, 2]}"#, false),
        ("unknown tool", &server, "nope", "{}", false),
    ];
    for (route, server, tool, args, in_use) in routes {
        for entry in [Entry::Input, Entry::Output] {
            let what = format!("{route}, {entry:?}");
            let mut scratch = ValidationScratch::default();
            seed(scratch.workspace_mut_for_tests());
            let seeded = backing(scratch.workspace_for_tests().unwrap());
            reset(None);
            SEED_AT_EXIT.set(!in_use);
            let text = scratch_call(server, &mut scratch, entry, tool, args, |scratch| {
                // Immediately after the return, before recycle or the next entry.
                assert_clean(scratch);
                let kept = backing(scratch.workspace_for_tests().unwrap());
                assert!(
                    kept.iter()
                        .zip(&seeded)
                        .all(|(kept, seeded)| kept >= seeded),
                    "{what}: storage kept, {kept:?} against {seeded:?}"
                );
            });
            assert_eq!(
                ENTERED.get(),
                Some(Live::default()),
                "{what}: emptied at entry"
            );
            let leaving = LEAVING.get().expect("the exit hook ran");
            if in_use {
                assert!(
                    leaving.memo > 0 && leaving.slots > 0,
                    "{what}: in use at exit, {leaving:?}"
                );
                assert!(leaving.choices > 0 && leaving.others > 0 && leaving.kinds > 0);
            } else {
                assert_eq!(leaving, Live::default(), "{what}: this route uses no table");
                assert!(
                    !SEED_AT_EXIT.get(),
                    "{what}: the exit hook seeded the tables"
                );
            }
            if route == "success" {
                assert!(FAILURE_HITS.get() > 0, "{what}: a cached failure was used");
                assert!(!text.starts_with("error"), "{what}: {text}");
            }
            assert_no_recovery(&scratch);
            // The same scratch then gives the ordinary route's result.
            let (ordinary, scratched) = both(server, &mut scratch, args);
            assert_eq!(scratched, ordinary, "{what}: the next call");
            assert_clean(&scratch);
        }
    }
}

#[test]
fn a_caught_panic_at_any_visit_of_either_phase_leaves_every_store_empty() {
    let server = server(DEFS, SCHEMA, false);
    quiet_test_panics();
    let mut seen = Live::default();
    for phase in [1, 2] {
        for entry in [Entry::Input, Entry::Output] {
            let mut scratch = ValidationScratch::default();
            for at in 1..60 {
                if phase == 1 {
                    reset(Some(at));
                } else {
                    reset_build(Some(at));
                }
                let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    scratch_call(&server, &mut scratch, entry, "t", BUSY, |_| {})
                }));
                let injected = INJECTED.get();
                reset(None);
                match caught {
                    Err(payload) => {
                        assert_eq!(payload.downcast_ref::<&str>(), Some(&MARKER));
                        let live = injected.expect("the injection noted the workspace");
                        seen.in_progress = seen.in_progress.max(live.in_progress);
                        seen.memo = seen.memo.max(live.memo);
                        seen.slots = seen.slots.max(live.slots);
                        seen.order = seen.order.max(live.order);
                        seen.present = seen.present.max(live.present);
                    }
                    Ok(_) => assert!(injected.is_none()),
                }
                assert_clean(&scratch);
                assert_no_recovery(&scratch);
                // A different input with a different outcome on the same scratch, then a success.
                let (ordinary, scratched) = both(&server, &mut scratch, r#"{"u": {"k2": 1}}"#);
                assert_eq!(scratched, ordinary, "phase {phase}, {entry:?}, visit {at}");
                let (fresh_ordinary, fresh) = both(
                    &server,
                    &mut ValidationScratch::default(),
                    r#"{"u": {"k2": 1}}"#,
                );
                assert_eq!((&fresh, &fresh_ordinary), (&scratched, &ordinary));
                let (ordinary, scratched) = both(&server, &mut scratch, r#"{"u": {"k1": "x"}}"#);
                assert_eq!(scratched, ordinary);
                assert!(!scratched.contains("error"), "{scratched}");
            }
        }
    }
    // Some injection hit an active `$ref` pair with a stored memo result, a stored failure,
    // an active sort segment and present parameters.
    assert!(seen.in_progress > 0 && seen.memo > 0, "{seen:?}");
    assert!(
        seen.slots > 0 && seen.order > 0 && seen.present > 0,
        "{seen:?}"
    );
}

#[test]
fn a_node_reused_at_the_same_address_gets_a_fresh_decision_on_the_next_call() {
    // The `$ref`s sit below a union whose alternatives can walk the same value, so each pair is
    // remembered. The argument's node keeps its address while its value changes in place, so
    // a stale memo entry, choice or active pair from the first call would decide the second.
    let server = server(DEFS, SCHEMA, false);
    let mut scratch = ValidationScratch::default();
    let mut input = call(r#"{"u": {"k0": 1}}"#);
    let values = [
        r#"{"u": {"k1": "a"}}"#,
        r#"{"u": {"k0": 2}}"#,
        r#"{"u": {"k2": 3}}"#,
        r#"{"u": {"k1": "b"}}"#,
    ];
    let address = |input: &Input| std::ptr::from_ref(input.args.get("u").unwrap()).addr();
    let first = address(&input);
    for next in values {
        let ordinary = result_text(server.validate_input(&input).as_ref().map(|t| t.get_args()));
        let typed = server.validate_input_with(&input, &mut scratch);
        let scratched = result_text(typed.as_ref().map(|t| t.get_args()));
        assert_eq!(scratched, ordinary);
        if let Ok(typed) = typed {
            scratch.recycle(typed);
        }
        assert_clean(&scratch);
        // Replace the value in place: same map slot, same address.
        let replacement = call(next).args.remove("u").unwrap();
        *input.args.get_mut("u").unwrap() = replacement;
        assert_eq!(address(&input), first);
    }
    // The last value follows a refused one at the same address, and is decided afresh too.
    let ordinary = result_text(server.validate_input(&input).as_ref().map(|t| t.get_args()));
    let typed = server.validate_input_with(&input, &mut scratch);
    let scratched = result_text(typed.as_ref().map(|t| t.get_args()));
    assert_eq!(scratched, ordinary);
    assert!(!scratched.contains("error"), "{scratched}");
    if let Ok(typed) = typed {
        scratch.recycle(typed);
    }
    assert_clean(&scratch);
}

#[test]
fn a_remembered_keyword_failure_is_read_back_within_the_call_and_not_kept() {
    // `w` tries `W1` and then `W2`, and both try `K` first, below the union, so `K`'s failure on
    // the member's `minimum` is remembered in the call's own records and read back once.
    let server = server(CONSTRAINED_DEFS, CONSTRAINED_SCHEMA, false);
    let mut scratch = ValidationScratch::default();
    for entry in [Entry::Input, Entry::Output] {
        for _ in 0..3 {
            reset(None);
            let text = scratch_call(
                &server,
                &mut scratch,
                entry,
                "t",
                r#"{"w": {"k": 0}}"#,
                |s| {
                    assert_clean(s);
                },
            );
            assert!(
                text.contains("InvalidValueForUnionType"),
                "{entry:?}: {text}"
            );
            assert_eq!(
                FAILURE_HITS.get(),
                1,
                "{entry:?}: the failure was read back"
            );
            let leaving = LEAVING.get().expect("the exit hook ran");
            assert!(leaving.memo > 0 && leaving.slots > 0, "{leaving:?}");
            let (ordinary, scratched) = both(&server, &mut scratch, r#"{"w": {"k": 0}}"#);
            assert_eq!(scratched, ordinary);
        }
    }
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

// The scratch route repeats the ordinary walk's rules in its own methods, so these cases check the
// scratch copies directly: results beside the ordinary route's, and the state that keeps a call cheap.
mod scratch_copies {
    use super::super::{workspace, ScratchWalk};
    use super::{
        call, reset, result, result_text, scratch_call, server, Entry, DEFS, LEAVING, MEMO_STORES,
        SCHEMA,
    };
    use crate::data::ValidationScratch;
    use crate::description::{
        Parameters, Property, PropertyType, PropertyTypeDef, ServerDescription, ToolDescription,
    };
    use smol_str::SmolStr;
    use std::collections::HashMap;

    fn tool(
        properties: Vec<Property>,
        defs: HashMap<SmolStr, PropertyTypeDef>,
    ) -> ServerDescription {
        let parameters = Parameters::new(properties, defs);
        ServerDescription::new(
            std::iter::once(ToolDescription::new(
                "t".into(),
                parameters.clone(),
                parameters,
                HashMap::new(),
                None,
            )),
            HashMap::new(),
        )
    }

    /// The scratch entries, with a fresh and with a reused scratch, give the ordinary entries'
    /// results on `args`, input and output.
    fn same_as_ordinary(server: &ServerDescription, args: &str) {
        let mut reused = ValidationScratch::default();
        for entry in [Entry::Input, Entry::Output] {
            let ordinary = match entry {
                Entry::Input => result_text(
                    server
                        .validate_input(&call(args))
                        .as_ref()
                        .map(|t| t.get_args()),
                ),
                Entry::Output => result_text(
                    server
                        .validate_output("t", &result(args))
                        .as_ref()
                        .map(|t| t.get_results()),
                ),
            };
            for round in 0..2 {
                let mut fresh = ValidationScratch::default();
                let cold = scratch_call(server, &mut fresh, entry, "t", args, |_| {});
                let warm = scratch_call(server, &mut reused, entry, "t", args, |_| {});
                assert_eq!(cold, ordinary, "{entry:?}, round {round}, fresh scratch");
                assert_eq!(warm, ordinary, "{entry:?}, round {round}, reused scratch");
            }
        }
    }

    #[test]
    fn an_object_property_declared_twice_gives_the_ordinary_result() {
        // Only the first declaration of `x` checks the member.
        let twice = PropertyType::Object {
            properties: vec![
                Property::new("x".into(), true, PropertyType::Integer, None),
                Property::new("x".into(), false, PropertyType::String, None),
            ],
            additional_properties: None,
        };
        let server = tool(
            vec![Property::new("p".into(), true, twice, None)],
            HashMap::new(),
        );
        same_as_ordinary(&server, r#"{"p": {"x": 1}}"#);
    }

    #[test]
    fn a_parameter_declared_twice_beside_an_undeclared_argument_gives_the_ordinary_result() {
        let server = tool(
            vec![
                Property::new("a".into(), true, PropertyType::Integer, None),
                Property::new("a".into(), false, PropertyType::Integer, None),
            ],
            HashMap::new(),
        );
        same_as_ordinary(&server, r#"{"a": 1, "z": 2}"#);
    }

    fn integer_definition() -> HashMap<SmolStr, PropertyTypeDef> {
        HashMap::from([(
            "I".into(),
            PropertyTypeDef::new("I".into(), PropertyType::Integer, None),
        )])
    }

    #[test]
    fn phase_one_fills_the_reference_cache() {
        let defs = integer_definition();
        let name: SmolStr = "I".into();
        let input = call(r#"{"p": 1}"#);
        let val = input.args.get("p").unwrap();
        let mut scratch = ValidationScratch::default();
        let mut session = scratch.session();
        let (pools, work) = session.parts();
        let mut walk = ScratchWalk::boxed(&defs, pools, workspace(work));
        assert!(walk.accepts_ref(&name, val).is_ok());
        assert!(
            walk.last_def.is_some(),
            "phase 1 resolved the $ref without the cache"
        );
    }

    #[test]
    fn phase_two_fills_the_reference_cache() {
        let defs = integer_definition();
        let name: SmolStr = "I".into();
        let mut scratch = ValidationScratch::default();
        let mut session = scratch.session();
        let (pools, work) = session.parts();
        let mut walk = ScratchWalk::boxed(&defs, pools, workspace(work));
        assert!(walk.resolve_for_build(&name).is_ok());
        assert!(
            walk.last_def.is_some(),
            "phase 2 resolved the $ref without the cache"
        );
    }

    #[test]
    fn items_that_all_choose_the_first_arm_store_no_exception() {
        let server = server(DEFS, SCHEMA, false);
        let mut scratch = ValidationScratch::default();
        reset(None);
        let typed = server
            .validate_input_with(
                &call(r#"{"l": [{"k0": 1}, {"k0": 2}, {"k0": 3}]}"#),
                &mut scratch,
            )
            .unwrap();
        let at_exit = LEAVING.get().expect("the exit hook ran");
        scratch.recycle(typed);
        assert_eq!(
            (at_exit.choices, at_exit.others),
            (1, 0),
            "one first choice and no exceptions"
        );
    }

    fn object_definitions() -> HashMap<SmolStr, PropertyTypeDef> {
        let o = PropertyType::Object {
            properties: vec![Property::new(
                "k0".into(),
                true,
                PropertyType::Integer,
                None,
            )],
            additional_properties: None,
        };
        HashMap::from([("O".into(), PropertyTypeDef::new("O".into(), o, None))])
    }

    fn memo_stores(server: &ServerDescription, args: &str) -> u64 {
        let mut scratch = ValidationScratch::default();
        reset(None);
        let typed = server
            .validate_input_with(&call(args), &mut scratch)
            .unwrap();
        scratch.recycle(typed);
        MEMO_STORES.get()
    }

    #[test]
    fn a_ref_after_an_overlapping_union_is_not_remembered() {
        // Parameters are checked in declared order: the union `u` first, then the `$ref` `r`,
        // which no other path of the call reaches, so nothing needs remembering.
        let union = PropertyType::Union {
            types: vec![PropertyType::Integer, PropertyType::Number],
        };
        let server = tool(
            vec![
                Property::new("u".into(), true, union, None),
                Property::new(
                    "r".into(),
                    true,
                    PropertyType::Ref { name: "O".into() },
                    None,
                ),
            ],
            object_definitions(),
        );
        assert_eq!(
            memo_stores(&server, r#"{"u": 1, "r": {"k0": 1}}"#),
            0,
            "the union's branching count leaked"
        );
    }

    #[test]
    fn a_ref_after_a_repeated_parameter_is_not_remembered() {
        let server = tool(
            vec![
                Property::new("a".into(), true, PropertyType::Integer, None),
                Property::new("a".into(), false, PropertyType::Integer, None),
                Property::new(
                    "r".into(),
                    true,
                    PropertyType::Ref { name: "O".into() },
                    None,
                ),
            ],
            object_definitions(),
        );
        assert_eq!(
            memo_stores(&server, r#"{"a": 1, "r": {"k0": 1}}"#),
            0,
            "the repeated name's branching count leaked"
        );
    }
}
