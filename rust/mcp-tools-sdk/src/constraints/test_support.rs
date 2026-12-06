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

//! Helpers shared by the value-constraint tests: validation entry points, a canonical text form of
//! validation results (every map sorted by key, recursively, including the top-level argument map
//! and the maps inside `TypedValue::Unknown`; errors by variant and `Display`), and the reference
//! cycle fixtures of `cycle_fixtures.txt`.

use crate::data::{Input, Output, TypedInput, TypedOutput, TypedValue, Value};
use crate::description::{PropertyTypeDef, ServerDescription, ToolDescription};
use crate::err::ValidationError;

use smol_str::SmolStr;
use std::collections::HashMap;
use std::fmt::Write;

/// The server's own definitions, as `ServerDescription::validate_input` passes them.
pub(crate) fn server_defs(server: &ServerDescription) -> HashMap<SmolStr, PropertyTypeDef> {
    server
        .type_definitions()
        .map(|def| (def.name.clone(), def.clone()))
        .collect()
}

pub(crate) fn server_tool<'a>(server: &'a ServerDescription, name: &str) -> &'a ToolDescription {
    server
        .tool_descriptions()
        .find(|tool| tool.name() == name)
        .unwrap_or_else(|| panic!("no tool {name}"))
}

/// Validate `input` against `tool` with the caller's definitions `type_defs`.
pub(crate) fn checked_input(
    tool: &ToolDescription,
    input: &Input,
    type_defs: HashMap<SmolStr, PropertyTypeDef>,
) -> Result<TypedInput, ValidationError> {
    tool.validate_input(input, type_defs)
}

/// [`checked_input`] for outputs.
pub(crate) fn checked_output(
    tool: &ToolDescription,
    output: &Output,
    type_defs: HashMap<SmolStr, PropertyTypeDef>,
) -> Result<TypedOutput, ValidationError> {
    tool.validate_output(output, type_defs)
}

/// Validate `input` through a `ServerDescription`, and check that validating it against the tool
/// with the server's definitions gives the same result.
pub(crate) fn checked_server_input(
    server: &ServerDescription,
    input: &Input,
) -> Result<TypedInput, ValidationError> {
    if !server
        .tool_descriptions()
        .any(|tool| tool.name() == input.name())
    {
        return server.validate_input(input);
    }
    let result = checked_input(
        server_tool(server, input.name()),
        input,
        server_defs(server),
    );
    assert_eq!(
        input_text(&result),
        input_text(&server.validate_input(input))
    );
    result
}

/// [`checked_server_input`] for outputs.
pub(crate) fn checked_server_output(
    server: &ServerDescription,
    tool: &str,
    output: &Output,
) -> Result<TypedOutput, ValidationError> {
    if !server.tool_descriptions().any(|t| t.name() == tool) {
        return server.validate_output(tool, output);
    }
    let result = checked_output(server_tool(server, tool), output, server_defs(server));
    assert_eq!(
        output_text(&result),
        output_text(&server.validate_output(tool, output))
    );
    result
}

// ------------------------------------------------------------------------------------------------
// Canonical form
// ------------------------------------------------------------------------------------------------

/// The variant name and `Display` text of an error.
pub(crate) fn error_text(err: &ValidationError) -> String {
    let debug = format!("{err:?}");
    let variant = debug.split(['(', ' ', '{']).next().unwrap_or_default();
    format!("Err {variant} :: {err}")
}

pub(crate) fn input_text(result: &Result<TypedInput, ValidationError>) -> String {
    match result {
        Ok(typed) => {
            let mut out = format!("Ok {} ", typed.name());
            map_text(&mut out, typed.get_args());
            out
        }
        Err(err) => error_text(err),
    }
}

pub(crate) fn output_text(result: &Result<TypedOutput, ValidationError>) -> String {
    match result {
        Ok(typed) => {
            let mut out = "Ok ".to_string();
            map_text(&mut out, typed.get_results());
            out
        }
        Err(err) => error_text(err),
    }
}

fn map_text<'a>(out: &mut String, entries: impl Iterator<Item = (&'a str, &'a TypedValue)>) {
    let mut entries: Vec<_> = entries.collect();
    entries.sort_by(|left, right| left.0.cmp(right.0));
    out.push('{');
    for (name, val) in entries {
        let _ = write!(out, "{name:?}: ");
        typed_text(out, val);
        out.push_str(", ");
    }
    out.push('}');
}

