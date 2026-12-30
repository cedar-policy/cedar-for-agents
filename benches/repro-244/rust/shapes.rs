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

// Shared by kit_time.rs, kit_faults.rs and kit_fixtures.rs: the timing shapes and the
// canonical text of a validation outcome. Public API only. Included with `include!`.
#[allow(unused_imports)]
use mcp_tools_sdk::data::Input;
#[allow(unused_imports)]
use mcp_tools_sdk::description::ToolDescription;
#[allow(unused_imports)]
use std::collections::HashMap;

#[allow(dead_code)]
fn say(line: String) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "\n{line}");
    let _ = out.flush();
}

#[allow(dead_code)]
fn tool(defs: &str, p: &str) -> String {
    format!(
        r#"{{"name":"t","inputSchema":{{"type":"object","$defs":{{{defs}}},"properties":{{"p":{p}}},"required":["p"]}}}}"#
    )
}

/// Definitions at the top level of the tool, and no `required`.
#[allow(dead_code)]
fn top_tool(defs: &str, p: &str) -> String {
    format!(
        r#"{{"name": "t", "$defs": {{{defs}}}, "inputSchema": {{"type": "object", "properties": {{"p": {p}}}}}}}"#
    )
}

#[allow(dead_code)]
fn ref_tool(defs: &str) -> String {
    format!(
        r##"{{"name": "t", "$defs": {defs}, "inputSchema": {{"type": "object", "properties": {{"p": {{"$ref": "#/$defs/T"}}}}}}}}"##
    )
}

