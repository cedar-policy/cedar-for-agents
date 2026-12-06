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

//! Tests of the checked tree's sharing and size: loading builds a bounded number of nodes and
//! validation builds none; a property's checked tree is shared with its parent and travels with
//! the property into hand-built trees; the public types stay `Send + Sync`; and loading keeps a
//! small stack frame per schema level.

use super::{node_counter, CheckedType};
use crate::data::{Input, Output};
use crate::description::{
    Parameters, Property, PropertyType, PropertyTypeDef, ServerDescription, ToolDescription,
};
use crate::err::ValidationError;
use crate::parser::json_parser::JsonParser;
use crate::parser::json_value::{LocatedString, LocatedValue};

use cool_asserts::assert_matches;
use linked_hash_map::LinkedHashMap;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

fn parse_json(text: &str) -> LocatedValue {
    JsonParser::new(text).get_value().expect("JSON parses")
}

fn parsed_property(schema: &str) -> Property {
    crate::deserializer::test_property_from_json_value(&parse_json(schema), "p".into(), true)
        .unwrap()
}

/// A tool whose input and output both have the single property `p`, of schema `p`, with the
/// tool-scope definitions `defs` (a JSON object).
fn tool_json(defs: &str, p: &str) -> String {
    let params = format!(r#"{{"type": "object", "properties": {{"p": {p}}}}}"#);
    format!(
        r#"{{"name": "t", "$defs": {defs}, "inputSchema": {params}, "outputSchema": {params}}}"#
    )
}

fn tool_with(
    property: Property,
    defs: HashMap<smol_str::SmolStr, PropertyTypeDef>,
) -> ToolDescription {
    ToolDescription::new(
        "t".into(),
        Parameters::new(vec![property], defs),
        Parameters::new(Vec::new(), HashMap::new()),
        HashMap::new(),
        None,
    )
}

fn input(arg: &str) -> Input {
    Input::from_json_str(&format!(
        r#"{{"params": {{"name": "t", "arguments": {{"p": {arg}}}}}}}"#
    ))
    .unwrap()
}

fn output(arg: &str) -> Output {
    Output::from_json_str(&format!(
        r#"{{"result": {{"structuredContent": {{"p": {arg}}}}}}}"#
    ))
    .unwrap()
}

fn nest(depth: usize, open: &str, inner: &str, close: &str) -> String {
    let mut s = open.repeat(depth);
    s.push_str(inner);
    s.push_str(&close.repeat(depth));
    s
}

// ------------------------------------------------------------------------------------------------
// Node counts
// ------------------------------------------------------------------------------------------------

/// Every distinct `CheckedType` node address under `ty`, `ty` included.
fn collect_checked(ty: &CheckedType, seen: &mut HashSet<*const CheckedType>) {
    if !seen.insert(std::ptr::from_ref(ty)) {
        return;
    }
    match ty {
        CheckedType::Constrained { inner, .. } => collect_checked(inner, seen),
        CheckedType::Array { element, prefix } => {
            collect_checked(element, seen);
            prefix.iter().for_each(|ty| collect_checked(ty, seen));
        }
        CheckedType::Tuple { types } | CheckedType::Union { types } => {
            types.iter().for_each(|ty| collect_checked(ty, seen));
        }
        CheckedType::Object {
            properties,
            additional,
        } => {
            properties.iter().for_each(|p| collect_checked(&p.ty, seen));
            if let Some(ty) = additional {
                collect_checked(ty, seen);
            }
        }
        _ => (),
    }
}

/// The checked trees of every `Property` nested in the public type `ty`.
fn collect_nested(ty: &PropertyType, seen: &mut HashSet<*const CheckedType>) {
    match ty {
        PropertyType::Array { element_ty } => collect_nested(element_ty, seen),
        PropertyType::Tuple { types } | PropertyType::Union { types } => {
            types.iter().for_each(|ty| collect_nested(ty, seen));
        }
        PropertyType::Object {
            properties,
            additional_properties,
        } => {
            for property in properties {
                collect_checked(&property.checked, seen);
                collect_nested(&property.prop_type, seen);
            }
            if let Some(ty) = additional_properties {
                collect_nested(ty, seen);
            }
        }
        _ => (),
    }
}

/// The number of distinct checked nodes reachable from a loaded tool: every definition's tree,
/// every parameter's `Property.checked` and every nested `Property.checked`.
fn reachable_nodes(tool: &ToolDescription) -> u64 {
    let mut seen = HashSet::new();
    let defs = tool
        .type_definitions()
        .chain(tool.inputs().type_definitions())
        .chain(tool.outputs().type_definitions());
    for def in defs {
        collect_checked(&def.checked, &mut seen);
        collect_nested(&def.prop_type, &mut seen);
    }
    for property in tool
        .inputs()
        .properties()
        .chain(tool.outputs().properties())
    {
        collect_checked(&property.checked, &mut seen);
        collect_nested(&property.prop_type, &mut seen);
    }
    seen.len() as u64
}

/// The schema objects the loader visits in a tool description, and the total length of their
/// `type` lists, following the loader's branches: `type` first (`object` reads `properties` and a
/// schema-valued `additionalProperties`; `array` reads `prefixItems` and a schema-valued `items`;
/// a `type` list reads the same map once per `object` or `array` entry and visits its
/// schema-object entries), then `anyOf`/`oneOf`, then `$ref`.
#[derive(Debug, Default)]
struct Visited {
    objects: u64,
    type_list_entries: u64,
}

type Map = LinkedHashMap<LocatedString, LocatedValue>;

impl Visited {
    fn schema(&mut self, schema: &LocatedValue) {
        let Some(map) = schema.get_object() else {
            return;
        };
        self.objects += 1;
        if let Some(ty) = map.get("type") {
            match ty.get_str() {
                Some("object") => self.object(map),
                Some("array") => self.array(map),
                Some(_) => (),
                None => {
                    for entry in ty.get_array().into_iter().flatten() {
                        self.type_list_entries += 1;
                        match entry.get_str() {
                            Some("object") => self.object(map),
                            Some("array") => self.array(map),
                            Some(_) => (),
                            None => self.schema(entry),
                        }
                    }
                }
            }
        } else if let Some(alternatives) = map.get("anyOf").or_else(|| map.get("oneOf")) {
            for alternative in alternatives.get_array().into_iter().flatten() {
                self.schema(alternative);
            }
        }
    }

    fn object(&mut self, map: &Map) {
        if let Some(properties) = map.get("properties").and_then(|p| p.get_object()) {
            properties.values().for_each(|p| self.schema(p));
        }
        if let Some(additional) = map.get("additionalProperties") {
            self.schema(additional);
        }
    }

    fn array(&mut self, map: &Map) {
        let items = map.get("items").filter(|items| items.is_object());
        if let Some(prefix) = map.get("prefixItems").and_then(|p| p.get_array()) {
            prefix.iter().for_each(|p| self.schema(p));
        }
        if let Some(items) = items {
            self.schema(items);
        }
    }

    fn defs(&mut self, holder: &LocatedValue) {
        if let Some(defs) = holder.get("$defs").and_then(|d| d.get_object()) {
            defs.values().for_each(|d| self.schema(d));
        }
    }

    fn tool(text: &str) -> Self {
        let tool = parse_json(text);
        let mut visited = Self::default();
        visited.defs(&tool);
        for root in ["inputSchema", "outputSchema"] {
            if let Some(root) = tool.get(root) {
                visited.defs(root);
                if let Some(properties) = root.get("properties").and_then(|p| p.get_object()) {
                    properties.values().for_each(|p| visited.schema(p));
                }
            }
        }
        visited
    }

    /// The loader's node bound: at most 3 nodes per visited schema object (a constraints wrapper,
    /// the type, and the `Unknown` element of an array whose elements are not checked), plus 2 per
    /// `type`-list entry (the entry's node and the `Unknown` element of an itemless `array`
    /// entry), plus a constant per description, which is 0: a parameter root is not a node.
    fn node_bound(&self) -> u64 {
        3 * self.objects + 2 * self.type_list_entries
    }
}

/// The shapes the node counts are checked on, at nesting depth `d`.
fn count_fixtures(d: usize) -> Vec<(&'static str, String)> {
    let objects = nest(
        d,
        r#"{"type": "object", "properties": {"a": "#,
        r#"{"type": "integer"}"#,
        "}}",
    );
    let type_lists = nest(
        d,
        r#"{"type": ["array", "object", "null"], "minItems": 1, "items": "#,
        r#"{"type": "integer"}"#,
        "}",
    );
    let itemless = nest(
        d,
        r#"{"type": "object", "properties": {"b": {"type": "array", "maxItems": 3}, "c": {"type": ["array", "null"], "minItems": 1}, "a": "#,
        r#"{"type": "integer"}"#,
        "}}",
    );
    let reft = r##"{"$ref": "#/$defs/T"}"##;
    vec![
        (
            "nested objects in a definition",
            tool_json(&format!(r#"{{"T": {objects}}}"#), reft),
        ),
        ("nested type lists", tool_json("{}", &type_lists)),
        ("itemless arrays at every level", tool_json("{}", &itemless)),
        (
            "recursive union around nested objects",
            tool_json(
                &format!(
                    r##"{{"T": {{"anyOf": [{{"type": "null"}}, {{"type": "array", "items": {reft}}}, {objects}]}}}}"##
                ),
                reft,
            ),
        ),
    ]
}

#[test]
fn loading_builds_a_bounded_number_of_nodes_and_validation_builds_none() {
    let mut counts = HashMap::new();
    for d in [50, 100] {
        for (name, text) in count_fixtures(d) {
            let before = node_counter::get();
            let tool = ToolDescription::from_json_str(&text).unwrap();
            let built = node_counter::get() - before;
            let reachable = reachable_nodes(&tool);
            let bound = Visited::tool(&text).node_bound();
            println!("{name} d={d}: {reachable} reachable nodes, {built} built, bound {bound}");
            assert!(reachable <= bound, "{name} d={d}: {reachable} > {bound}");
            counts.insert((name, d), reachable);

            // Validation builds no checked node, for inputs and for outputs.
            for arg in ["null", "{}", "[]", "5"] {
                let before = node_counter::get();
                let _ = tool.validate_input(&input(arg), HashMap::new());
                let _ = tool.validate_output(&output(arg), HashMap::new());
                assert_eq!(node_counter::get(), before, "{name} d={d}: {arg}");
            }
        }
    }
    // Doubling the depth at most doubles the count, plus a constant.
    for (name, _) in count_fixtures(1) {
        let (low, high) = (counts[&(name, 50)], counts[&(name, 100)]);
        assert!(high <= 2 * low + 4, "{name}: {low} -> {high}");
    }
}

// ------------------------------------------------------------------------------------------------
// Sharing
// ------------------------------------------------------------------------------------------------

/// The `CheckedProperty` types of an object node.
fn object_property_types(ty: &CheckedType) -> Vec<&Arc<CheckedType>> {
    match ty {
        CheckedType::Object { properties, .. } => properties.iter().map(|p| &p.ty).collect(),
        other => panic!("not an object: {other:?}"),
    }
}

fn public_properties(ty: &PropertyType) -> &[Property] {
    match ty {
        PropertyType::Object { properties, .. } => properties,
        other => panic!("not an object: {other:?}"),
    }
}

fn minimum_violation(result: Result<impl Sized, ValidationError>) -> bool {
    matches!(result, Err(ValidationError::ConstraintViolated(v)) if v.keyword() == "minimum")
}

#[test]
fn a_parsed_object_shares_each_property_tree_with_its_parent() {
    let parent = parsed_property(
        r#"{"type": "object", "properties": {"a": {"type": "integer", "minimum": 0}}}"#,
    );
    let child = &public_properties(parent.property_type())[0];
    let shared = object_property_types(&parent.checked);
    assert!(Arc::ptr_eq(shared[0], &child.checked));
    // Cloning copies pointers only.
    let clone = parent.clone();
    assert!(Arc::ptr_eq(&clone.checked, &parent.checked));
}

#[test]
fn a_property_keeps_its_checks_in_a_hand_built_object() {
    let parsed = parsed_property(
        r#"{"type": "object", "properties": {"a": {"type": "integer", "minimum": 0}}}"#,
    );
    let child = public_properties(parsed.property_type())[0].clone();
    let rebuilt = Property::new(
        "p".into(),
        true,
        PropertyType::Object {
            properties: vec![child.clone()],
            additional_properties: None,
        },
        None,
    );
    assert!(Arc::ptr_eq(
        object_property_types(&rebuilt.checked)[0],
        &child.checked
    ));
    let tool = tool_with(rebuilt, HashMap::new());
    assert!(minimum_violation(
        tool.validate_input(&input(r#"{"a": -1}"#), HashMap::new())
    ));
    assert!(tool
        .validate_input(&input(r#"{"a": 0}"#), HashMap::new())
        .is_ok());

    // The same shape built only with public constructors checks types only.
    let plain = Property::new(
        "p".into(),
        true,
        PropertyType::Object {
            properties: vec![Property::new("a".into(), true, PropertyType::Integer, None)],
            additional_properties: None,
        },
        None,
    );
    let tool = tool_with(plain, HashMap::new());
    assert!(tool
        .validate_input(&input(r#"{"a": -1}"#), HashMap::new())
        .is_ok());
}

#[test]
fn a_property_rebuilt_from_its_public_type_drops_its_own_checks() {
    let parsed = parsed_property(r#"{"type": "integer", "minimum": 0}"#);
    let parsed_tool = tool_with(parsed.clone(), HashMap::new());
    assert!(minimum_violation(
        parsed_tool.validate_input(&input("-1"), HashMap::new())
    ));
    let rebuilt = Property::new(
        parsed.name().into(),
        parsed.is_required(),
        parsed.property_type().clone(),
        parsed.description().map(str::to_string),
    );
    let tool = tool_with(rebuilt, HashMap::new());
    assert!(tool.validate_input(&input("-1"), HashMap::new()).is_ok());
}

#[test]
fn a_rebuilt_collapsed_array_checks_the_items_schema_at_every_index() {
    let rebuild = |parsed: &Property| {
        Property::new(
            parsed.name().into(),
            parsed.is_required(),
            parsed.property_type().clone(),
            None,
        )
    };
    // The prefix and `items` have the same public type, so the array collapses to
    // `Array { element: items }`. Parsed, index 0 is checked against the prefix schema and later
    // indices against `items`; rebuilt from the public type, every index is checked against
    // `items`' nested properties.
    let parsed = parsed_property(
        r#"{"type": "array",
            "prefixItems": [{"type": "object", "properties": {"a": {"type": "integer"}}}],
            "items": {"type": "object", "properties": {"a": {"type": "integer", "minimum": 10}}}}"#,
    );
    assert_matches!(parsed.property_type(), PropertyType::Array { .. });
    let value = r#"[{"a": 1}, {"a": 10}]"#;
    let parsed_tool = tool_with(parsed.clone(), HashMap::new());
    assert!(parsed_tool
        .validate_input(&input(value), HashMap::new())
        .is_ok());
    let clone_tool = tool_with(parsed.clone(), HashMap::new());
    assert!(clone_tool
        .validate_input(&input(value), HashMap::new())
        .is_ok());
    let rebuilt_tool = tool_with(rebuild(&parsed), HashMap::new());
    assert!(minimum_violation(
        rebuilt_tool.validate_input(&input(value), HashMap::new())
    ));

    // With the bound on the prefix's `a` instead, the parsed property refuses a value the rebuilt
    // one accepts.
    let parsed = parsed_property(
        r#"{"type": "array",
            "prefixItems": [{"type": "object", "properties": {"a": {"type": "integer", "minimum": 0}}}],
            "items": {"type": "object", "properties": {"a": {"type": "integer"}}}}"#,
    );
    let value = r#"[{"a": -1}, {"a": 1}]"#;
    let parsed_tool = tool_with(parsed.clone(), HashMap::new());
    assert!(minimum_violation(
        parsed_tool.validate_input(&input(value), HashMap::new())
    ));
    let rebuilt_tool = tool_with(rebuild(&parsed), HashMap::new());
    assert!(rebuilt_tool
        .validate_input(&input(value), HashMap::new())
        .is_ok());
}

#[test]
fn building_a_nested_tree_bottom_up_is_linear() {
    let depth = 1000;
    let before = node_counter::get();
    let mut property = Property::new("a".into(), false, PropertyType::Integer, None);
    for _ in 0..depth {
        property = Property::new(
            "a".into(),
            false,
            PropertyType::Object {
                properties: vec![property],
                additional_properties: None,
            },
            None,
        );
    }
    let built = node_counter::get() - before;
    println!("{depth} nested objects built bottom-up: {built} nodes");
    assert!(built <= 3 * depth + 1, "{built}");
}

#[test]
fn two_names_for_one_definition_are_two_definitions() {
    // `A` and `C` are clones of one definition, so they share a checked tree, but they are two
    // entries of the call's definitions: the walk goes A, B, C, then B again, and names B.
    let loaded = ToolDescription::from_json_str(&tool_json(
        r##"{"A": {"anyOf": [{"$ref": "#/$defs/B"}, {"type": "integer"}]},
             "B": {"anyOf": [{"$ref": "#/$defs/C"}, {"type": "integer"}]}}"##,
        r##"{"$ref": "#/$defs/A"}"##,
    ))
    .unwrap();
    let def = |name: &str| {
        loaded
            .type_definitions()
            .find(|def| def.name() == name)
            .unwrap()
            .clone()
    };
    let defs = HashMap::from([
        ("A".into(), def("A")),
        ("B".into(), def("B")),
        ("C".into(), def("A")),
    ]);
    let p = loaded.inputs().properties().next().unwrap().clone();
    let tool = tool_with(p, defs);
    assert_matches!(
        tool.validate_input(&input(r#""s""#), HashMap::new()),
        Err(ValidationError::RecursiveReference(r)) if r.name() == "B"
    );
}

// ------------------------------------------------------------------------------------------------
// Thread safety and size
// ------------------------------------------------------------------------------------------------

const fn assert_send_sync<T: Send + Sync>() {}

const _: () = {
    assert_send_sync::<Property>();
    assert_send_sync::<PropertyType>();
    assert_send_sync::<PropertyTypeDef>();
    assert_send_sync::<ToolDescription>();
    assert_send_sync::<ServerDescription>();
};

#[test]
fn public_description_types_are_send_and_sync() {
    // The assertions above are checked at compile time; this test names them.
    assert_send_sync::<Property>();
    assert_send_sync::<ServerDescription>();
}

/// The loader returns a `CheckedType` from every level of its recursion, so its size is part of
/// each level's stack frames.
#[cfg(target_pointer_width = "64")]
#[test]
fn checked_type_stays_small() {
    let size = std::mem::size_of::<CheckedType>();
    println!("size_of::<CheckedType>() = {size}");
    assert!(size <= CHECKED_TYPE_MAX_SIZE, "{size}");
}

/// The size measured when the constraint data was boxed, on 64-bit targets.
#[cfg(target_pointer_width = "64")]
const CHECKED_TYPE_MAX_SIZE: usize = 40;

/// Loading nested objects on a 2 MiB thread, at a depth the loader reached before value keywords
/// were checked, with a margin for compiler versions. The thread is named after the test, so a
/// stack overflow names the test.
#[test]
fn loads_nested_objects_on_a_small_stack() {
    let depth = LOAD_DEPTH_ON_SMALL_STACK;
    let schema = nest(
        depth,
        r#"{"type": "object", "properties": {"a": "#,
        r#"{"type": "integer"}"#,
        "}}",
    );
    let text = format!(
        r#"{{"name": "t", "inputSchema": {{"type": "object", "properties": {{"p": {schema}}}}}}}"#
    );
    std::thread::Builder::new()
        .name("loads_nested_objects_on_a_small_stack".to_string())
        .stack_size(2 << 20)
        .spawn(move || {
            ToolDescription::from_json_str(&text).expect("loads");
        })
        .unwrap()
        .join()
        .unwrap();
}

/// Three quarters of the smallest depth the loader reached in this test's build before value
/// keywords were checked, across the compilers it was measured with.
const LOAD_DEPTH_ON_SMALL_STACK: usize = 119;