fn typed_text(out: &mut String, val: &TypedValue) {
    match val {
        TypedValue::Array(items) | TypedValue::Tuple(items) => {
            out.push_str(if matches!(val, TypedValue::Array(_)) {
                "Array["
            } else {
                "Tuple["
            });
            for item in items {
                typed_text(out, item);
                out.push_str(", ");
            }
            out.push(']');
        }
        TypedValue::Union { index, value } => {
            let _ = write!(out, "Union({index}, ");
            typed_text(out, value);
            out.push(')');
        }
        TypedValue::Object {
            properties,
            additional_properties,
            declared_shape,
        } => {
            out.push_str("Object(");
            map_text(out, properties.iter().map(|(k, v)| (k.as_str(), v)));
            out.push_str(", ");
            map_text(
                out,
                additional_properties.iter().map(|(k, v)| (k.as_str(), v)),
            );
            let _ = write!(out, ", {declared_shape:?})");
        }
        TypedValue::Ref { name, val } => {
            let _ = write!(out, "Ref({name:?}, ");
            typed_text(out, val);
            out.push(')');
        }
        TypedValue::Unknown(raw) => {
            out.push_str("Unknown(");
            raw_text(out, raw);
            out.push(')');
        }
        scalar => {
            let _ = write!(out, "{scalar:?}");
        }
    }
}

fn raw_text(out: &mut String, val: &Value) {
    match val {
        Value::Array(items) => {
            out.push('[');
            for item in items {
                raw_text(out, item);
                out.push_str(", ");
            }
            out.push(']');
        }
        Value::Map(members) => {
            let mut members: Vec<_> = members.iter().collect();
            members.sort_by(|left, right| left.0.cmp(right.0));
            out.push('{');
            for (name, member) in members {
                let _ = write!(out, "{name:?}: ");
                raw_text(out, member);
                out.push_str(", ");
            }
            out.push('}');
        }
        scalar => {
            let _ = write!(out, "{scalar:?}");
        }
    }
}

// ------------------------------------------------------------------------------------------------
// Reference cycle fixtures
// ------------------------------------------------------------------------------------------------

/// One fixture of `cycle_fixtures.txt`.
#[derive(Debug, Clone)]
pub(crate) struct CycleFixture {
    pub(crate) name: String,
    pub(crate) output: bool,
    pub(crate) tool: String,
    pub(crate) value: String,
}

pub(crate) fn cycle_fixtures() -> Vec<CycleFixture> {
    let lines: Vec<&str> = include_str!("cycle_fixtures.txt")
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
        .collect();
    lines
        .chunks(4)
        .map(|chunk| match chunk {
            [name, kind, tool, value] => CycleFixture {
                name: (*name).to_string(),
                output: match *kind {
                    "input" => false,
                    "output" => true,
                    other => panic!("{name}: unknown kind {other}"),
                },
                tool: (*tool).to_string(),
                value: (*value).to_string(),
            },
            other => panic!("incomplete fixture {other:?}"),
        })
        .collect()
}

pub(crate) fn cycle_fixture(name: &str) -> CycleFixture {
    cycle_fixtures()
        .into_iter()
        .find(|f| f.name == name)
        .unwrap_or_else(|| panic!("no cycle fixture {name}"))
}

/// Load `fixture`, call `loaded` once the description has loaded, then validate its value and
/// return the result in canonical form. It calls the validator directly, not through
/// [`checked_input`], because the fixtures are cycles that only this validator stops.
pub(crate) fn run_fixture(fixture: &CycleFixture, loaded: impl FnOnce()) -> String {
    let tool = ToolDescription::from_json_str(&fixture.tool)
        .unwrap_or_else(|e| panic!("{} should load: {e:?}", fixture.name));
    loaded();
    if fixture.output {
        let output = Output::from_json_str(&format!(
            r#"{{"result": {{"structuredContent": {{"p": {}}}}}}}"#,
            fixture.value
        ))
        .unwrap_or_else(|e| panic!("{}: {e:?}", fixture.name));
        output_text(&tool.validate_output(&output, HashMap::new()))
    } else {
        let input = Input::from_json_str(&format!(
            r#"{{"params": {{"name": "t", "arguments": {{"p": {}}}}}}}"#,
            fixture.value
        ))
        .unwrap_or_else(|e| panic!("{}: {e:?}", fixture.name));
        input_text(&tool.validate_input(&input, HashMap::new()))
    }
}