#[allow(dead_code)]
fn call(arg: &str) -> String {
    format!(r#"{{"params": {{"name": "t", "arguments": {{"p": {arg}}}}}}}"#)
}

#[allow(dead_code)]
fn repeat_array(elem: &str, n: usize) -> String {
    let mut s = String::with_capacity(n * (elem.len() + 1) + 2);
    s.push('[');
    for i in 0..n {
        if i > 0 {
            s.push(',');
        }
        s.push_str(elem);
    }
    s.push(']');
    s
}

/// Object schema with `count` integer properties k0.. and one instance with all of them.
#[allow(dead_code)]
fn object_of(count: usize) -> (String, String) {
    let names: Vec<String> = (0..count).map(|i| format!("k{i}")).collect();
    let props: Vec<String> = names.iter().map(|n| format!(r#""{n}": {{"type": "integer"}}"#)).collect();
    let obj = format!(r#"{{"type": "object", "properties": {{{}}}}}"#, props.join(", "));
    let members: Vec<String> = names.iter().map(|n| format!(r#""{n}": 1"#)).collect();
    (obj, format!("{{{}}}", members.join(", ")))
}

/// (tool JSON, argument of `p`) of a timing shape; `depth` is the length, width or depth.
#[allow(dead_code)]
fn time_shape(name: &str, depth: usize) -> (String, String) {
    match name {
        // Arrays of `depth` elements whose items pass a union or a `$ref`.
        "unionint" => (
            top_tool("", r#"{"type": "array", "items": {"anyOf": [{"type": "null"}, {"type": "integer"}]}}"#),
            repeat_array("1", depth),
        ),
        "typeint" => (
            top_tool("", r#"{"type": "array", "items": {"type": ["integer", "null"]}}"#),
            repeat_array("1", depth),
        ),
        "refint" => (
            top_tool(r#""I": {"type": "integer"}"#, r##"{"type": "array", "items": {"$ref": "#/$defs/I"}}"##),
            repeat_array("1", depth),
        ),
        "unionobj1" => {
            let (obj, one) = object_of(1);
            (
                top_tool("", &format!(r#"{{"type": "array", "items": {{"anyOf": [{{"type": "null"}}, {obj}]}}}}"#)),
                repeat_array(&one, depth),
            )
        }
        // An array of `anyOf[integer, number]` (alternatives of one JSON kind), every item a
        // non-integer number, so each item takes the second alternative.
        "numunion" => (
            top_tool("", r#"{"type": "array", "items": {"anyOf": [{"type": "integer"}, {"type": "number"}]}}"#),
            repeat_array("1.5", depth),
        ),
        // A nullable array of `$ref` integers: `anyOf[null, array of $ref]` around the array.
        "nullrefarr" => (
            top_tool(
                r#""I": {"type": "integer"}"#,
                r##"{"anyOf": [{"type": "null"}, {"type": "array", "items": {"$ref": "#/$defs/I"}}]}"##,
            ),
            repeat_array("1", depth),
        ),
        "refobj10" => {
            let (obj, one) = object_of(10);
            (
                top_tool(&format!(r#""O": {obj}"#), r##"{"type": "array", "items": {"$ref": "#/$defs/O"}}"##),
                repeat_array(&one, depth),
            )
        }
        // Dense-index memory case: `p` has `a`, an array of `depth` integers, declared first, and
        // `b`, an object whose `count` members each resolve their own definition (`densebad-<count>`),
        // so every definition is resolved once, at a node numbered after the whole array.
        dense if dense.starts_with("densebad-") => {
            let count: usize = dense["densebad-".len()..].parse().unwrap();
            let defs: Vec<String> = (0..count).map(|i| format!(r#""D{i}": {{"type": "integer"}}"#)).collect();
            let props: Vec<String> =
                (0..count).map(|i| format!(r##""k{i}": {{"$ref": "#/$defs/D{i}"}}"##)).collect();
            let members: Vec<String> = (0..count).map(|i| format!(r#""k{i}": 1"#)).collect();
            (
                top_tool(
                    &defs.join(", "),
                    &format!(
                        r#"{{"type": "object", "properties": {{"a": {{"type": "array", "items": {{"type": "integer"}}}}, "b": {{"type": "object", "properties": {{{}}}}}}}}}"#,
                        props.join(", ")
                    ),
                ),
                format!(r#"{{"a": {}, "b": {{{}}}}}"#, repeat_array("1", depth), members.join(", ")),
            )
        }
        // Type-only first-match backtracking (exponential time on `main`).
        "code5" => (
            ref_tool(
                r##"{"T": {"anyOf": [
                {"type": "array", "prefixItems": [{"$ref": "#/$defs/T"}, {"type": "integer"}], "items": false},
                {"type": "array", "items": {"$ref": "#/$defs/T"}},
                {"type": "string"}]}}"##,
            ),
            format!("{}\"x\"{}", "[".repeat(depth), ",\"x\"]".repeat(depth)),
        ),
        // A tagged union whose integer-typed tag fails the first alternative after its children.
        "code2typed" => (
            r##"{"name": "t", "$defs": {"Node": {"anyOf": [
            {"type": "object", "properties": {
                "children": {"type": "array", "items": {"$ref": "#/$defs/Node"}},
                "kind": {"type": "integer"}}, "required": ["kind"]},
            {"type": "object", "properties": {
                "children": {"type": "array", "items": {"$ref": "#/$defs/Node"}},
                "kind": {"type": "string"}}, "required": ["kind"]}]}},
            "inputSchema": {"type": "object", "properties": {"p": {"$ref": "#/$defs/Node"}}}}"##
                .to_string(),
            format!("{}{}", r#"{"kind": "list", "children": ["#.repeat(depth), "]}".repeat(depth)),
        ),
        // The keyword-free tagged union (both alternatives share the tag's type).
        "code2nokw" => (
            r##"{"name": "t", "$defs": {"Node": {"anyOf": [
            {"type": "object", "properties": {
                "children": {"type": "array", "items": {"$ref": "#/$defs/Node"}},
                "kind": {"type": "string"}}, "required": ["kind"]},
            {"type": "object", "properties": {
                "children": {"type": "array", "items": {"$ref": "#/$defs/Node"}},
                "kind": {"type": "string"}}, "required": ["kind"]}]}},
            "inputSchema": {"type": "object", "properties": {"p": {"$ref": "#/$defs/Node"}}}}"##
                .to_string(),
            format!("{}{}", r#"{"kind": "list", "children": ["#.repeat(depth), "]}".repeat(depth)),
        ),
        // Wide inputs (`depth` is the width).
        "widearr" => (
            tool(r#""U":{"type":"integer"}"#, r##"{"type":"array","items":{"$ref":"#/$defs/U"}}"##),
            repeat_array("1", depth),
        ),
        "wideplain" => (tool("", r#"{"type":"array","items":{"type":"integer"}}"#), repeat_array("1", depth)),
        "wideobj" => (
            tool("", r#"{"type":"object","additionalProperties":{"type":"string"}}"#),
            format!("{{{}}}", (0..depth).map(|i| format!(r#""k{i}":"v""#)).collect::<Vec<_>>().join(",")),
        ),
        // Object arrays: `depth` objects with 10 (or `-<n>`) declared integer properties,
        // inline, behind a `$ref`, and in `anyOf[null, object]`.
        obj if obj.starts_with("objinline") || obj.starts_with("objref") || obj.starts_with("objunion") => {
            let (kind, count) = match obj.split_once('-') {
                Some((kind, count)) => (kind, count.parse::<usize>().unwrap()),
                None => (obj, 10),
            };
            let (obj, one) = object_of(count);
            let (p, defs) = match kind {
                "objinline" => (format!(r#"{{"type": "array", "items": {obj}}}"#), String::new()),
                "objref" => (
                    r##"{"type": "array", "items": {"$ref": "#/$defs/O"}}"##.to_string(),
                    format!(r#""O": {obj}"#),
                ),
                "objunion" => (
                    format!(r#"{{"type": "array", "items": {{"anyOf": [{{"type": "null"}}, {obj}]}}}}"#),
                    String::new(),
                ),
                other => panic!("unknown object shape {other}"),
            };
            (top_tool(&defs, &p), repeat_array(&one, depth))
        }
        // Unions with a `$ref` alternative, `depth` items.
        r18 if ["nullrefint", "nullrefobj", "refobj", "inlinenullobj", "fieldnullref", "strorref", "taggedref"]
            .contains(&r18) =>
        {
            let o = r#""O": {"type": "object", "properties": {"k0": {"type": "integer"}}}"#;
            let i = r#""I": {"type": "integer"}"#;
            let p = r#""P": {"type": "object", "properties": {"k1": {"type": "string"}}, "required": ["k1"]}"#;
            let (defs, items, elem) = match r18 {
                "nullrefint" => (i.to_string(), r##"{"anyOf": [{"$ref": "#/$defs/I"}, {"type": "null"}]}"##, "1"),
                "nullrefobj" => (o.to_string(), r##"{"anyOf": [{"$ref": "#/$defs/O"}, {"type": "null"}]}"##, r#"{"k0": 1}"#),
                "refobj" => (o.to_string(), r##"{"$ref": "#/$defs/O"}"##, r#"{"k0": 1}"#),
                "inlinenullobj" => (
                    String::new(),
                    r#"{"anyOf": [{"type": "object", "properties": {"k0": {"type": "integer"}}}, {"type": "null"}]}"#,
                    r#"{"k0": 1}"#,
                ),
                "fieldnullref" => (
                    o.to_string(),
                    r##"{"type": "object", "properties": {"m": {"anyOf": [{"$ref": "#/$defs/O"}, {"type": "null"}]}}}"##,
                    r#"{"m": {"k0": 1}}"#,
                ),
                "strorref" => (o.to_string(), r##"{"anyOf": [{"type": "string"}, {"$ref": "#/$defs/O"}]}"##, r#"{"k0": 1}"#),
                _ => (format!("{o}, {p}"), r##"{"oneOf": [{"$ref": "#/$defs/O"}, {"$ref": "#/$defs/P"}]}"##, r#"{"k0": 1}"#),
            };
            (top_tool(&defs, &format!(r#"{{"type": "array", "items": {items}}}"#)), repeat_array(elem, depth))
        }
        other => panic!("unknown time shape {other}"),
    }
}

#[allow(dead_code)]
fn canon_typed(out: &mut String, val: &mcp_tools_sdk::data::TypedValue) {
    use mcp_tools_sdk::data::TypedValue;
    use std::fmt::Write as _;
    match val {
        TypedValue::Object { properties, additional_properties, .. } => {
            out.push_str("Object{");
            canon_map(out, properties.iter().map(|(k, v)| (k.as_str(), v)));
            out.push('|');
            canon_map(out, additional_properties.iter().map(|(k, v)| (k.as_str(), v)));
            out.push('}');
        }
        TypedValue::Array(items) | TypedValue::Tuple(items) => {
            out.push_str(if matches!(val, TypedValue::Array(_)) { "Array[" } else { "Tuple[" });
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canon_typed(out, item);
            }
            out.push(']');
        }
        TypedValue::Union { index, value } => {
            let _ = write!(out, "Union({index},");
            canon_typed(out, value);
            out.push(')');
        }
        TypedValue::Ref { name, val } => {
            let _ = write!(out, "Ref({name},");
            canon_typed(out, val);
            out.push(')');
        }
        TypedValue::Unknown(raw) => {
            out.push_str("Unknown(");
            canon_raw(out, raw);
            out.push(')');
        }
        other => {
            let _ = write!(out, "{other:?}");
        }
    }
}

#[allow(dead_code)]
fn canon_map<'a>(
    out: &mut String,
    entries: impl Iterator<Item = (&'a str, &'a mcp_tools_sdk::data::TypedValue)>,
) {
    let mut entries: Vec<_> = entries.collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    for (i, (k, v)) in entries.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!("{k:?}:"));
        canon_typed(out, v);
    }
}

#[allow(dead_code)]
fn canon_raw(out: &mut String, val: &mcp_tools_sdk::data::Value) {
    use mcp_tools_sdk::data::Value;
    use std::fmt::Write as _;
    match val {
        Value::Map(m) => {
            let mut m: Vec<_> = m.iter().collect();
            m.sort_by(|a, b| a.0.cmp(b.0));
            out.push('{');
            for (i, (k, v)) in m.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                let _ = write!(out, "{k:?}:");
                canon_raw(out, v);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canon_raw(out, item);
            }
            out.push(']');
        }
        other => {
            let _ = write!(out, "{other:?}");
        }
    }
}

/// The canonical text of one validation result.
#[allow(dead_code)]
fn canon_result(
    r: &Result<mcp_tools_sdk::data::TypedInput, mcp_tools_sdk::err::ValidationError>,
) -> String {
    match r {
        Ok(typed) => {
            let mut out = String::from("Ok ");
            canon_map(&mut out, typed.get_args());
            out
        }
        Err(e) => {
            let debug = format!("{e:?}");
            format!("Err {} :: {e}", debug.split(['(', ' ']).next().unwrap_or_default())
        }
    }
}

#[allow(dead_code)]
fn fnv(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[allow(dead_code)]
fn on_thread(stack: usize, f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new().stack_size(stack).spawn(f).unwrap().join().unwrap();
}

/// Minor page faults of this process so far (/proc/self/stat field 10).
#[allow(dead_code)]
fn minor_faults() -> u64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let after = &stat[stat.rfind(')').unwrap() + 2..];
    after.split(' ').nth(7).unwrap().parse().unwrap()
}

/// Reset the process's peak resident set to its current size (Linux clear_refs 5).
#[allow(dead_code)]
fn reset_peak() {
    let _ = std::fs::write("/proc/self/clear_refs", "5");
}

/// (current, peak) resident set in KiB, from /proc/self/status.
#[allow(dead_code)]
fn rss_kib() -> (u64, u64) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let field = |name: &str| -> u64 {
        status
            .lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    (field("VmRSS:"), field("VmHWM:"))
}

#[allow(dead_code)]
fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}
